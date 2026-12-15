//! Motion packet codec: the motion field of one frame pair (frame generation).
//!
//! A [`Field`] is the block motion between two consecutive streamed frames
//! (`prev` -> `curr`, direction 0, and `curr` -> `prev`, direction 1), at the
//! streamed resolution. [`encode`] turns it into a stand-alone packet,
//! [`decode`] reads one back. The 8-byte wire PTS in front of a packet on the
//! relay is NOT part of it; the media path adds and strips it.
//!
//! # Byte layout (all integers big-endian)
//!
//! ```text
//! u8   ver            = 1, or 2 with the interface mask (anything else: Error::Version)
//! u8   flags          bit0 camera model follows, bit1 second vectors (v0) coded,
//!                     bit2 HUD bits coded, bit3 direction 1 predicted from the
//!                     negated direction 0, bit4 (ver 2 only, and then always) interface
//!                     mask coded; bits 5..7 must be 0
//! u32  prev_delta_us  curr - prev, microseconds
//! u16  width, height  stream size in pixels (16..=8192)
//! u16  gw, gh         block grid, must equal the library's: with
//!                     fw = rint_half_even(width / 4), gw = ceil(fw / 8)
//!                     (flowScale 4, 8x8 blocks; `grid_for`), gw * gh <= 65536
//! [f32 x 6]           camera model (affine, finite), only with flags bit0
//! u32  ui_seq         only with flags bit4: the number of the mask update, see [`ui`]
//! ...                 range-coder body to the end of the packet
//! ```
//!
//! # Body
//!
//! One adaptive binary range coder (LZMA style: 32-bit range, carry
//! propagation, 12-bit probabilities; integer only, so encoder and decoder
//! agree bit for bit on every machine; the always-zero first byte is not
//! sent). Each bit has an adaptive probability with a count-based rate
//! (1/(n+1.5), floored at 1/32). The planes come in this order, every one
//! with fresh models (nothing carries over from an earlier packet):
//!
//! 1. v1 of direction 0, 2. v1 of direction 1, 3. v0 of direction 0 and
//!    4. of direction 1 (only with flags bit1), 5./6. HUD bits of both
//!    directions (only with flags bit2), 7. the interface mask's changes (only with
//!    flags bit4; format and rules in [`ui`]).
//!
//! v1 is predicted from the spatial median of (left, up, up-left) of the same
//! plane (left or up on the first row/column). Direction 1 is coded either
//! as it is, or (flags bit3, chosen by the encoder per packet) as
//! `v1[1] + v1[0]` at each block, i.e. predicted from the negated direction 0;
//! the median runs over that sum. The residual `e` of each component (x then y)
//! is coded as: zero flag with a context from the residual sizes of the
//! neighbours (left, up, up-left, and for y the x residual of the same block),
//! then the sign (a raw bit), then an adaptive Exp-Golomb code (adaptive unary prefix, adaptive
//! top mantissa bit, remaining mantissa bits at probability 1/2).
//!
//! v0 (the search's own vector where it differs from v1): per block a mask bit
//! (context: left, up, the other direction's mask) and, where set, `v0 - v1`
//! coded like a v1 residual (median prediction over the zero-filled
//! differences). HUD bits: each block's `HUD_BITS` bits, most significant
//! first, with a context of the non-zero neighbours (left, up, up-left) and the
//! other direction's value at the same block. A plane that is all zero is not
//! sent at all (flag cleared).
//!
//! Vectors are whole full-resolution pixels, `|v| <= MAX_VEC`. The decoder
//! treats the input as untrusted: it never panics, allocates only after the
//! grid is validated (at most 65536 blocks, about 1.2 MB), and stops at the
//! first sign of a corrupt or short stream; a packet must be consumed exactly.

pub mod ui;

/// Newest packet version. A packet is written with the oldest version that can express it: 1 without an interface mask, so a build from before the
/// mask still reads it; it refuses version 2 as a whole (it then shows the real frames only).
pub const VERSION: u8 = 2;
const VERSION_PLAIN: u8 = 1;
/// Largest vector component, in full-resolution pixels.
pub const MAX_VEC: i16 = 4096;
/// Bits of HUD evidence per block and direction (1 = a yes/no). Change this one
/// constant to carry more; the coder follows (a packet is only readable by a
/// build with the same value: bump [`VERSION`] when it changes).
pub const HUD_BITS: u32 = 1;
/// Largest stream side the decoder accepts.
pub const MAX_SIDE: u16 = 8192;
/// Smallest stream side (the library's `kMinSize`).
pub const MIN_SIDE: u16 = 16;
/// Most blocks (gw * gh) the decoder accepts (an 8K stream has 240 x 135).
pub const MAX_BLOCKS: usize = 65536;
/// Size of the fixed header.
pub const HEADER_LEN: usize = 14;

const F_CAMERA: u8 = 1;
const F_V0: u8 = 2;
const F_HUD: u8 = 4;
const F_NEG: u8 = 8;
const F_UI: u8 = 16;
const F_RESERVED: u8 = !(F_CAMERA | F_V0 | F_HUD | F_NEG | F_UI);

/// The motion of one frame pair. Vectors are `[x, y]` in full pixels.
///
/// `v0` and `hud` per direction may be empty: no second vector / all-zero HUD.
/// A non-empty `v0` has one entry per block; an entry equal to `v1` means "no
/// second vector at this block". [`decode`] returns exactly the canonical form
/// (see [`Field::canonical`]).
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Field {
    pub width: u16,
    pub height: u16,
    pub gw: u16,
    pub gh: u16,
    /// curr - prev in microseconds.
    pub prev_delta_us: u32,
    /// Regularised vector per block (`gw * gh`, row-major), direction 0 and 1.
    pub v1: [Vec<[i16; 2]>; 2],
    /// The search's own vector where it differs from `v1` (empty = nowhere).
    pub v0: [Vec<[i16; 2]>; 2],
    /// HUD evidence per block, `< 1 << HUD_BITS` (empty = all zero).
    pub hud: [Vec<u8>; 2],
    /// Camera model (6 floats), `None` if absent. Non-finite values are dropped.
    pub camera: Option<[f32; 6]>,
    /// What changed in the interface mask (dropped by [`encode`] if it is inconsistent).
    pub ui: Option<ui::UiUpdate>,
}

