//! The interface mask of the stream ("Whole screen V2"): which pixels are HUD, crosshair or text that stands still, found by the streamer on its clean
//! frames and kept up to date in the motion packets.
//!
//! # How it stays small and right
//!
//! The mask is cut into 32x32 tiles. [`UiSender`] knows what it has sent per tile and puts only differences into a packet ([`UiUpdate`]); [`UiView`]
//! holds the viewer's copy. The one rule everything follows from: **what a viewer holds may miss interface pixels, it must never contain a pixel that is
//! none.** A missing pixel is interpolated like the rest of the picture; a wrong one is a speck of the real frame pasted into a moving picture.
//!
//! * A pixel that the viewer may hold and that is no interface any more (or changed between the two frames of this pair, e.g. a digit that counts): its
//!   tile goes out again at once, or, when the packet is full, as "cleared".
//! * New pixels are only ever missing at the viewer, so they can wait: for the tile to settle, and for room.
//! * **Loss:** every packet lists the tiles that lost pixels in the last [`MAX_AGE`] packets and how long ago. A viewer that misses packets clears exactly those
//!   that may have lost pixels meanwhile; after a longer hole it clears everything.
//! * **Joining, and repair after a loss:** a rolling refresh sends every tile with content again once per [`REFRESH`] packets (a second at 60 fps).
//! * **Room:** [`REFILL`] bytes per packet on average, saved up to [`SAVED_MAX`]. `Why a budget:` while the camera stands still, every textured pixel of the
//!   scene is still and contrasty, i.e. "interface"; that is right (nothing moves there) but must not cost megabits.
//!
//! # Wire format
//!
//! See the module docs of [`super`] for where the section sits. `u32 seq`, then in the packet's range coder:
//!
//! 1. Tiles with content, ascending: bit "one more", the distance to the one before (minus 1; Exp-Golomb, adaptive), 1024 pixel bits, row by row, context = the
//!    seven pixels (x-1, x-2, then in the row above x-1, x, x+1, x+2, then x two rows above; outside the tile = 0). The models start from [`START`], not
//!    from one half. `Why stand-alone tiles:` a viewer that joined or lost a packet must be able to read every one.
//! 2. For every tile in order that has no content here: bit "lost pixels lately" (context: left, above), then 5 bits: how many packets ago (0 = cleared now).

use super::{Error, Prob, Rc, Result};

/// Pixels per tile side.
pub const TILE: usize = 32;
/// Packets a tile that lost pixels stays listed. A viewer with a longer hole starts from nothing.
pub const MAX_AGE: u32 = 31;
/// Every tile with content is sent again within this many packets.
pub const REFRESH: usize = 60;
/// Bytes per packet on average / saved up at most.
pub const REFILL: i32 = 800;
pub const SAVED_MAX: i32 = 6000;
/// Most tiles with content the decoder accepts (bounds its time), and so the most the sender writes.
pub const MAX_TILES: usize = 256;
/// New pixels are sent once their tile has been the same for this many packets ...
const SETTLED: u8 = 4;
/// ... or has waited for this many.
const WAITED: u8 = 15;
/// More than this share (percent) of all tiles with interface: the picture stands still, nothing new is sent.
const FLOOD_PERCENT: usize = 60;
/// ... and this many tiles (a small picture fits the budget anyway).
const FLOOD_MIN: usize = 64;

/// One tile: bit `x` of word `y`.
pub type Tile = [u32; TILE];

/// What a packet says about the mask.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct UiUpdate {
    /// Counts the packets made, also those that were never sent.
    pub seq: u32,
    /// New content of these tiles (index row-major, ascending).
    pub tiles: Vec<(u16, Tile)>,
    /// Tiles that lost pixels this many packets ago (index ascending, `<= MAX_AGE`; 0 = cleared by this packet).
    pub lost: Vec<(u16, u8)>,
}

/// Tiles per row and column.
pub fn tiles_for(width: u16, height: u16) -> (usize, usize) {
    ((width as usize).div_ceil(TILE), (height as usize).div_ceil(TILE))
}

/// Words per row of a mask of the whole picture (bit `x & 31` of word `x / 32`), the form both ends use outside the codec. A tile is one word wide.
fn stride(width: u16) -> usize {
    (width as usize).div_ceil(TILE)
}

fn get(bits: &[u32], st: usize, h: usize, t: usize) -> Tile {
    let (tx, ty) = (t % st, t / st);
    std::array::from_fn(|y| if ty * TILE + y < h { bits[(ty * TILE + y) * st + tx] } else { 0 })
}

// ---------------------------------------------------------------------------------------------------------------------------------- the streamer