/// Why a packet was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Fewer bytes than the header (or the camera) needs.
    Short,
    /// Unknown version byte.
    Version(u8),
    /// Reserved flag bits set.
    Flags(u8),
    /// Size or grid not acceptable (out of range, or gw/gh not the library's).
    Grid,
    /// A camera value is NaN or infinite.
    Camera,
    /// The body ended early, is malformed, has an out-of-range vector, or has
    /// bytes left over.
    Body,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Short => write!(f, "motion packet too short"),
            Error::Version(v) => write!(f, "unknown motion packet version {v}"),
            Error::Flags(b) => write!(f, "reserved motion flag bits {b:#x}"),
            Error::Grid => write!(f, "motion packet grid not acceptable"),
            Error::Camera => write!(f, "motion packet camera not finite"),
            Error::Body => write!(f, "motion packet body corrupt"),
        }
    }
}

impl std::error::Error for Error {}

/// `Result` of this module.
pub type Result<T> = std::result::Result<T, Error>;

/// The block grid `(gw, gh)` the library uses for a stream of this size at
/// flowScale 4 and 8x8 level-0 blocks (`v3Layout`: the flow size is the
/// stream size over 4 rounded half to even, then blocks of 8, rounded up).
pub fn grid_for(width: u16, height: u16) -> (u16, u16) {
    fn g(s: u16) -> u16 {
        let (q, r) = (s / 4, s % 4);
        let f = if r < 2 {
            q
        } else if r > 2 {
            q + 1
        } else {
            q + (q & 1)
        };
        f.div_ceil(8)
    }
    (g(width), g(height))
}

impl Field {
    /// An all-still field of the right grid for a stream size.
    pub fn zeroed(width: u16, height: u16) -> Field {
        let (gw, gh) = grid_for(width, height);
        let n = gw as usize * gh as usize;
        Field { width, height, gw, gh, v1: [vec![[0; 2]; n], vec![[0; 2]; n]], ..Field::default() }
    }

    /// The form [`decode`] returns for what [`encode`] writes of `self`:
    /// vectors clamped to `+-MAX_VEC`, missing or short arrays padded with zero
    /// vectors, `v0`/`hud` emptied when they carry nothing, HUD masked to
    /// `HUD_BITS`, a non-finite camera dropped.
    pub fn canonical(&self) -> Field {
        self.clone().into_canonical()
    }

    /// True if `self` is already in [`Field::canonical`] form (a scan, no copy).
    fn is_canonical(&self) -> bool {
        let n = self.gw as usize * self.gh as usize;
        let ok = |v: &[i16; 2]| v[0].unsigned_abs() <= MAX_VEC as u16 && v[1].unsigned_abs() <= MAX_VEC as u16;
        let m = ((1u32 << HUD_BITS) - 1) as u8;
        if self.camera.is_some_and(|c| !c.iter().all(|x| x.is_finite())) {
            return false;
        }
        if self.v0[0].is_empty() != self.v0[1].is_empty() || self.hud[0].is_empty() != self.hud[1].is_empty() {
            return false;
        }
        if self.ui.as_ref().is_some_and(|u| ui::check(u, self.width, self.height).is_err()) {
            return false;
        }
        for d in 0..2 {
            if self.v1[d].len() != n || !self.v1[d].iter().all(ok) {
                return false;
            }
            if !self.v0[d].is_empty() && (self.v0[d].len() != n || !self.v0[d].iter().all(ok)) {
                return false;
            }
            if !self.hud[d].is_empty() && (self.hud[d].len() != n || self.hud[d].iter().any(|&h| h & !m != 0)) {
                return false;
            }
        }
        // a plane that carries nothing in either direction must be absent
        if !self.v0[0].is_empty() && self.v0[0] == self.v1[0] && self.v0[1] == self.v1[1] {
            return false;
        }
        if !self.hud[0].is_empty() && self.hud[0].iter().chain(self.hud[1].iter()).all(|&h| h == 0) {
            return false;
        }
        true
    }

    /// [`Field::canonical`] in place.
    pub fn into_canonical(mut self) -> Field {
        let n = self.gw as usize * self.gh as usize;
        if self.camera.is_some_and(|c| !c.iter().all(|x| x.is_finite())) {
            self.camera = None;
        }
        let m = ((1u32 << HUD_BITS) - 1) as u8;
        for d in 0..2 {
            self.v1[d].resize(n, [0; 2]);
            for v in self.v1[d].iter_mut() {
                *v = [v[0].clamp(-MAX_VEC, MAX_VEC), v[1].clamp(-MAX_VEC, MAX_VEC)];
            }
            if !self.v0[d].is_empty() {
                let v1 = &self.v1[d];
                self.v0[d].resize_with(n, || [0; 2]);
                let mut same = true;
                for (i, v) in self.v0[d].iter_mut().enumerate() {
                    *v = [v[0].clamp(-MAX_VEC, MAX_VEC), v[1].clamp(-MAX_VEC, MAX_VEC)];
                    same &= *v == v1[i];
                }
                if same {
                    self.v0[d] = Vec::new();
                }
            }
            if !self.hud[d].is_empty() {
                self.hud[d].resize(n, 0);
                let mut any = 0u8;
                for h in self.hud[d].iter_mut() {
                    *h &= m;
                    any |= *h;
                }
                if any == 0 {
                    self.hud[d] = Vec::new();
                }
            }
        }
        // v0 and HUD are per packet: a plane present in one direction only is
        // filled for the other, so the layout stays "both or none". (A v0
        // entry beyond the old length was padded with zero, not with v1: the
        // zero vector is a real second vector there.)
        if self.ui.as_ref().is_some_and(|u| ui::check(u, self.width, self.height).is_err()) {
            self.ui = None;
        }
        for (a, b) in [(0usize, 1usize), (1, 0)] {
            if !self.v0[a].is_empty() && self.v0[b].is_empty() {
                self.v0[b] = self.v1[b].clone();
            }
            if !self.hud[a].is_empty() && self.hud[b].is_empty() {
                self.hud[b] = vec![0; n];
            }
        }
        self
    }
}

// ---------------------------------------------------------------- range coder