/// The streamer's side: turns the mask of each pair into the next [`UiUpdate`].
pub struct UiSender {
    width: u16,
    height: u16,
    seq: u32,
    /// What every viewer holds, or less.
    sent: Vec<Tile>,
    /// The packet that last took pixels away from the tile.
    lost_at: Vec<Option<u32>>,
    last: Vec<Tile>,
    same: Vec<u8>,
    waited: Vec<u8>,
    room: i32,
    /// Where the next new tiles / the next refresh are looked for.
    fresh: usize,
    refresh: usize,
}

impl UiSender {
    /// `first_seq`: anything that is different after a restart (a clock). `Why:` a viewer that held the mask of the run before must see a hole.
    pub fn new(width: u16, height: u16, first_seq: u32) -> UiSender {
        let (tw, th) = tiles_for(width, height);
        let n = tw * th;
        UiSender {
            width,
            height,
            seq: first_seq,
            sent: vec![[0; TILE]; n],
            lost_at: vec![None; n],
            last: vec![[0; TILE]; n],
            same: vec![0; n],
            waited: vec![0; n],
            room: SAVED_MAX,
            fresh: 0,
            refresh: 0,
        }
    }

    pub fn size(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    /// The update for a pair whose second frame has the mask `bits` (pixels that are interface AND did not change in this pair). Call it in the order
    /// the packets go out. `None` for a mask of another size.
    pub fn update(&mut self, bits: &[u32]) -> Option<UiUpdate> {
        let (st, h) = (stride(self.width), self.height as usize);
        if bits.len() != st * h {
            return None;
        }
        self.seq = self.seq.wrapping_add(1);
        self.room = (self.room + REFILL).min(SAVED_MAX);
        let n = self.sent.len();
        let empty = [0; TILE];
        let mut out: Vec<(u16, Tile)> = Vec::new();
        let mut filled = 0;
        let now: Vec<Tile> = (0..n).map(|t| get(bits, st, h, t)).collect();
        for t in 0..n {
            filled += usize::from(now[t] != empty);
            if now[t] == self.last[t] {
                self.same[t] = self.same[t].saturating_add(1);
            } else {
                self.same[t] = 0;
                self.last[t] = now[t];
            }
            self.waited[t] = if now[t] == self.sent[t] { 0 } else { self.waited[t].saturating_add(1) };
        }
        let flood = filled > FLOOD_MIN && filled * 100 > n * FLOOD_PERCENT;
        // 1. pixels that are none any more: now, whatever it takes
        for t in 0..n {
            if (0..TILE).all(|y| self.sent[t][y] & !now[t][y] == 0) {
                continue;
            }
            self.lost_at[t] = Some(self.seq);
            // (the camera stands still: only what was there before, or the whole scene would be sent bit by bit)
            let new = if flood { std::array::from_fn(|y| now[t][y] & self.sent[t][y]) } else { now[t] };
            let cost = cost(&new);
            if new != empty && cost <= self.room && out.len() < MAX_TILES {
                self.room -= cost;
                out.push((t as u16, new));
                self.sent[t] = new;
            } else {
                self.sent[t] = empty;
            }
        }
        // 2. new pixels, in turn
        if !flood {
            let from = self.fresh;
            for t in (0..n).map(|i| (from + i) % n) {
                if now[t] == self.sent[t] || (self.same[t] < SETTLED && self.waited[t] < WAITED) || out.iter().any(|o| o.0 == t as u16) {
                    continue;
                }
                let cost = cost(&now[t]);
                if cost > self.room || out.len() >= MAX_TILES {
                    self.fresh = t;
                    break;
                }
                self.room -= cost;
                out.push((t as u16, now[t]));
                self.sent[t] = now[t];
            }
        }
        // 3. the rolling refresh
        let mut due = self.sent.iter().filter(|t| **t != empty).count().div_ceil(REFRESH);
        let from = self.refresh;
        for t in (0..n).map(|i| (from + i) % n) {
            if due == 0 {
                break;
            }
            if self.sent[t] != empty {
                due -= 1;
                let cost = cost(&self.sent[t]);
                if cost > self.room || out.len() >= MAX_TILES {
                    break;
                }
                if !out.iter().any(|o| o.0 == t as u16) {
                    self.room -= cost;
                    out.push((t as u16, self.sent[t]));
                }
            }
            self.refresh = (t + 1) % n;
        }
        out.sort_unstable_by_key(|o| o.0);
        let mut lost = Vec::new();
        for (t, at) in self.lost_at.iter_mut().enumerate() {
            let Some(a) = *at else { continue };
            let age = self.seq.wrapping_sub(a);
            if age > MAX_AGE {
                *at = None;
            } else if out.binary_search_by_key(&(t as u16), |o| o.0).is_err() {
                lost.push((t as u16, age as u8));
            }
        }
        Some(UiUpdate { seq: self.seq, tiles: out, lost })
    }
}

/// About how many bytes a tile takes (its bits under the start models, plus its index).
fn cost(t: &Tile) -> i32 {
    // -log2(p / 65536) * 16 for p = 0, 1024, 2048, ... (the coder's probabilities, coarsely)
    let bits: i32 = (0..TILE)
        .map(|y| {
            (0..TILE)
                .map(|x| {
                    let p1 = START[context(t, x, y)] as i32;
                    let p = if t[y] >> x & 1 != 0 { p1 } else { 65536 - p1 };
                    16 * 16 - (p.max(1) as u32).ilog2() as i32 * 16 - ((p as i64 * 16 >> (p.max(1) as u32).ilog2()) as i32 - 16)
                })
                .sum::<i32>()
        })
        .sum();
    bits / 128 + 2
}

// ------------------------------------------------------------------------------------------------------------------------------------ the viewer

/// The viewer's copy of the mask. Starts empty (nothing is interface).
pub struct UiView {
    width: u16,
    height: u16,
    bits: Vec<u32>,
    seq: Option<u32>,
}

impl UiView {
    pub fn new(width: u16, height: u16) -> UiView {
        UiView { width, height, bits: vec![0; stride(width) * height as usize], seq: None }
    }
    pub fn size(&self) -> (u16, u16) {
        (self.width, self.height)
    }
    /// The whole mask: bit `x & 31` of word `y * ceil(width / 32) + x / 32`.
    pub fn bits(&self) -> &[u32] {
        &self.bits
    }
    /// Nothing is known any more (a stream change).
    pub fn clear(&mut self) {
        self.bits.fill(0);
        self.seq = None;
    }