const P_MIN: i32 = 128; // of 65536: about 0.002
const RATE_MAX_N: usize = 40;
const RATE_LEN: usize = 256;

/// Adaptation rate in 1/65536 for a context that has seen `n` bits:
/// 1/(n + 1.5), not below 1/32.
const RATE: [i32; RATE_LEN] = {
    let mut t = [0; RATE_LEN];
    let mut n = 0;
    while n < RATE_LEN {
        let mut r = if n <= RATE_MAX_N { 131072 / (2 * n as i32 + 3) } else { 0 };
        if r < 2048 {
            r = 2048;
        }
        t[n] = r;
        n += 1;
    }
    t
};

/// Adaptive probability that the next bit is 1 (16 bit), with a hit counter.
#[derive(Clone, Copy)]
struct Prob {
    p: u16,
    n: u8,
}

impl Prob {
    const INIT: Prob = Prob { p: 32768, n: 0 };
    #[inline(always)]
    fn update(&mut self, bit: u32) {
        let p = self.p as i32;
        let target = if bit != 0 { 65536 } else { 0 };
        let np = p + (((target - p) * RATE[self.n as usize]) >> 16);
        self.p = np.clamp(P_MIN, 65536 - P_MIN) as u16;
        self.n = self.n.saturating_add(1);
    }
    #[inline(always)]
    fn p12(&self) -> u32 {
        (self.p as u32) >> 4 // P_MIN keeps it within 8..=4088
    }
}

/// Shared interface of the encoder and the decoder, so one routine describes
/// the format for both: `bit` returns the coded bit (the encoder's input, or
/// what the decoder read, in which case the argument is ignored).
trait Rc {
    const ENC: bool;
    fn bit(&mut self, p: &mut Prob, b: u32) -> u32;
    fn bypass(&mut self, b: u32) -> u32;
    fn fail(&mut self);
    fn failed(&self) -> bool;
}

struct Enc {
    low: u64,
    range: u32,
    cache: u8,
    cache_size: u64,
    out: Vec<u8>,
}

impl Enc {
    fn new() -> Enc {
        Enc { low: 0, range: 0xFFFF_FFFF, cache: 0, cache_size: 1, out: Vec::with_capacity(4096) }
    }
    fn shift_low(&mut self) {
        if (self.low as u32) < 0xFF00_0000 || (self.low >> 32) != 0 {
            let carry = (self.low >> 32) as u8;
            let mut t = self.cache;
            loop {
                self.out.push(t.wrapping_add(carry));
                t = 0xFF;
                self.cache_size -= 1;
                if self.cache_size == 0 {
                    break;
                }
            }
            self.cache = ((self.low >> 24) & 0xFF) as u8;
        }
        self.cache_size += 1;
        self.low = (self.low & 0x00FF_FFFF) << 8;
    }
    #[inline(always)]
    fn norm(&mut self) {
        while self.range < (1 << 24) {
            self.range <<= 8;
            self.shift_low();
        }
    }
    /// The finished body (without the always-zero first byte).
    fn finish(mut self) -> Vec<u8> {
        for _ in 0..5 {
            self.shift_low();
        }
        self.out.remove(0);
        self.out
    }
}

impl Rc for Enc {
    const ENC: bool = true;
    #[inline(always)]
    fn bit(&mut self, p: &mut Prob, b: u32) -> u32 {
        let bound = (self.range >> 12) * p.p12();
        let m = 0u32.wrapping_sub(b & 1);
        self.low += (bound & !m) as u64;
        self.range = (bound & m) | ((self.range - bound) & !m);
        p.update(b);
        self.norm();
        b
    }
    #[inline(always)]
    fn bypass(&mut self, b: u32) -> u32 {
        self.range >>= 1;
        if b == 0 {
            self.low += self.range as u64;
        }
        self.norm();
        b
    }
    fn fail(&mut self) {}
    fn failed(&self) -> bool {
        false
    }
}

struct Dec<'a> {
    data: &'a [u8],
    pos: usize,
    code: u32,
    range: u32,
    bad: bool,
}

impl<'a> Dec<'a> {
    fn new(data: &'a [u8]) -> Dec<'a> {
        let mut d = Dec { data, pos: 0, code: 0, range: 0xFFFF_FFFF, bad: false };
        for _ in 0..4 {
            d.code = (d.code << 8) | d.next() as u32;
        }
        d
    }
    #[inline]
    fn next(&mut self) -> u8 {
        match self.data.get(self.pos) {
            Some(&b) => {
                self.pos += 1;
                b
            }
            None => {
                self.bad = true;
                0
            }
        }
    }
    #[inline(always)]
    fn norm(&mut self) {
        while self.range < (1 << 24) {
            self.range <<= 8;
            self.code = (self.code << 8) | self.next() as u32;
        }
    }
}

impl Rc for Dec<'_> {
    const ENC: bool = false;
    #[inline(always)]
    fn bit(&mut self, p: &mut Prob, _b: u32) -> u32 {
        let bound = (self.range >> 12) * p.p12();
        // branch-free: the bit is a coin flip to the branch predictor
        let b = (self.code < bound) as u32;
        let m = 0u32.wrapping_sub(b); // all ones when b == 1
        self.code -= bound & !m;
        self.range = (bound & m) | ((self.range - bound) & !m);
        p.update(b);
        self.norm();
        b
    }
    #[inline(always)]
    fn bypass(&mut self, _b: u32) -> u32 {
        self.range >>= 1;
        let b = if self.code < self.range {
            1
        } else {
            self.code -= self.range;
            0
        };
        self.norm();
        b
    }
    fn fail(&mut self) {
        self.bad = true;
    }
    fn failed(&self) -> bool {
        self.bad
    }
}

// ------------------------------------------------------------ residual models

const NK: usize = 12; // residual contexts per component
const NG: usize = 20; // Exp-Golomb prefix positions
const MAX_EXP: usize = 17; // longest prefix accepted (|e| < 2^18)

struct Models {
    z: [[Prob; NK]; 2],
    g: [[[Prob; NG]; NK]; 2],
    m: [[Prob; NG]; 2],
}

impl Models {
    fn new() -> Box<Models> {
        Box::new(Models {
            z: [[Prob::INIT; NK]; 2],
            g: [[[Prob::INIT; NG]; NK]; 2],
            m: [[Prob::INIT; NG]; 2],
        })
    }
}

#[inline]
fn med(a: i32, b: i32, c: i32) -> i32 {
    let (mn, mx) = if a < b { (a, b) } else { (b, a) };
    if c >= mx {
        mn
    } else if c <= mn {
        mx
    } else {
        a + b - c
    }
}

#[inline]
fn bucket(a: u32) -> usize {
    match a {
        0 => 0,
        1..=2 => 1,
        3..=5 => 2,
        6..=11 => 3,
        12..=29 => 4,
        _ => 5,
    }
}

/// One signed residual of component `c` in context `k`.
#[inline(always)]
fn code_resid<R: Rc>(rc: &mut R, m: &mut Models, c: usize, k: usize, e: i32) -> i32 {
    if rc.bit(&mut m.z[c][k], (e != 0) as u32) == 0 {
        return 0;
    }
    let neg = rc.bypass((e < 0) as u32);
    let v = e.unsigned_abs();
    let n_in = if R::ENC { (31 - v.leading_zeros()) as usize } else { 0 };
    let mut n = 0usize;
    loop {
        if n >= MAX_EXP {
            rc.fail();
            return 0;
        }
        if rc.bit(&mut m.g[c][k][n], (n_in > n) as u32) == 0 {
            break;
        }
        n += 1;
    }
    let mut out: u32 = 1 << n;
    if n > 0 {
        let top = rc.bit(&mut m.m[c][n], (v >> (n - 1)) & 1);
        out |= top << (n - 1);
        for j in (0..n - 1).rev() {
            let b = rc.bypass((v >> j) & 1);
            out |= b << j;
        }
    }
    if neg != 0 { -(out as i32) } else { out as i32 }
}

/// Copies a `w * h` plane into a buffer with a zero border above and left, so
/// that the neighbours (left, up, up-left) of every block exist. With zeros
/// outside, the median of (left, up, up-left) is exactly "left on the first row,
/// up on the first column, 0 for the first block", which is the format's rule.
fn pad<T: Copy + Default>(w: usize, h: usize, src: &[T]) -> Vec<T> {
    let st = w + 1;
    let mut o = vec![T::default(); st * (h + 1)];
    if src.len() == w * h {
        for y in 0..h {
            o[(y + 1) * st + 1..(y + 2) * st].copy_from_slice(&src[y * w..(y + 1) * w]);
        }
    }
    o
}

fn unpad<T: Copy>(w: usize, h: usize, src: &[T], dst: &mut [T]) {
    let st = w + 1;
    for y in 0..h {
        dst[y * w..(y + 1) * w].copy_from_slice(&src[(y + 1) * st + 1..(y + 2) * st]);
    }
}

/// Residual context of one component of a block: from the residual sizes of
/// the neighbours and, for y, the x residual of the same block.
#[inline(always)]
fn ctx(a: u32, c: usize, rx: u32) -> usize {
    let k = bucket(a);
    if c == 1 && rx > 0 { k + 6 } else { k }
}

/// Codes a plane of `w * h` two-component integer vectors by spatial median
/// prediction. `t` is the input of the encoder and the output of the decoder.
/// `limit` bounds the decoded values.
fn code_plane<R: Rc>(rc: &mut R, w: usize, h: usize, t: &mut [[i32; 2]], limit: i32) {
    let mut m = Models::new();
    let st = w + 1;
    let mut pt = pad(w, h, if R::ENC { t } else { &[] });
    let mut r = vec![[0u32; 2]; st * (h + 1)];
    for y in 0..h {
        for x in 0..w {
            let i = (y + 1) * st + x + 1;
            let mut rx = 0u32;
            for c in 0..2 {
                let p = med(pt[i - 1][c], pt[i - st][c], pt[i - st - 1][c]);
                let a = r[i - 1][c] + r[i - st][c] + r[i - st - 1][c] + rx;
                let e = code_resid(rc, &mut m, c, ctx(a, c, rx), if R::ENC { pt[i][c] - p } else { 0 });
                let v = p + e;
                if !R::ENC && v.abs() > limit {
                    rc.fail();
                }
                pt[i][c] = v;
                let ea = e.unsigned_abs().min(1 << 20);
                r[i][c] = ea;
                if c == 0 {
                    rx = ea;
                }
            }
        }
        if rc.failed() {
            return;
        }
    }
    if !R::ENC {
        unpad(w, h, &pt, t);
    }
}

/// The mask + difference plane of the second vectors. `d` holds `v0 - v1`
/// (zero where there is none) and is input (encoder) or output (decoder).
/// `other` is the other direction's plane, when known.
fn code_second<R: Rc>(rc: &mut R, w: usize, h: usize, d: &mut [[i32; 2]], other: Option<&[[i32; 2]]>) {
    let mut m = Models::new();
    let mut mp = [Prob::INIT; 8];
    let st = w + 1;
    let mut pd = pad(w, h, if R::ENC { d } else { &[] });
    let mut r = vec![[0u32; 2]; st * (h + 1)];
    let mask = |v: &[i32; 2]| (v[0] != 0 || v[1] != 0) as usize;
    for y in 0..h {
        for x in 0..w {
            let i = (y + 1) * st + x + 1;
            let om = other.map_or(0, |o| mask(&o[y * w + x]));
            let has = rc.bit(&mut mp[mask(&pd[i - 1]) + mask(&pd[i - st]) * 2 + om * 4], mask(&pd[i]) as u32);
            if has == 0 {
                pd[i] = [0; 2];
                continue;
            }
            let mut rx = 0u32;
            for c in 0..2 {
                let p = med(pd[i - 1][c], pd[i - st][c], pd[i - st - 1][c]);
                let a = r[i - 1][c] + r[i - st][c] + r[i - st - 1][c] + rx;
                let e = code_resid(rc, &mut m, c, ctx(a, c, rx), if R::ENC { pd[i][c] - p } else { 0 });
                let v = p + e;
                if !R::ENC && v.abs() > 2 * MAX_VEC as i32 {
                    rc.fail();
                }
                pd[i][c] = v;
                let ea = e.unsigned_abs().min(1 << 20);
                r[i][c] = ea;
                if c == 0 {
                    rx = ea;
                }
            }
        }
        if rc.failed() {
            return;
        }
    }
    if !R::ENC {
        unpad(w, h, &pd, d);
    }
}