    fn set(&mut self, t: usize, v: &Tile) {
        let (st, h) = (stride(self.width), self.height as usize);
        let (tx, ty) = (t % st, t / st);
        // no bits beyond the right edge, whatever the packet says
        let edge = if tx + 1 == st && !(self.width as usize).is_multiple_of(TILE) { (1u32 << (self.width as usize % TILE)) - 1 } else { u32::MAX };
        for (y, w) in v.iter().enumerate() {
            if let Some(b) = self.bits.get_mut((ty * TILE + y) * st + tx).filter(|_| ty * TILE + y < h) {
                *b = w & edge;
            }
        }
    }

    /// Takes one packet's update; call it in packet order. A packet older than the newest one seen changes nothing.
    pub fn apply(&mut self, u: &UiUpdate) {
        // packets between the last one seen and this one
        let hole = match self.seq {
            Some(s) => {
                let d = u.seq.wrapping_sub(s);
                if d == 0 || d.wrapping_neg() <= MAX_AGE {
                    return; // late or twice
                }
                d - 1
            }
            None => u32::MAX,
        };
        self.seq = Some(u.seq);
        if hole > MAX_AGE {
            self.bits.fill(0);
        }
        for &(t, age) in &u.lost {
            if u32::from(age) <= hole || age == 0 {
                self.set(t as usize, &[0; TILE]);
            }
        }
        for (t, v) in &u.tiles {
            self.set(*t as usize, v);
        }
    }
}

// ------------------------------------------------------------------------------------------------------------------------------------- the codec

/// Start probability (of 65536) that a pixel is set, per context; trained on drawn text, frames and bars.
const START: [u16; 128] = [
    296, 49591, 2670, 49810, 8978, 13482, 8320, 14209, 47928, 49617, 49605, 51290, 30972, 59784, 40360, 56381,
    8373, 51986, 13912, 48048, 27868, 20000, 25124, 22461, 50572, 59014, 51648, 57860, 25231, 60772, 40993, 59629,
    2392, 47641, 6092, 42566, 6220, 29080, 17018, 27616, 47738, 52045, 53644, 57193, 22595, 59109, 45513, 55772,
    11779, 51620, 16234, 49390, 16629, 21234, 28970, 30869, 47773, 58807, 51145, 57043, 9267, 60242, 41952, 61369,
    515, 31338, 2996, 36824, 2810, 18754, 4208, 18398, 54018, 48132, 55281, 46290, 16055, 58065, 32482, 51569,
    9917, 45326, 10875, 48395, 39129, 43578, 39896, 45344, 50636, 59848, 55953, 56339, 21018, 62413, 46236, 58523,
    3990, 43456, 5793, 38134, 6840, 30140, 12670, 34075, 48216, 58713, 51058, 52117, 26902, 59483, 44478, 57240,
    8266, 50234, 12659, 50087, 32179, 45313, 36348, 46342, 43785, 57069, 54677, 55939, 12405, 59185, 43544, 58671,
];
/// What the start probabilities count for (bits already seen) when the models adapt.
const START_N: u8 = 14;

#[inline(always)]
fn context(t: &Tile, x: usize, y: usize) -> usize {
    // row words shifted so that bit 2 is x - 2 + 2 = x
    let up = |k: usize| if y >= k { u64::from(t[y - k]) << 2 } else { 0 };
    let (c, u1, u2) = (u64::from(t[y]) << 2, up(1), up(2));
    let at = |w: u64, i: usize| (w >> i & 1) as usize; // i = pixel + 2
    at(c, x + 1) | at(c, x) << 1 | at(u1, x + 1) << 2 | at(u1, x + 2) << 3 | at(u1, x + 3) << 4 | at(u1, x + 4) << 5 | at(u2, x + 2) << 6
}

/// Codes the section: `u` is the input of the encoder and the output of the decoder.
pub(super) fn code<R: Rc>(rc: &mut R, width: u16, height: u16, u: &mut UiUpdate) {
    let (tw, th) = tiles_for(width, height);
    let n = tw * th;
    let mut px: [Prob; 128] = std::array::from_fn(|i| Prob { p: START[i], n: START_N });
    let mut more = Prob::INIT;
    let mut prefix = [Prob::INIT; 18];
    let mut has = vec![false; n];
    let (mut next, mut k) = (0usize, 0usize); // the first index the next tile can have, tiles done
    while rc.bit(&mut more, u32::from(R::ENC && k < u.tiles.len())) != 0 {
        if !R::ENC && (k >= MAX_TILES || next >= n) {
            rc.fail();
            return;
        }
        // distance + 1 >= 1: unary length, then the bits below the top one
        let mut d = if R::ENC { u.tiles[k].0 as u32 - next as u32 + 1 } else { 1 };
        let mut len = 0;
        while rc.bit(&mut prefix[len.min(17)], u32::from(R::ENC && (d >> (len + 1)) != 0)) != 0 {
            len += 1;
            if len > 16 {
                rc.fail();
                return;
            }
        }
        if R::ENC {
            for b in (0..len).rev() {
                rc.bypass(d >> b & 1);
            }
        } else {
            for _ in 0..len {
                d = d << 1 | rc.bypass(0);
            }
        }
        let t = next + d as usize - 1;
        if t >= n {
            rc.fail();
            return;
        }
        if !R::ENC {
            u.tiles.push((t as u16, [0; TILE]));
        }
        let tile = &mut u.tiles[k].1;
        for y in 0..TILE {
            for x in 0..TILE {
                let b = rc.bit(&mut px[context(tile, x, y)], tile[y] >> x & 1);
                if !R::ENC {
                    tile[y] |= b << x;
                }
            }
        }
        if rc.failed() {
            return;
        }
        has[t] = true;
        next = t + 1;
        k += 1;
    }
    let mut any = [Prob::INIT; 4];
    let mut tree = [Prob::INIT; 32];
    let mut listed = vec![false; n];
    let mut l = 0usize;
    for t in 0..n {
        if has[t] {
            continue;
        }
        let near = usize::from(t % tw > 0 && listed[t - 1]) + 2 * usize::from(t >= tw && listed[t - tw]);
        let here = R::ENC && u.lost.get(l).is_some_and(|e| e.0 as usize == t);
        if rc.bit(&mut any[near], u32::from(here)) == 0 {
            continue;
        }
        listed[t] = true;
        let v = if here { u32::from(u.lost[l].1) } else { 0 };
        let mut node = 1usize;
        for b in (0..5).rev() {
            node = node * 2 + rc.bit(&mut tree[node], v >> b & 1) as usize;
        }
        if R::ENC {
            l += 1;
        } else {
            u.lost.push((t as u16, (node - 32) as u8));
            if rc.failed() {
                return;
            }
        }
    }
}

/// What the encoder can write: ascending indices inside the picture, ages within range, no tile in both lists, not too many tiles.
pub(super) fn check(u: &UiUpdate, width: u16, height: u16) -> Result<()> {
    let (tw, th) = tiles_for(width, height);
    let n = tw * th;
    let ok = u.tiles.len() <= MAX_TILES
        && u.tiles.windows(2).all(|w| w[0].0 < w[1].0)
        && u.lost.windows(2).all(|w| w[0].0 < w[1].0)
        && u.tiles.last().is_none_or(|t| (t.0 as usize) < n)
        && u.lost.last().is_none_or(|t| (t.0 as usize) < n)
        && u.lost.iter().all(|l| u32::from(l.1) <= MAX_AGE && u.tiles.binary_search_by_key(&l.0, |t| t.0).is_err());
    if ok { Ok(()) } else { Err(Error::Body) }
}

#[cfg(test)]
mod tests;