/// HUD bits of one direction; `other` is the other direction's plane if known.
fn code_hud<R: Rc>(rc: &mut R, w: usize, h: usize, hud: &mut [u8], other: Option<&[u8]>) {
    const NODES: usize = 1 << HUD_BITS;
    let mut pr = [Prob::INIT; 8 * NODES];
    let st = w + 1;
    let mut ph = pad(w, h, if R::ENC { hud } else { &[] });
    for y in 0..h {
        for x in 0..w {
            let i = (y + 1) * st + x + 1;
            let nz = |j: usize| (ph[j] != 0) as usize;
            let cnt = nz(i - 1) + nz(i - st) + nz(i - st - 1);
            let oc = other.map_or(0, |o| (o[y * w + x] != 0) as usize);
            let base = (cnt * 2 + oc) * NODES;
            let v = ph[i] as u32;
            let mut node = 1usize;
            for b in (0..HUD_BITS).rev() {
                let bit = rc.bit(&mut pr[base + node], (v >> b) & 1);
                node = node * 2 + bit as usize;
            }
            ph[i] = (node - NODES) as u8;
        }
        if rc.failed() {
            return;
        }
    }
    if !R::ENC {
        unpad(w, h, &ph, hud);
    }
}

// ------------------------------------------------------------------- the API

/// A rough size of coding `t` by median prediction, to pick the direction 1 mode.
fn proxy(w: usize, h: usize, t: &[[i32; 2]]) -> u64 {
    let st = w + 1;
    let pt = pad(w, h, t);
    let mut s = 0u64;
    for y in 0..h {
        for x in 0..w {
            let i = (y + 1) * st + x + 1;
            for c in 0..2 {
                let e = (pt[i][c] - med(pt[i - 1][c], pt[i - st][c], pt[i - st - 1][c])).unsigned_abs();
                if e != 0 {
                    s += 3 + 2 * (32 - e.leading_zeros()) as u64;
                }
            }
        }
    }
    s
}

/// Writes the packet for `f` (see the module docs). Never fails: the field is
/// first brought into [`Field::canonical`] form (clamped vectors, a
/// non-finite camera left out).
pub fn encode(f: &Field) -> Vec<u8> {
    let owned;
    let f = if f.is_canonical() {
        f
    } else {
        owned = f.canonical();
        &owned
    };
    let (w, h) = (f.gw as usize, f.gh as usize);
    let n = w * h;
    let has_v0 = !f.v0[0].is_empty();
    let has_hud = !f.hud[0].is_empty();
    let to_i = |v: &[[i16; 2]]| -> Vec<[i32; 2]> { v.iter().map(|a| [a[0] as i32, a[1] as i32]).collect() };
    let t0 = to_i(&f.v1[0]);
    let t1 = to_i(&f.v1[1]);
    let sum: Vec<[i32; 2]> = (0..n).map(|i| [t1[i][0] + t0[i][0], t1[i][1] + t0[i][1]]).collect();
    let neg = proxy(w, h, &sum) < proxy(w, h, &t1);

    let mut flags = 0u8;
    if f.camera.is_some() {
        flags |= F_CAMERA;
    }
    if has_v0 {
        flags |= F_V0;
    }
    if has_hud {
        flags |= F_HUD;
    }
    if neg {
        flags |= F_NEG;
    }
    if f.ui.is_some() {
        flags |= F_UI;
    }
    let mut out = Vec::with_capacity(HEADER_LEN + 28 + n);
    out.push(if f.ui.is_some() { VERSION } else { VERSION_PLAIN });
    out.push(flags);
    out.extend_from_slice(&f.prev_delta_us.to_be_bytes());
    for v in [f.width, f.height, f.gw, f.gh] {
        out.extend_from_slice(&v.to_be_bytes());
    }
    if let Some(c) = f.camera {
        for v in c {
            out.extend_from_slice(&v.to_be_bytes());
        }
    }

    if let Some(u) = &f.ui {
        out.extend_from_slice(&u.seq.to_be_bytes());
    }

    let mut rc = Enc::new();
    let mut a = t0;
    code_plane(&mut rc, w, h, &mut a, 0);
    let mut b = if neg { sum } else { t1 };
    code_plane(&mut rc, w, h, &mut b, 0);
    if has_v0 {
        let diff: Vec<Vec<[i32; 2]>> = (0..2)
            .map(|d| {
                (0..n)
                    .map(|i| [(f.v0[d][i][0] - f.v1[d][i][0]) as i32, (f.v0[d][i][1] - f.v1[d][i][1]) as i32])
                    .collect()
            })
            .collect();
        let mut d0 = diff[0].clone();
        code_second(&mut rc, w, h, &mut d0, None);
        let mut d1 = diff[1].clone();
        code_second(&mut rc, w, h, &mut d1, Some(&diff[0]));
    }
    if has_hud {
        let mut h0 = f.hud[0].clone();
        code_hud(&mut rc, w, h, &mut h0, None);
        let mut h1 = f.hud[1].clone();
        code_hud(&mut rc, w, h, &mut h1, Some(&f.hud[0]));
    }
    if let Some(u) = &f.ui {
        ui::code(&mut rc, f.width, f.height, &mut u.clone());
    }
    out.extend_from_slice(&rc.finish());
    out
}

/// Reads a packet. Any input is safe: it returns an error rather than panic,
/// and allocates only after the grid passed its checks.
pub fn decode(data: &[u8]) -> Result<Field> {
    if data.len() < HEADER_LEN {
        return Err(Error::Short);
    }
    if data[0] != VERSION && data[0] != VERSION_PLAIN {
        return Err(Error::Version(data[0]));
    }
    let flags = data[1];
    // version 2 exists for the mask: exactly its packets carry one
    if flags & F_RESERVED != 0 || (flags & F_UI != 0) != (data[0] == VERSION) {
        return Err(Error::Flags(flags));
    }
    let be16 = |o: usize| u16::from_be_bytes([data[o], data[o + 1]]);
    let prev_delta_us = u32::from_be_bytes([data[2], data[3], data[4], data[5]]);
    let (width, height, gw, gh) = (be16(6), be16(8), be16(10), be16(12));
    if !(MIN_SIDE..=MAX_SIDE).contains(&width) || !(MIN_SIDE..=MAX_SIDE).contains(&height) {
        return Err(Error::Grid);
    }
    if grid_for(width, height) != (gw, gh) || gw as usize * gh as usize > MAX_BLOCKS {
        return Err(Error::Grid);
    }
    let mut pos = HEADER_LEN;
    let camera = if flags & F_CAMERA != 0 {
        let mut c = [0f32; 6];
        for v in c.iter_mut() {
            let b = data.get(pos..pos + 4).ok_or(Error::Short)?;
            *v = f32::from_be_bytes([b[0], b[1], b[2], b[3]]);
            if !v.is_finite() {
                return Err(Error::Camera);
            }
            pos += 4;
        }
        Some(c)
    } else {
        None
    };
    let mut ui = None;
    if flags & F_UI != 0 {
        let b = data.get(pos..pos + 4).ok_or(Error::Short)?;
        ui = Some(ui::UiUpdate { seq: u32::from_be_bytes([b[0], b[1], b[2], b[3]]), ..Default::default() });
        pos += 4;
    }
    let (w, h) = (gw as usize, gh as usize);
    let n = w * h;
    let mut rc = Dec::new(&data[pos..]);
    let lim = MAX_VEC as i32;
    let mut a = vec![[0i32; 2]; n];
    code_plane(&mut rc, w, h, &mut a, lim);
    let mut b = vec![[0i32; 2]; n];
    code_plane(&mut rc, w, h, &mut b, 2 * lim);
    if rc.failed() {
        return Err(Error::Body);
    }
    if flags & F_NEG != 0 {
        for i in 0..n {
            for c in 0..2 {
                b[i][c] -= a[i][c];
            }
        }
    }
    let to_v = |t: &[[i32; 2]]| -> Result<Vec<[i16; 2]>> {
        t.iter()
            .map(|v| if v[0].abs() <= lim && v[1].abs() <= lim { Ok([v[0] as i16, v[1] as i16]) } else { Err(Error::Body) })
            .collect()
    };
    let mut f = Field { width, height, gw, gh, prev_delta_us, camera, ..Field::default() };
    f.v1 = [to_v(&a)?, to_v(&b)?];
    if flags & F_V0 != 0 {
        let mut d0 = vec![[0i32; 2]; n];
        code_second(&mut rc, w, h, &mut d0, None);
        let mut d1 = vec![[0i32; 2]; n];
        code_second(&mut rc, w, h, &mut d1, Some(&d0));
        if rc.failed() {
            return Err(Error::Body);
        }
        for (d, dd) in [d0, d1].iter().enumerate() {
            let mut v = Vec::with_capacity(n);
            for i in 0..n {
                let (x, y) = (f.v1[d][i][0] as i32 + dd[i][0], f.v1[d][i][1] as i32 + dd[i][1]);
                if x.abs() > lim || y.abs() > lim {
                    return Err(Error::Body);
                }
                v.push([x as i16, y as i16]);
            }
            f.v0[d] = v;
        }
    }
    if flags & F_HUD != 0 {
        let mut h0 = vec![0u8; n];
        code_hud(&mut rc, w, h, &mut h0, None);
        let mut h1 = vec![0u8; n];
        code_hud(&mut rc, w, h, &mut h1, Some(&h0));
        f.hud = [h0, h1];
    }
    if let Some(u) = &mut ui {
        if !rc.failed() {
            ui::code(&mut rc, width, height, u);
        }
        f.ui = ui;
    }
    if rc.failed() || rc.pos != data.len() - pos {
        return Err(Error::Body);
    }
    // Normalise (an all-equal v0 plane, an all-zero HUD) so the result is one
    // canonical form whatever a foreign encoder wrote.
    Ok(f.into_canonical())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn range(&mut self, lo: i32, hi: i32) -> i32 {
            lo + (self.next() % (hi - lo + 1) as u64) as i32
        }
    }

    fn field(w: u16, h: u16, f: impl Fn(usize, usize, usize) -> [i16; 2]) -> Field {
        let mut o = Field::zeroed(w, h);
        o.prev_delta_us = 16_667;
        let (gw, gh) = (o.gw as usize, o.gh as usize);
        for d in 0..2 {
            for y in 0..gh {
                for x in 0..gw {
                    o.v1[d][y * gw + x] = f(d, x, y);
                }
            }
        }
        o
    }

    fn rt(f: &Field) -> usize {
        let bytes = encode(f);
        let g = decode(&bytes).unwrap_or_else(|e| panic!("decode failed: {e}"));
        assert_eq!(g, f.canonical());
        assert!(g.is_canonical(), "decode output must be canonical");
        assert_eq!(g.canonical(), g);
        bytes.len()
    }

    #[test]
    fn grid_matches_library() {
        assert_eq!(grid_for(1920, 1080), (60, 34));
        assert_eq!(grid_for(3840, 2160), (120, 68));
        assert_eq!(grid_for(7680, 4320), (240, 135));
        assert_eq!(grid_for(1366, 768), (43, 24)); // 341.5 -> 342 (even), 192
        assert_eq!(grid_for(16, 16), (1, 1));
        assert_eq!(grid_for(17, 19), (1, 1));
        assert_eq!(grid_for(1282, 722), (40, 23)); // 320.5 -> 320, 180.5 -> 180
    }

    #[test]
    fn still_pan_zoom_layers() {
        let still = field(1920, 1080, |_, _, _| [0, 0]);
        let n_still = rt(&still);
        assert!(n_still < 60, "{n_still}");
        let pan = field(1920, 1080, |d, _, _| if d == 0 { [12, -5] } else { [-12, 5] });
        assert!(rt(&pan) < 80);
        let zoom = field(1920, 1080, |d, x, y| {
            let s = if d == 0 { 1 } else { -1 };
            [(s * (x as i32 - 30) / 2) as i16, (s * (y as i32 - 17) / 2) as i16]
        });
        rt(&zoom);
        let layers = field(1920, 1080, |d, x, y| {
            let s: i16 = if d == 0 { 1 } else { -1 };
            if (20..40).contains(&x) && (10..25).contains(&y) { [s * 30, s * 2] } else { [s * -3, 0] }
        });
        rt(&layers);
    }

    #[test]
    fn second_vectors_hud_camera() {
        let mut f = field(1920, 1080, |d, x, y| [(x as i16 / 4) * if d == 0 { 1 } else { -1 }, y as i16 / 8]);
        let n = f.v1[0].len();
        f.v0 = [f.v1[0].clone(), f.v1[1].clone()];
        f.hud = [vec![0; n], vec![0; n]];
        for i in (0..n).step_by(7) {
            f.v0[0][i][0] += 9;
            f.v0[1][i][1] -= 3;
            f.hud[0][i] = 1;
            f.hud[1][(i + 3) % n] = 1;
        }
        f.camera = Some([1.0, 0.0, 0.5, 0.0, 1.0, -0.25]);
        rt(&f);
        // an all-zero HUD and an all-equal v0 cost nothing
        let mut g = f.clone();
        g.hud = [vec![0; n], vec![0; n]];
        g.v0 = [g.v1[0].clone(), g.v1[1].clone()];
        g.camera = None;
        let bytes = encode(&g);
        assert_eq!(bytes[1] & (F_V0 | F_HUD), 0);
        assert_eq!(decode(&bytes).unwrap(), g.canonical());
        assert!(g.canonical().hud[0].is_empty() && g.canonical().v0[0].is_empty());
    }

    #[test]
    fn random_extremes_and_sizes() {
        let mut r = Rng(0x9E3779B97F4A7C15);
        for &(w, h) in &[(16u16, 16u16), (17, 19), (33, 47), (64, 1080), (1920, 17), (1366, 768), (1282, 722), (3840, 2160)] {
            for kind in 0..3 {
                let mut f = field(w, h, |_, _, _| [0, 0]);
                let n = f.v1[0].len();
                for d in 0..2 {
                    for i in 0..n {
                        f.v1[d][i] = match kind {
                            0 => [r.range(-4096, 4096) as i16, r.range(-4096, 4096) as i16],
                            1 => [
                                if r.next() & 1 == 0 { 4096 } else { -4096 },
                                if r.next() & 1 == 0 { 4096 } else { -4096 },
                            ],
                            _ => [r.range(-3, 3) as i16, r.range(-3, 3) as i16],
                        };
                    }
                }
                f.v0 = [f.v1[0].clone(), f.v1[1].clone()];
                f.hud = [vec![0; n], vec![0; n]];
                for i in 0..n {
                    if r.next() % 5 == 0 {
                        f.v0[0][i] = [r.range(-4096, 4096) as i16, r.range(-4096, 4096) as i16];
                        f.v0[1][i] = [r.range(-4096, 4096) as i16, 0];
                    }
                    f.hud[0][i] = (r.next() & 1) as u8;
                    f.hud[1][i] = (r.next() & 1) as u8;
                }
                if kind == 1 {
                    f.camera = Some([f32::MAX, f32::MIN_POSITIVE, -0.0, 1e-30, 3.5, -7.0]);
                }
                rt(&f);
            }
        }
        // out-of-range input is clamped, a non-finite camera dropped
        let mut f = field(64, 64, |_, _, _| [i16::MAX, i16::MIN]);
        f.camera = Some([f32::NAN, 0.0, 0.0, 0.0, 0.0, 0.0]);
        let g = decode(&encode(&f)).unwrap();
        assert_eq!(g.v1[0][0], [MAX_VEC, -MAX_VEC]);
        assert_eq!(g.camera, None);
    }

    #[test]
    fn golden() {
        let mut f = field(160, 96, |d, x, y| {
            let s: i16 = if d == 0 { 1 } else { -1 };
            [s * (x as i16 * 2 - 3 + ((x * y) % 3) as i16), s * (y as i16 - 1)]
        });
        f.prev_delta_us = 16_667;
        let n = f.v1[0].len();
        f.v0 = [f.v1[0].clone(), f.v1[1].clone()];
        f.v0[0][3][0] += 5;
        f.v0[1][8][1] -= 40;
        f.hud = [vec![0; n], vec![0; n]];
        f.hud[1][3] = 1;
        f.hud[0][7] = 1;
        f.camera = Some([1.0, 0.0, 2.5, 0.0, 1.0, -0.5]);
        let bytes = encode(&f);
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, GOLDEN, "golden packet changed (a format change must bump VERSION)");
        assert_eq!(decode(&bytes).unwrap(), f.canonical());
    }
    const GOLDEN: &str = "010f0000411b00a00060000500033f8000000000000040200000000000003f800000bf000000115fb05a52cd6b05104b596fc4b49cf9ac79834e";

    #[test]
    fn errors() {
        let f = field(64, 48, |_, _, _| [1, 1]);
        let ok = encode(&f);
        assert_eq!(decode(&[]), Err(Error::Short));
        let mut v = ok.clone();
        v[0] = 3;
        assert_eq!(decode(&v), Err(Error::Version(3)));
        v[0] = 2; // version 2 without a mask is none
        assert!(matches!(decode(&v), Err(Error::Flags(_))));
        let mut v = ok.clone();
        v[1] |= 0x80;
        assert!(matches!(decode(&v), Err(Error::Flags(_))));
        let mut v = ok.clone();
        v[10] = 0;
        v[11] = 9; // wrong gw
        assert_eq!(decode(&v), Err(Error::Grid));
        let mut v = ok.clone();
        v.push(0);
        assert_eq!(decode(&v), Err(Error::Body));
        let mut c = f.clone();
        c.camera = Some([0.0; 6]);
        let mut v = encode(&c);
        v[HEADER_LEN..HEADER_LEN + 4].copy_from_slice(&f32::INFINITY.to_be_bytes());
        assert_eq!(decode(&v), Err(Error::Camera));
        // a huge claimed grid is refused before any allocation
        let mut v = ok.clone();
        v[6..8].copy_from_slice(&u16::MAX.to_be_bytes());
        assert_eq!(decode(&v), Err(Error::Grid));
    }

    #[test]
    fn truncation_at_every_length() {
        let mut f = field(256, 144, |d, x, y| [(x as i16) * if d == 0 { 1 } else { -1 }, y as i16]);
        let n = f.v1[0].len();
        f.v0 = [f.v1[0].clone(), f.v1[1].clone()];
        f.v0[0][2][0] += 3;
        f.hud = [vec![0; n], vec![1; n]];
        f.camera = Some([1.0; 6]);
        let bytes = encode(&f);
        assert_eq!(decode(&bytes).unwrap(), f.canonical());
        for len in 0..bytes.len() {
            assert!(decode(&bytes[..len]).is_err(), "len {len} of {} decoded", bytes.len());
        }
    }

    #[test]
    fn random_and_bit_flipped_input_never_panics() {
        let mut r = Rng(0xDEADBEEF12345);
        let mut f = field(640, 360, |d, x, y| [(x as i16 - 10) * if d == 0 { 1 } else { -1 }, (y as i16) / 2]);
        let n = f.v1[0].len();
        f.v0 = [f.v1[0].clone(), f.v1[1].clone()];
        f.v0[1][5][1] -= 7;
        f.hud = [vec![1; n], vec![0; n]];
        f.camera = Some([1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);
        let good = encode(&f);
        let mut ok = 0u32;
        for it in 0..120_000u32 {
            let buf: Vec<u8> = match it % 4 {
                0 => {
                    // pure noise, sometimes with a plausible header
                    let len = r.range(0, 300) as usize;
                    let mut v: Vec<u8> = (0..len).map(|_| r.next() as u8).collect();
                    if it % 8 == 0 && v.len() >= HEADER_LEN {
                        v[0] = VERSION;
                        v[1] &= 0x0F;
                        v[6..14].copy_from_slice(&[0x01, 0x40, 0x00, 0xB4, 0x00, 0x05, 0x00, 0x03]);
                    }
                    v
                }
                1 | 2 => {
                    let mut v = good.clone();
                    for _ in 0..r.range(1, 4) {
                        let i = (r.next() as usize) % v.len();
                        v[i] ^= 1 << (r.next() % 8);
                    }
                    v
                }
                _ => {
                    let mut v = good.clone();
                    v.truncate((r.next() as usize) % (good.len() + 1));
                    for _ in 0..2 {
                        if !v.is_empty() {
                            let i = (r.next() as usize) % v.len();
                            v[i] = r.next() as u8;
                        }
                    }
                    v
                }
            };
            if decode(&buf).is_ok() {
                ok += 1;
            }
        }
        eprintln!("{ok} of 120000 mutated inputs happened to decode");
    }

    #[test]
    fn timing_1080p() {
        let mut r = Rng(42);
        let mut f = field(1920, 1080, |d, x, y| {
            let s: i16 = if d == 0 { 1 } else { -1 };
            [s * (x as i16 / 3 - 8), s * (y as i16 / 5 - 3)]
        });
        let n = f.v1[0].len();
        f.hud = [vec![0; n], vec![0; n]];
        for i in 0..n {
            f.v1[0][i][0] += r.range(-2, 2) as i16;
            f.v1[1][i][1] += r.range(-2, 2) as i16;
        }
        f.v0 = [f.v1[0].clone(), f.v1[1].clone()];
        for i in 0..n {
            if r.next() % 20 == 0 {
                f.v0[0][i][0] = f.v1[0][i][0] + 6;
            }
            f.hud[0][i] = (r.next() % 3 == 0) as u8;
        }
        f.camera = Some([1.0; 6]);
        // best of many runs: a loaded machine only ever makes a run slower
        let (mut be, mut bd) = (f64::MAX, f64::MAX);
        let mut len = 0;
        for _ in 0..300 {
            let t = std::time::Instant::now();
            let b = encode(&f);
            be = be.min(t.elapsed().as_secs_f64() * 1e3);
            len = b.len();
            let t = std::time::Instant::now();
            let g = decode(&b).unwrap();
            bd = bd.min(t.elapsed().as_secs_f64() * 1e3);
            assert_eq!(g.gw, 60);
        }
        let per = be + bd;
        eprintln!("1080p encode {be:.3} ms + decode {bd:.3} ms = {per:.3} ms, {len} bytes (best of 300)");
        if !cfg!(debug_assertions) {
            // the goal is well under 0.5 ms on a quiet core; this only catches a blow-up
            assert!(per < 1.5, "{per} ms");
        }
    }

    /// Size check on real fields: `MOTION_FLD_DIR=<dir> cargo test --release -p
    /// simple-screensharing-protocol -- --ignored size_check --nocapture`.
    /// Files `*.fld` hold one pair each: u16 LE w, h, gw, gh, then for both
    /// directions n x (i16 v1 x,y, i16 v0 x,y, u8 hud).
    #[test]
    #[ignore]
    fn size_check() {
        let dir = std::env::var("MOTION_FLD_DIR").expect("MOTION_FLD_DIR");
        let mut names: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
        names.sort();
        for p in names {
            let d = std::fs::read(&p).unwrap();
            let u = |o: usize| u16::from_le_bytes([d[o], d[o + 1]]);
            let i = |o: usize| i16::from_le_bytes([d[o], d[o + 1]]);
            let mut f = Field { width: u(0), height: u(2), gw: u(4), gh: u(6), prev_delta_us: 16667, ..Field::default() };
            let n = f.gw as usize * f.gh as usize;
            let mut o = 8;
            for dir in 0..2 {
                for _ in 0..n {
                    f.v1[dir].push([i(o), i(o + 2)]);
                    f.v0[dir].push([i(o + 4), i(o + 6)]);
                    f.hud[dir].push(if std::env::var("MOTION_FLD_NOHUD").is_ok() { 0 } else { d[o + 8] });
                    o += 9;
                }
            }
            let b = encode(&f);
            assert_eq!(decode(&b).unwrap(), f.canonical());
            let (mut te, mut td) = (f64::MAX, f64::MAX);
            for _ in 0..20 {
                let t = std::time::Instant::now();
                let b = encode(&f);
                te = te.min(t.elapsed().as_secs_f64() * 1e3);
                let t = std::time::Instant::now();
                let _ = decode(&b).unwrap();
                td = td.min(t.elapsed().as_secs_f64() * 1e3);
            }
            println!("SIZE {} {} {te:.3} {td:.3}", p.file_name().unwrap().to_string_lossy(), b.len());
        }
    }
}
