//! The stage's geometry as pure functions (a port of the replica's `bestRows` / `gridRects` /
//! `layoutArena` / float maths, `superdoc/ui/replica/index.html`), so it can be tested without egui
//! running. Everything is relative to the arena's top-left corner; `w` x `h` is the arena size.
//!
//! - **Split / Crop** share one grid ([`grid_counts`], [`Grid`]): rows of tiles filled in order, the shape
//!   fixed by the tile count and the arena's orientation (never by picture area). Split draws each picture whole ([`contain`]) in its cell,
//!   Crop fills the cell (the video is cropped around its centre). Resize bars ([`Bar`]) sit **midway
//!   between the two visible pictures**, not on the cell edge, and [`drag_bar`] finds the split that puts
//!   the bar under the pointer.
//! - **Floating** windows ([`FRect`], fractions of the arena) always keep their stream's aspect ratio
//!   ([`fit_float`]); [`resize_float`] moves the corner to the nearest point of the window's diagonal.

use egui::{Rect, Vec2, pos2, vec2};
use simple_screensharing_client::rooms::GridDirection;

/// Gap between tiles (`--tile-gap`); also the resize bars' resting width.
pub const GAP: f32 = crate::theme::TILE_GAP;
/// A bar's hit area is its gap plus 3 px each side.
pub const BAR_HIT: f32 = GAP + 6.0;
/// Smallest share of a pair of cells either side of a bar may take.
const MIN_FR: f32 = 0.12;
/// Narrowest a floating window gets while resized (px).
pub const FLOAT_MIN_W: f32 = 160.0;

/// The largest rect of aspect ratio `ar` (w/h) centred in `cell`.
pub fn contain(cell: Rect, ar: f32) -> Rect {
    let (mut w, mut h) = (cell.width(), cell.width() / ar);
    if h > cell.height() {
        h = cell.height();
        w = h * ar;
    }
    Rect::from_center_size(cell.center(), vec2(w.max(0.0), h.max(0.0)))
}

/// Tiles per row for `n` tiles in `w` x `h`. The shape depends only on `n` and the arena's shape: with
/// `k = ceil(sqrt(n))`, a landscape arena (`w >= h`) has `k` columns, a portrait one has `ceil(n / k)`
/// columns; rows fill in order, only the last may be short. 4 is always 2x2, 3 always 2+1.
///
/// Past 4 tiles a landscape arena narrower than the pictures' 16:9 (an app on half a monitor) also takes the
/// portrait shape (`ceil(n / k)` columns, one more row) when that gives larger 16:9 pictures: 5 becomes 2+2+1
/// instead of 3+2 with letterboxed tiles. Only those two even shapes compete, so there is never a lopsided "T".
pub fn grid_counts(n: usize, w: f32, h: f32) -> Vec<usize> {
    if n == 0 {
        return Vec::new();
    }
    let k = (n as f32).sqrt().ceil() as usize;
    let tall = n.div_ceil(k);
    let cols = if w < h || (n > 4 && pic_w(n, tall, w, h) > pic_w(n, k, w, h) * 1.001) { tall } else { k };
    let mut counts = vec![cols; n / cols];
    if n % cols > 0 {
        counts.push(n % cols);
    }
    counts
}

/// [`grid_counts`] for the Layout menu's direction: Auto is [`grid_counts`] unchanged, Horizontal is one row of all `n`
/// tiles, Vertical one column.
///
/// Why one row / one column and not a grid that fills in that direction (issue #14): it is what
/// "side by side" / "stacked" literally ask for, and a direction-filled grid is the same shape as Auto for 3 tiles
/// (2+1), so the choice would do nothing there.
pub fn grid_counts_for(n: usize, w: f32, h: f32, direction: GridDirection) -> Vec<usize> {
    match direction {
        GridDirection::Auto => grid_counts(n, w, h),
        GridDirection::Horizontal if n == 0 => Vec::new(),
        GridDirection::Horizontal => vec![n],
        GridDirection::Vertical => vec![1; n],
    }
}

/// Width of a 16:9 picture in an even grid of `n` tiles in `cols` columns in `w` x `h` (gaps ignored: the
/// shape must not flip on a few pixels).
fn pic_w(n: usize, cols: usize, w: f32, h: f32) -> f32 {
    let rows = n.div_ceil(cols) as f32;
    (w / cols as f32).min(h / rows * 16.0 / 9.0)
}

/// The grid's rows and the share of the free height / width each row / column takes.
#[derive(Clone, Debug, PartialEq)]
pub struct Grid {
    pub counts: Vec<usize>,
    pub row_fr: Vec<f32>,
    pub col_fr: Vec<Vec<f32>>,
}

impl Grid {
    /// Equal rows, equal columns.
    pub fn even(counts: Vec<usize>) -> Self {
        let rows = counts.len().max(1) as f32;
        Self { row_fr: vec![1.0 / rows; counts.len()], col_fr: counts.iter().map(|&c| vec![1.0 / c as f32; c]).collect(), counts }
    }

    /// Every cell, row by row.
    pub fn cells(&self, w: f32, h: f32) -> Vec<Rect> {
        let avail_h = (h - GAP * (self.counts.len() as f32 - 1.0)).max(0.0);
        let mut out = Vec::new();
        let mut y = 0.0;
        for (i, &c) in self.counts.iter().enumerate() {
            let rh = self.row_fr[i] * avail_h;
            let avail_w = (w - GAP * (c as f32 - 1.0)).max(0.0);
            let mut x = 0.0;
            for j in 0..c {
                let cw = self.col_fr[i][j] * avail_w;
                out.push(Rect::from_min_size(pos2(x, y), vec2(cw, rh)));
                x += cw + GAP;
            }
            y += rh + GAP;
        }
        out
    }
}

/// A resize bar: `V` between columns `col` and `col + 1` of `row`; `H` between `row` and `row + 1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Bar {
    V { row: usize, col: usize },
    H { row: usize },
}

/// Where the pictures and the bars are.
pub struct Placed {
    /// One rect per tile, in order: the visible picture (Split) or the whole cell (Crop).
    pub pics: Vec<Rect>,
    /// Each bar's hit rect ([`BAR_HIT`] thick). A `V` bar is as tall as its row, an `H` bar as wide as the arena.
    pub bars: Vec<(Bar, Rect)>,
}

/// Lay `grid` out in `w` x `h` for tiles of aspect ratios `ars`.
pub fn place(grid: &Grid, ars: &[f32], w: f32, h: f32, crop: bool) -> Placed {
    let cells = grid.cells(w, h);
    let pics: Vec<Rect> = cells.iter().zip(ars).map(|(c, &ar)| if crop { *c } else { contain(*c, ar) }).collect();
    let mut bars = Vec::new();
    let mut first = 0;
    for (i, &c) in grid.counts.iter().enumerate() {
        for j in 0..c.saturating_sub(1) {
            let (a, b) = (pics[first + j], pics[first + j + 1]);
            let cell = cells[first + j];
            // Midway between the pictures you see, not the cells: a letterboxed picture leaves the cell edge off-centre.
            let x = (a.right() + b.left() - BAR_HIT) / 2.0;
            bars.push((Bar::V { row: i, col: j }, Rect::from_min_size(pos2(x, cell.top()), vec2(BAR_HIT, cell.height()))));
        }
        let next = first + c;
        if let Some(&n) = grid.counts.get(i + 1) {
            let bottom = pics[first..next].iter().map(|r| r.bottom()).fold(f32::MIN, f32::max);
            let top = pics[next..next + n].iter().map(|r| r.top()).fold(f32::MAX, f32::min);
            bars.push((Bar::H { row: i }, Rect::from_min_size(pos2(0.0, (bottom + top - BAR_HIT) / 2.0), vec2(w, BAR_HIT))));
        }
        first = next;
    }
    Placed { pics, bars }
}

/// The coordinate a bar is dragged along (x of a `V` bar, y of an `H` bar).
pub fn bar_center(bar: Bar, rect: Rect) -> f32 {
    match bar {
        Bar::V { .. } => rect.center().x,
        Bar::H { .. } => rect.center().y,
    }
}

/// `start` with `bar` moved so that it is centred on `want` (same axis as [`bar_center`]), or as close as
/// the limits allow. The bar follows the pictures, which move slower than the cell edge (a picture only grows
/// while its cell limits it), so this searches the split that puts the bar there instead of moving the edge by
/// the pointer's distance.
pub fn drag_bar(start: &Grid, bar: Bar, want: f32, ars: &[f32], w: f32, h: f32, crop: bool) -> Grid {
    let mut g = start.clone();
    let tot = match bar {
        Bar::V { row, col } => start.col_fr[row][col] + start.col_fr[row][col + 1],
        Bar::H { row } => start.row_fr[row] + start.row_fr[row + 1],
    };
    let set = |g: &mut Grid, f: f32| match bar {
        Bar::V { row, col } => {
            g.col_fr[row][col] = f;
            g.col_fr[row][col + 1] = tot - f;
        }
        Bar::H { row } => {
            g.row_fr[row] = f;
            g.row_fr[row + 1] = tot - f;
        }
    };
    let (mut lo, mut hi) = (MIN_FR.min(tot / 2.0), (tot - MIN_FR).max(tot / 2.0));
    for _ in 0..24 {
        let f = (lo + hi) / 2.0;
        set(&mut g, f);
        let here = place(&g, ars, w, h, crop).bars.iter().find(|(b, _)| *b == bar).map_or(want, |(b, r)| bar_center(*b, *r));
        if here < want {
            lo = f;
        } else {
            hi = f;
        }
    }
    set(&mut g, (lo + hi) / 2.0);
    g
}

/// A floating window as fractions of the arena.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl FRect {
    pub fn from_rect(r: Rect, w: f32, h: f32) -> Self {
        Self { x: r.min.x / w, y: r.min.y / h, w: r.width() / w, h: r.height() / h }
    }

    pub fn to_rect(self, w: f32, h: f32) -> Rect {
        Rect::from_min_size(pos2(self.x * w, self.y * h), vec2(self.w * w, self.h * h))
    }
}

/// `f` with the stream's aspect ratio `ar` restored (the width wins), inside the arena. A window has its
/// stream's ratio whatever layout or frame size it came from, so there are never black bars.
pub fn fit_float(mut f: FRect, ar: f32, w: f32, h: f32) -> FRect {
    f.w = f.w.min(1.0).min(h * ar / w);
    f.h = f.w * w / ar / h;
    f.x = f.x.min(1.0 - f.w).max(0.0);
    f.y = f.y.min(1.0 - f.h).max(0.0);
    f
}

/// The window `o` dragged by (`dx`, `dy`) px, kept inside the arena.
pub fn move_float(o: FRect, dx: f32, dy: f32, w: f32, h: f32) -> FRect {
    FRect { x: (o.x + dx / w).min(1.0 - o.w).max(0.0), y: (o.y + dy / h).min(1.0 - o.h).max(0.0), ..o }
}

/// The window `o` with its bottom-right corner dragged by (`dx`, `dy`) px. The corner goes to the point of the
/// window's diagonal nearest the pointer, so width and height both count, growing and shrinking (moving only
/// left or only up shrinks it too). The top-left corner stays; the size is capped by the arena and
/// [`FLOAT_MIN_W`].
pub fn resize_float(o: FRect, dx: f32, dy: f32, ar: f32, w: f32, h: f32) -> FRect {
    let want = (o.w * w + dx + (o.h * h + dy) / ar) / (1.0 + 1.0 / (ar * ar));
    let nw = want.min((1.0 - o.x) * w).min((1.0 - o.y) * h * ar).max(FLOAT_MIN_W);
    fit_float(FRect { w: nw / w, ..o }, ar, w, h)
}

// ---------------------------------------------------------------------------
// Webcam in picture (task I8): the replica's `snapPip` / `layoutPip` / `movePip`
// ---------------------------------------------------------------------------

/// How far a PIP sits from the edges of the visible picture on its spot (px; less when the picture is small).
pub const PIP_INSET: f32 = 12.0;
/// Smallest a PIP gets (px wide), unless the visible picture is smaller.
pub const PIP_MIN: f32 = 72.0;

/// A webcam's size and place inside its parent's picture, one per webcam and view (the replica's `pipPos`).
/// `w` is a fraction of the picture's width. The place is one of eight [`pip_at`] spots (`spot`, column and row 0..=2,
/// the middle excluded: the corners and the middle of each side), which is what survives layout changes, tile
/// resizes and fullscreen. Only while a drag is in progress is it free (`spot` is `None`, `x`/`y` are fractions of
/// the picture): on release it goes to the nearest spot ([`snap_pip`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PipPos {
    pub w: f32,
    pub spot: Option<(u8, u8)>,
    pub x: f32,
    pub y: f32,
}

impl Default for PipPos {
    /// A quarter of the picture's width (.24), bottom right.
    fn default() -> Self {
        Self { w: 0.24, spot: Some((2, 2)), x: 0.0, y: 0.0 }
    }
}

/// A corner of a PIP: the one that carries its resize handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Corner {
    pub right: bool,
    pub bottom: bool,
}

/// A PIP laid out in its parent tile (all rects relative to the tile's top-left): the PIP itself, the whole picture
/// (`pic`: bigger than the tile in Crop) and the part of it you can see (`vis`), the PIP's aspect ratio and where
/// its handle is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PipGeo {
    pub rect: Rect,
    pub pic: Rect,
    pub vis: Rect,
    pub ar: f32,
    pub corner: Corner,
}

/// Where a PIP of `size` starts along an axis of the visible picture (`origin`, `len`): column or row `i` of the
/// three (start, middle, end). The inset shrinks when the picture is barely bigger than the PIP.
pub fn pip_at(origin: f32, len: f32, size: f32, i: u8) -> f32 {
    let m = PIP_INSET.min((len - size) / 2.0).max(0.0);
    match i {
        0 => origin + m,
        1 => origin + (len - size) / 2.0,
        _ => origin + len - size - m,
    }
}

/// Crop pan: how far a picture of aspect `ar` filling a `tw` x `th` cell is shifted from the centre, in points, for the
/// normalised offset `pan` (-1..1 per axis, 0 = centred, 1 = the picture's edge flush with the cell's). It is a
/// fraction of the **overflow**, so it survives a cell resize. Clamped so the picture always covers the cell; an axis
/// with no overflow stays 0. Positive `pan.x` moves the picture right (shows more of its left side).
pub fn pan_shift(tw: f32, th: f32, ar: f32, pan: Vec2) -> Vec2 {
    let pw = tw.max(th * ar);
    let ph = pw / ar;
    vec2(pan.x.clamp(-1.0, 1.0) * ((pw - tw) / 2.0).max(0.0), pan.y.clamp(-1.0, 1.0) * ((ph - th) / 2.0).max(0.0))
}

/// The pan after the pointer moved `delta` points from where the drag began at `start`: the picture follows the
/// pointer 1:1 (grab the image), clamped to -1..1; an axis without overflow stays 0.
pub fn pan_drag(start: Vec2, delta: Vec2, tw: f32, th: f32, ar: f32) -> Vec2 {
    let pw = tw.max(th * ar);
    let ph = pw / ar;
    let axis = |s: f32, d: f32, over: f32| if over > 0.5 { (s + d / (over / 2.0)).clamp(-1.0, 1.0) } else { 0.0 };
    vec2(axis(start.x, delta.x, pw - tw), axis(start.y, delta.y, ph - th))
}

/// The picture of a stream of aspect `ar` in a `tw` x `th` tile, and what shows of it: all of it when contained
/// (Split, Floating), the centre when it fills the tile (Crop, `Fit::Cover`).
pub fn picture(tw: f32, th: f32, ar: f32, crop: bool) -> (Rect, Rect) {
    let pw = if crop { tw.max(th * ar) } else { tw.min(th * ar) };
    let ph = pw / ar;
    let pic = Rect::from_min_size(pos2((tw - pw) / 2.0, (th - ph) / 2.0), vec2(pw, ph));
    let vis = pic.intersect(Rect::from_min_size(pos2(0.0, 0.0), vec2(tw, th)));
    (pic, vis)
}

/// Place a webcam of aspect `a` inside a `tw` x `th` tile showing a stream of aspect `ar`. Size and place are
/// fractions of the **picture**, so they survive a tile resize and every layout; what is shown is clamped to the
/// visible part, so Crop does not lose the Split position (the stored value stays). *Why the handle faces the
/// middle:* a PIP pushed into a corner could otherwise only shrink, and in Floating its handle would land on the
/// window's own. `ar` of 0 or less counts as 16:9.
pub fn layout_pip(tw: f32, th: f32, ar: f32, a: f32, crop: bool, p: &PipPos) -> PipGeo {
    let ar = if ar > 0.0 { ar } else { 16.0 / 9.0 };
    let (pic, vis) = picture(tw, th, ar, crop);
    let w = (p.w * pic.width()).max(PIP_MIN).min(vis.width()).min(vis.height() * a);
    let h = w / a;
    let (x, y) = match p.spot {
        Some((i, j)) => (pip_at(vis.min.x, vis.width(), w, i), pip_at(vis.min.y, vis.height(), h, j)),
        None => (
            (pic.min.x + p.x * pic.width()).min(vis.max.x - w).max(vis.min.x),
            (pic.min.y + p.y * pic.height()).min(vis.max.y - h).max(vis.min.y),
        ),
    };
    let rect = Rect::from_min_size(pos2(x, y), vec2(w, h));
    let corner = Corner { right: rect.center().x <= vis.center().x, bottom: rect.center().y <= vis.center().y };
    PipGeo { rect, pic, vis, ar: a, corner }
}

/// The spot nearest to where a dragged PIP is.
pub fn nearest_spot(g: &PipGeo) -> (u8, u8) {
    let mut best = (f32::INFINITY, (2, 2));
    for i in 0..3u8 {
        for j in 0..3u8 {
            if (i, j) == (1, 1) {
                continue;
            }
            let at = pos2(pip_at(g.vis.min.x, g.vis.width(), g.rect.width(), i), pip_at(g.vis.min.y, g.vis.height(), g.rect.height(), j));
            let d = (at - g.rect.min).length();
            if d < best.0 {
                best = (d, (i, j));
            }
        }
    }
    best.1
}

/// Release of a drag: a PIP that was moved freely goes to the nearest spot. One that already has a spot (a click,
/// a resize) stays.
pub fn snap_pip(g: &PipGeo, p: &mut PipPos) {
    if p.spot.is_none() {
        p.spot = Some(nearest_spot(g));
    }
}

/// `p` for a PIP at `rect` in the picture `g.pic`.
fn store(g: &PipGeo, rect: Rect, p: &mut PipPos) {
    *p = PipPos { x: (rect.min.x - g.pic.min.x) / g.pic.width(), y: (rect.min.y - g.pic.min.y) / g.pic.height(), w: rect.width() / g.pic.width(), spot: p.spot };
}

/// The PIP `g` as it was at the press, dragged by `d` px: free (no spot), kept inside the visible picture, so
/// dragging past an edge stops at the edge, in Crop too.
pub fn move_pip(g: &PipGeo, d: egui::Vec2, p: &mut PipPos) {
    let (w, h) = (g.rect.width(), g.rect.height());
    let x = (g.rect.min.x + d.x).min(g.vis.max.x - w).max(g.vis.min.x);
    let y = (g.rect.min.y + d.y).min(g.vis.max.y - h).max(g.vis.min.y);
    p.spot = None;
    store(g, Rect::from_min_size(pos2(x, y), vec2(w, h)), p);
}

/// The PIP `g` as it was at the press with its handle on `c` dragged by `d` px: the opposite corner stays, the
/// aspect ratio holds, the handle goes to the point of the diagonal nearest the pointer (so width and height both
/// count), and it stays inside the visible picture and above [`PIP_MIN`]. The spot is untouched.
pub fn resize_pip(g: &PipGeo, c: Corner, d: egui::Vec2, p: &mut PipPos) {
    let a = g.ar;
    let (sx, sy) = (if c.right { 1.0 } else { -1.0 }, if c.bottom { 1.0 } else { -1.0 });
    let (w, h) = (g.rect.width(), g.rect.height());
    let (fx, fy) = (if c.right { g.rect.min.x } else { g.rect.max.x }, if c.bottom { g.rect.min.y } else { g.rect.max.y });
    let want = (w + sx * d.x + (h + sy * d.y) / a) / (1.0 + 1.0 / (a * a));
    let cap_x = if c.right { g.vis.max.x - fx } else { fx - g.vis.min.x };
    let cap_y = if c.bottom { g.vis.max.y - fy } else { fy - g.vis.min.y };
    let nw = want.min(cap_x).min(cap_y * a).max(PIP_MIN.min(g.vis.width()).min(g.vis.height() * a));
    let nx = if c.right { fx } else { fx - nw };
    let ny = if c.bottom { fy } else { fy - nw / a };
    store(g, Rect::from_min_size(pos2(nx, ny), vec2(nw, nw / a)), p);
}

// ---- Glides (the replica's `.st-tile` and `.pip.snap` transitions) -----------------------------------------------

/// How long a tile takes to glide to a new rect (`.st-tile { transition: left .2s ease, ... }`).
pub const TILE_GLIDE: f64 = 0.2;
/// How long a webcam in picture glides to its spot after a drag (`.pip.snap { transition: left .16s ease, ... }`).
pub const PIP_GLIDE: f64 = 0.16;

/// CSS `ease`, `cubic-bezier(.25, .1, .25, 1)`: progress `t` in 0..=1 of the time to progress of the way. egui's own
/// animations are linear (`animate_value_with_time`), so the replica's curve is solved here: find the bezier
/// parameter whose x is `t` (Newton, with bisection as the fallback), return its y.
pub fn ease(t: f32) -> f32 {
    const X1: f32 = 0.25;
    const Y1: f32 = 0.1;
    const X2: f32 = 0.25;
    const Y2: f32 = 1.0;
    let t = t.clamp(0.0, 1.0);
    let bez = |a: f32, b: f32, s: f32| 3.0 * a * (1.0 - s) * (1.0 - s) * s + 3.0 * b * (1.0 - s) * s * s + s * s * s;
    let dx = |s: f32| 3.0 * X1 * (1.0 - s) * (1.0 - s) + 6.0 * (X2 - X1) * (1.0 - s) * s + 3.0 * (1.0 - X2) * s * s;
    let mut s = t;
    for _ in 0..8 {
        let err = bez(X1, X2, s) - t;
        if err.abs() < 1e-6 {
            return bez(Y1, Y2, s);
        }
        let d = dx(s);
        if d.abs() < 1e-6 {
            break;
        }
        s -= err / d;
    }
    let (mut lo, mut hi) = (0.0_f32, 1.0_f32);
    s = t;
    for _ in 0..24 {
        if bez(X1, X2, s) < t {
            lo = s;
        } else {
            hi = s;
        }
        s = (lo + hi) / 2.0;
    }
    bez(Y1, Y2, s)
}

/// `a` to `b`, `k` of the way (componentwise: position and size both glide, like `left/top/width/height`).
pub fn lerp_rect(a: Rect, b: Rect, k: f32) -> Rect {
    let l = |x: f32, y: f32| x + (y - x) * k;
    Rect::from_min_max(pos2(l(a.min.x, b.min.x), l(a.min.y, b.min.y)), pos2(l(a.max.x, b.max.x), l(a.max.y, b.max.y)))
}

/// One tile's glide from where it was drawn (`from`) to its layout rect (`to`), both arena-relative so a moving
/// arena (window resize, fullscreen) carries them along. `start` is `egui` input time in seconds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Glide {
    pub from: Rect,
    pub to: Rect,
    pub start: f64,
}

impl Glide {
    /// A tile at rest at `r`.
    pub fn at_rest(r: Rect, now: f64) -> Self {
        Glide { from: r, to: r, start: now }
    }

    /// Where it is drawn at `now`, and whether it has arrived.
    pub fn at(&self, now: f64, dur: f64) -> (Rect, bool) {
        let t = ((now - self.start) / dur).clamp(0.0, 1.0) as f32;
        if t >= 1.0 { (self.to, true) } else { (lerp_rect(self.from, self.to, ease(t)), false) }
    }

    /// The glide of the next frame for a layout that now says `target`: a tile with no glide yet appears there;
    /// `snap` (a drag, a resized window) puts it there at once; a changed target starts a new glide from where the
    /// tile is drawn now (so a swap in the middle of a glide does not jump); an unchanged one carries on.
    pub fn step(prev: Option<Glide>, target: Rect, now: f64, snap: bool, dur: f64) -> Glide {
        match prev {
            Some(g) if !snap && same_rect(g.to, target) => g,
            Some(g) if !snap => Glide { from: g.at(now, dur).0, to: target, start: now },
            _ => Glide::at_rest(target, now),
        }
    }
}

/// Rects equal to within a hundredth of a point (a layout recomputed every frame must not restart a glide over float noise).
fn same_rect(a: Rect, b: Rect) -> bool {
    (a.min - b.min).abs().max_elem() < 0.01 && (a.max - b.max).abs().max_elem() < 0.01
}

#[cfg(test)]
mod tests {
    #[test]
    fn pan_follows_the_pointer_and_never_uncovers_the_cell() {
        let (tw, th, ar) = (500.0, 700.0, 16.0 / 9.0);
        let over = th * ar - tw;
        let p = pan_drag(vec2(0.0, 0.0), vec2(100.0, 50.0), tw, th, ar);
        assert_eq!(p.y, 0.0, "no overflow on y, no move");
        assert!((pan_shift(tw, th, ar, p).x - 100.0).abs() < 0.01, "1:1");
        let far = pan_drag(p, vec2(1e6, 0.0), tw, th, ar);
        assert_eq!(far.x, 1.0);
        assert!((pan_shift(tw, th, ar, far).x - over / 2.0).abs() < 0.01, "stops at the edge");
        assert_eq!(pan_shift(1000.0, 1000.0, 1.0, vec2(1.0, 1.0)), vec2(0.0, 0.0), "a fitting picture does not move");
        let a = pan_shift(400.0, 700.0, ar, vec2(0.5, 0.0)).x / ((700.0 * ar - 400.0) / 2.0);
        let b = pan_shift(600.0, 700.0, ar, vec2(0.5, 0.0)).x / ((700.0 * ar - 600.0) / 2.0);
        assert!((a - b).abs() < 1e-4, "the same fraction of its own overflow");
    }

    use super::*;

    const AR: f32 = 16.0 / 9.0;

    fn center_of(p: &Placed, bar: Bar) -> f32 {
        p.bars.iter().find(|(b, _)| *b == bar).map(|(b, r)| bar_center(*b, *r)).unwrap()
    }

    #[test]
    fn ease_is_the_css_ease_curve() {
        assert_eq!(ease(0.0), 0.0);
        assert!((ease(1.0) - 1.0).abs() < 1e-6);
        // Reference points of cubic-bezier(.25,.1,.25,1) (browsers): about .41 at 25 %, .80 at 50 %, .96 at 75 %.
        assert!((ease(0.25) - 0.4085).abs() < 0.01, "{}", ease(0.25));
        assert!((ease(0.5) - 0.8024).abs() < 0.01, "{}", ease(0.5));
        assert!((ease(0.75) - 0.9604).abs() < 0.01, "{}", ease(0.75));
        // Monotonic, never past the target.
        let mut last = 0.0;
        for i in 0..=100 {
            let e = ease(i as f32 / 100.0);
            assert!(e >= last - 1e-6 && e <= 1.0 + 1e-6);
            last = e;
        }
    }

    #[test]
    fn a_glide_runs_from_where_the_tile_is_drawn_to_the_new_rect_and_ends_exactly_on_it() {
        let a = Rect::from_min_size(pos2(0.0, 0.0), vec2(100.0, 50.0));
        let b = Rect::from_min_size(pos2(200.0, 40.0), vec2(300.0, 150.0));
        // New tile: at rest. Unchanged target: untouched. Snap: at rest.
        let g = Glide::step(None, a, 1.0, false, TILE_GLIDE);
        assert_eq!(g, Glide::at_rest(a, 1.0));
        assert_eq!(Glide::step(Some(g), a, 1.1, false, TILE_GLIDE), g);
        assert_eq!(Glide::step(Some(g), b, 1.1, true, TILE_GLIDE), Glide::at_rest(b, 1.1));
        // A new target starts a glide.
        let g = Glide::step(Some(g), b, 2.0, false, TILE_GLIDE);
        assert_eq!(g.at(2.0, TILE_GLIDE), (a, false));
        let (mid, done) = g.at(2.1, TILE_GLIDE);
        assert!(!done && mid.min.x > 100.0 && mid.min.x < 200.0 && mid.width() > 100.0 && mid.width() < 300.0);
        assert_eq!(g.at(2.2, TILE_GLIDE), (b, true));
        assert_eq!(g.at(9.0, TILE_GLIDE), (b, true));
        // Retargeting in mid glide continues from the drawn rect.
        let c = Rect::from_min_size(pos2(0.0, 300.0), vec2(100.0, 50.0));
        let g2 = Glide::step(Some(g), c, 2.1, false, TILE_GLIDE);
        assert_eq!(g2.from, mid);
        // Float noise does not restart it.
        let noisy = b.translate(vec2(0.001, 0.0));
        assert_eq!(Glide::step(Some(g), noisy, 2.1, false, TILE_GLIDE), g);
    }

    #[test]
    fn grid_shape_depends_only_on_the_count_and_the_arena_shape() {
        let (l, p) = ((1600.0, 900.0), (600.0, 1000.0));
        let c = |n, (w, h): (f32, f32)| grid_counts(n, w, h);
        assert_eq!(c(1, l), vec![1]);
        assert_eq!(c(1, p), vec![1]);
        assert_eq!(c(2, l), vec![2]);
        assert_eq!(c(2, p), vec![1, 1]);
        assert_eq!(c(3, l), vec![2, 1]);
        assert_eq!(c(3, p), vec![2, 1]);
        // 4 is a window in any shape, even in a very tall or very wide arena.
        for sz in [l, p, (400.0, 1800.0), (1800.0, 300.0)] {
            assert_eq!(c(4, sz), vec![2, 2]);
        }
        assert_eq!(c(5, l), vec![3, 2]);
        assert_eq!(c(5, p), vec![2, 2, 1]);
        assert_eq!(c(6, l), vec![3, 3]);
        assert_eq!(c(6, p), vec![2, 2, 2]);
        assert_eq!(c(9, l), vec![3, 3, 3]);
        assert_eq!(c(9, p), vec![3, 3, 3]);
        assert_eq!(c(7, l), vec![3, 3, 1]);
        assert_eq!(c(2, (500.0, 500.0)), vec![2], "square counts as landscape");
        // Past 4, a landscape arena narrower than 16:9 (half a monitor) takes the extra row when its pictures are larger.
        let half = (940.0, 900.0);
        assert_eq!(c(5, half), vec![2, 2, 1]);
        assert_eq!(c(6, half), vec![2, 2, 2]);
        assert_eq!(c(6, (1400.0, 900.0)), vec![2, 2, 2]);
        assert_eq!(c(6, (1700.0, 900.0)), vec![3, 3], "wider than 16:9 keeps two rows");
        assert_eq!(c(6, (1600.0, 900.0)), vec![3, 3], "exactly 16:9 is a tie: fewer rows");
        assert_eq!(c(10, (1200.0, 900.0)), vec![3, 3, 3, 1]);
        assert_eq!(c(9, half), vec![3, 3, 3]);
        for sz in [half, (1000.0, 300.0)] {
            assert_eq!(c(4, sz), vec![2, 2], "four stays a window");
            assert_eq!(c(2, sz), vec![2], "two is unchanged");
            assert_eq!(c(3, sz), vec![2, 1], "three is unchanged");
        }
        assert!(c(0, l).is_empty());
        for n in 1..40 {
            assert_eq!(c(n, l).iter().sum::<usize>(), n);
            assert_eq!(c(n, p).iter().sum::<usize>(), n);
        }
    }

    #[test]
    fn direction_makes_one_row_or_one_column_and_auto_is_unchanged() {
        let sizes = [(1600.0, 900.0), (600.0, 1000.0), (940.0, 900.0)];
        for n in 0..12 {
            for (w, h) in sizes {
                assert_eq!(grid_counts_for(n, w, h, GridDirection::Auto), grid_counts(n, w, h));
                let row = grid_counts_for(n, w, h, GridDirection::Horizontal);
                assert_eq!(row, if n == 0 { vec![] } else { vec![n] }, "n={n}: one row");
                assert_eq!(grid_counts_for(n, w, h, GridDirection::Vertical), vec![1; n], "n={n}: one column");
            }
        }
        // Three streams: the shape Auto cannot give (it is 2+1 in either orientation).
        assert_eq!(grid_counts_for(3, 1600.0, 900.0, GridDirection::Horizontal), vec![3]);
        assert_eq!(grid_counts_for(3, 600.0, 1000.0, GridDirection::Vertical), vec![1, 1, 1]);
    }

    /// The single row / column keeps the bars working: only vertical bars in a row, only horizontal ones in a column,
    /// and dragging one moves the pair's split.
    #[test]
    fn a_single_row_or_column_has_bars_that_drag() {
        let ars = [AR; 3];
        let row = Grid::even(grid_counts_for(3, 1200.0, 600.0, GridDirection::Horizontal));
        let placed = place(&row, &ars, 1200.0, 600.0, false);
        assert_eq!(placed.bars.len(), 2);
        assert!(placed.bars.iter().all(|(b, _)| matches!(b, Bar::V { row: 0, .. })));
        let col = Grid::even(grid_counts_for(3, 600.0, 1200.0, GridDirection::Vertical));
        let placed = place(&col, &ars, 600.0, 1200.0, false);
        assert_eq!(placed.bars.len(), 2);
        assert!(placed.bars.iter().all(|(b, _)| matches!(b, Bar::H { .. })));
        let bar = Bar::H { row: 0 };
        let start_center = center_of(&placed, bar);
        let dragged = drag_bar(&col, bar, start_center + 60.0, &ars, 600.0, 1200.0, false);
        assert!(dragged.row_fr[0] > col.row_fr[0] && dragged.counts == col.counts);
    }

    #[test]
    fn contain_letterboxes_and_centres() {
        let r = contain(Rect::from_min_size(pos2(10.0, 20.0), vec2(400.0, 400.0)), AR);
        assert!((r.width() - 400.0).abs() < 1e-3 && (r.height() - 225.0).abs() < 1e-3);
        assert!((r.center().x - 210.0).abs() < 1e-3 && (r.center().y - 220.0).abs() < 1e-3);
        let r = contain(Rect::from_min_size(pos2(0.0, 0.0), vec2(1000.0, 200.0)), AR);
        assert!((r.height() - 200.0).abs() < 1e-3 && (r.width() - 200.0 * AR).abs() < 1e-3);
    }

    #[test]
    fn cells_tile_the_arena_with_gaps() {
        let g = Grid::even(vec![2, 1]);
        let c = g.cells(1000.0, 500.0);
        assert_eq!(c.len(), 3);
        assert!((c[0].width() - 496.0).abs() < 1e-3 && (c[1].left() - 504.0).abs() < 1e-3);
        assert!((c[0].height() - 246.0).abs() < 1e-3 && (c[2].top() - 254.0).abs() < 1e-3 && (c[2].width() - 1000.0).abs() < 1e-3);
    }

    #[test]
    fn bars_sit_midway_between_the_visible_pictures_not_on_the_cell_edge() {
        // Two 16:9 in a 1800x400 arena: height-limited pictures (711 wide) in 896 wide cells, so a cell
        // edge is not where the bar belongs.
        let ars = [AR, AR];
        let g = Grid::even(vec![2]);
        let p = place(&g, &ars, 1800.0, 400.0, false);
        let (a, b) = (p.pics[0], p.pics[1]);
        assert!(a.width() < g.cells(1800.0, 400.0)[0].width() - 1.0, "letterboxed");
        let c = center_of(&p, Bar::V { row: 0, col: 0 });
        assert!((c - (a.right() + b.left()) / 2.0).abs() < 1e-3);
        // Crop: the pictures are the cells, the bar is the middle of the gap.
        let p = place(&g, &ars, 1800.0, 400.0, true);
        assert!((center_of(&p, Bar::V { row: 0, col: 0 }) - 900.0).abs() < 1e-3);
        // A horizontal bar between rows of differing picture height uses the pictures too.
        let g = Grid::even(vec![1, 1]);
        let p = place(&g, &ars, 400.0, 1000.0, false);
        let mid = (p.pics[0].bottom() + p.pics[1].top()) / 2.0;
        assert!((center_of(&p, Bar::H { row: 0 }) - mid).abs() < 1e-3);
    }

    #[test]
    fn a_dragged_bar_follows_the_pointer_one_to_one_until_the_limit() {
        let ars = [AR, AR];
        for (w, h, crop) in [(1800.0, 400.0, false), (1000.0, 500.0, false), (1800.0, 400.0, true), (1000.0, 500.0, true)] {
            let g = Grid::even(vec![2]);
            let bar = Bar::V { row: 0, col: 0 };
            let c0 = center_of(&place(&g, &ars, w, h, crop), bar);
            for d in [60.0, -60.0, 25.0] {
                let g2 = drag_bar(&g, bar, c0 + d, &ars, w, h, crop);
                let c = center_of(&place(&g2, &ars, w, h, crop), bar);
                assert!((c - (c0 + d)).abs() < 0.5, "{w}x{h} crop={crop} d={d}: bar at {c}, wanted {}", c0 + d);
            }
            // Far past the limit it stops at the limit, never crossing it.
            let g2 = drag_bar(&g, bar, w * 3.0, &ars, w, h, crop);
            assert!(g2.col_fr[0][0] <= 1.0 - MIN_FR + 1e-4 && g2.col_fr[0][1] >= MIN_FR - 1e-4);
            let g3 = drag_bar(&g, bar, -w, &ars, w, h, crop);
            assert!(g3.col_fr[0][0] >= MIN_FR - 1e-4);
        }
        // A row bar too.
        let g = Grid::even(vec![1, 1]);
        let bar = Bar::H { row: 0 };
        let c0 = center_of(&place(&g, &ars, 600.0, 900.0, true), bar);
        let g2 = drag_bar(&g, bar, c0 + 60.0, &ars, 600.0, 900.0, true);
        assert!((center_of(&place(&g2, &ars, 600.0, 900.0, true), bar) - c0 - 60.0).abs() < 0.5);
    }

    #[test]
    fn dragging_a_bar_keeps_the_other_columns() {
        let g = Grid::even(vec![3]);
        let g2 = drag_bar(&g, Bar::V { row: 0, col: 0 }, 200.0, &[AR; 3], 1500.0, 500.0, true);
        assert!((g2.col_fr[0][2] - g.col_fr[0][2]).abs() < 1e-6);
        assert!((g2.col_fr[0].iter().sum::<f32>() - 1.0).abs() < 1e-5);
    }

    #[test]
    fn a_floating_window_always_has_its_streams_aspect() {
        let (w, h) = (1200.0, 600.0);
        // A Crop cell (wider than the picture) turned into a window: ratio restored, no black bars.
        let f = fit_float(FRect::from_rect(Rect::from_min_size(pos2(0.0, 0.0), vec2(600.0, 600.0)), w, h), AR, w, h);
        let r = f.to_rect(w, h);
        assert!((r.width() / r.height() - AR).abs() < 1e-3, "{r:?}");
        // The stream's ratio changes (a frame size change): the width stays, the height follows.
        let f2 = fit_float(f, 4.0 / 3.0, w, h);
        let r2 = f2.to_rect(w, h);
        assert!((r2.width() / r2.height() - 4.0 / 3.0).abs() < 1e-3);
        // Never bigger than the arena, never outside it.
        let big = fit_float(FRect { x: 0.9, y: 0.9, w: 3.0, h: 3.0 }, AR, w, h);
        let r = big.to_rect(w, h);
        assert!(r.right() <= w + 1e-2 && r.bottom() <= h + 1e-2 && r.left() >= -1e-3 && r.top() >= -1e-3);
        assert!((r.width() / r.height() - AR).abs() < 1e-3);
    }

    #[test]
    fn corner_resize_uses_width_and_height_together() {
        let (w, h) = (1600.0, 900.0);
        let o = fit_float(FRect { x: 0.1, y: 0.1, w: 0.4, h: 0.0 }, AR, w, h);
        let ow = o.w * w;
        // Pulling the corner right-and-down grows, left-and-up shrinks.
        assert!(resize_float(o, 100.0, 56.25, AR, w, h).w * w > ow + 90.0);
        assert!(resize_float(o, -100.0, -56.25, AR, w, h).w * w < ow - 90.0);
        // Moving only left, or only up, also shrinks it (the old width-only/height-only rules did not both).
        assert!(resize_float(o, -80.0, 0.0, AR, w, h).w * w < ow - 10.0);
        assert!(resize_float(o, 0.0, -80.0, AR, w, h).w * w < ow - 10.0);
        // Only down or only right grows it.
        assert!(resize_float(o, 0.0, 80.0, AR, w, h).w * w > ow + 10.0);
        // The ratio holds, the top-left stays, the window stays inside the arena and above the minimum.
        let r = resize_float(o, 5000.0, 5000.0, AR, w, h);
        assert!((r.x - o.x).abs() < 1e-6 && (r.y - o.y).abs() < 1e-6);
        let rr = r.to_rect(w, h);
        assert!(rr.right() <= w + 1e-2 && rr.bottom() <= h + 1e-2);
        assert!((rr.width() / rr.height() - AR).abs() < 1e-3);
        let tiny = resize_float(o, -5000.0, -5000.0, AR, w, h);
        assert!((tiny.w * w - FLOAT_MIN_W).abs() < 1e-2);
    }

    #[test]
    fn a_dragged_window_stops_at_the_arena_edge() {
        let (w, h) = (1000.0, 500.0);
        let o = FRect { x: 0.2, y: 0.2, w: 0.3, h: 0.3 };
        let m = move_float(o, 60.0, -30.0, w, h);
        assert!((m.x * w - (0.2 * w + 60.0)).abs() < 1e-3 && (m.y * h - (0.2 * h - 30.0)).abs() < 1e-3);
        let far = move_float(o, 9999.0, -9999.0, w, h);
        assert!((far.x + far.w - 1.0).abs() < 1e-6 && far.y.abs() < 1e-6);
    }

    // --- webcam in picture (task I8) ---

    const CAM: f32 = 16.0 / 9.0;

    fn inside(r: Rect, outer: Rect) -> bool {
        r.min.x >= outer.min.x - 1e-3 && r.min.y >= outer.min.y - 1e-3 && r.max.x <= outer.max.x + 1e-3 && r.max.y <= outer.max.y + 1e-3
    }

    #[test]
    fn spots_sit_in_the_corners_and_the_middles_with_an_inset_that_shrinks_in_small_pictures() {
        // 1000 wide picture, 200 wide PIP: start, centre, end.
        assert_eq!(pip_at(0.0, 1000.0, 200.0, 0), PIP_INSET);
        assert_eq!(pip_at(0.0, 1000.0, 200.0, 1), 400.0);
        assert_eq!(pip_at(0.0, 1000.0, 200.0, 2), 1000.0 - 200.0 - PIP_INSET);
        // Barely bigger than the PIP: the inset is half the slack, never negative.
        assert_eq!(pip_at(0.0, 210.0, 200.0, 0), 5.0);
        assert_eq!(pip_at(0.0, 210.0, 200.0, 2), 5.0);
        assert_eq!(pip_at(50.0, 100.0, 100.0, 0), 50.0);
        assert_eq!(pip_at(50.0, 100.0, 150.0, 2), 0.0, "a PIP bigger than the picture hangs over, inset 0");
    }

    /// D1: a PIP starts bottom right, a quarter of the picture wide, 12 px from both edges.
    #[test]
    fn a_new_pip_is_bottom_right_a_quarter_wide() {
        let g = layout_pip(1000.0, 1000.0 / AR, AR, CAM, false, &PipPos::default());
        assert!((g.rect.width() - 240.0).abs() < 1e-3);
        assert!((g.rect.height() - 240.0 / CAM).abs() < 1e-3);
        assert!((g.vis.max.x - g.rect.max.x - PIP_INSET).abs() < 1e-3 && (g.vis.max.y - g.rect.max.y - PIP_INSET).abs() < 1e-3);
        assert_eq!(g.corner, Corner { right: false, bottom: false }, "bottom right: the handle faces the middle, top left");
    }

    /// D1: "stays on its spot across layouts, tile resizes and fullscreen": the same stored position puts the PIP
    /// on the same spot (the same inset from the same edges) in every tile size, in Crop as in Split.
    #[test]
    fn a_spot_survives_tile_resizes_and_layouts() {
        for spot in [(0u8, 0u8), (1, 0), (2, 0), (0, 1), (2, 1), (0, 2), (1, 2), (2, 2)] {
            let p = PipPos { spot: Some(spot), ..PipPos::default() };
            for (tw, th, crop) in [(1000.0, 1000.0 / AR, false), (400.0, 400.0 / AR, false), (500.0, 700.0, true), (1900.0, 1000.0, true), (1920.0, 1080.0, false)] {
                let g = layout_pip(tw, th, AR, CAM, crop, &p);
                let (cx, cy) = (g.rect.center().x, g.rect.center().y);
                let (vcx, vcy) = (g.vis.center().x, g.vis.center().y);
                match spot.0 {
                    0 => assert!((g.rect.min.x - g.vis.min.x - PIP_INSET).abs() < 1e-3, "{spot:?} {tw}x{th}"),
                    1 => assert!((cx - vcx).abs() < 1e-3),
                    _ => assert!((g.vis.max.x - g.rect.max.x - PIP_INSET).abs() < 1e-3),
                }
                match spot.1 {
                    0 => assert!((g.rect.min.y - g.vis.min.y - PIP_INSET).abs() < 1e-3, "{spot:?} {tw}x{th}"),
                    1 => assert!((cy - vcy).abs() < 1e-3),
                    _ => assert!((g.vis.max.y - g.rect.max.y - PIP_INSET).abs() < 1e-3),
                }
                assert!(inside(g.rect, g.vis), "{spot:?} {tw}x{th} crop={crop}: {:?} not in {:?}", g.rect, g.vis);
            }
        }
    }

    /// D1: "stays inside the visible picture, in Crop too". A 16:9 stream in a tall Crop cell is cropped to its
    /// centre: the picture is wider than the tile, the PIP stays in the part you see, and the stored spot is the
    /// same one Split would use.
    #[test]
    fn in_crop_the_pip_stays_in_the_visible_centre_and_the_stored_value_is_kept() {
        let p = PipPos::default();
        let g = layout_pip(400.0, 700.0, AR, CAM, true, &p);
        assert!(g.pic.width() > 400.0 + 1.0, "the picture is cropped at the sides: {:?}", g.pic);
        assert_eq!(g.vis, Rect::from_min_size(pos2(0.0, 0.0), vec2(400.0, 700.0)));
        assert!(inside(g.rect, g.vis));
        // Width is a fraction of the *picture*, capped by what shows.
        assert!(g.rect.width() <= 400.0 + 1e-3);
        // Back in Split the same stored position gives the unscaled corner again.
        let split = layout_pip(1000.0, 1000.0 / AR, AR, CAM, false, &p);
        assert!((split.vis.max.x - split.rect.max.x - PIP_INSET).abs() < 1e-3);
    }

    #[test]
    fn a_pip_is_never_smaller_than_the_minimum_nor_bigger_than_what_shows() {
        let tiny = layout_pip(200.0, 200.0 / AR, AR, CAM, false, &PipPos { w: 0.01, ..PipPos::default() });
        assert!((tiny.rect.width() - PIP_MIN).abs() < 1e-3);
        let huge = layout_pip(200.0, 200.0 / AR, AR, CAM, false, &PipPos { w: 5.0, ..PipPos::default() });
        assert!((huge.rect.width() - 200.0).abs() < 1e-3, "no bigger than the visible width");
        // A tile smaller than the minimum: the PIP fills what shows, still inside it.
        let small = layout_pip(60.0, 60.0 / AR, AR, CAM, false, &PipPos::default());
        assert!(inside(small.rect, small.vis));
    }

    /// D1: "snaps on release to the nearest of 8 spots".
    #[test]
    fn a_released_pip_goes_to_the_nearest_of_the_eight_spots() {
        let (tw, th) = (1000.0, 1000.0 / AR);
        let base = layout_pip(tw, th, AR, CAM, false, &PipPos::default());
        // Drag from the default bottom-right to several places and release.
        let cases = [
            (vec2(-2000.0, -2000.0), (0, 0)),
            (vec2(-300.0, -2000.0), (1, 0)),
            (vec2(2000.0, -2000.0), (2, 0)),
            (vec2(-2000.0, -200.0), (0, 1)),
            (vec2(0.0, -200.0), (2, 1)),
            (vec2(-2000.0, 2000.0), (0, 2)),
            (vec2(-380.0, 2000.0), (1, 2)),
            (vec2(5.0, 5.0), (2, 2)),
        ];
        for (d, want) in cases {
            let mut p = PipPos::default();
            move_pip(&base, d, &mut p);
            assert_eq!(p.spot, None, "free during the drag");
            let g = layout_pip(tw, th, AR, CAM, false, &p);
            snap_pip(&g, &mut p);
            assert_eq!(p.spot, Some(want), "dragged by {d:?}");
            assert!(inside(layout_pip(tw, th, AR, CAM, false, &p).rect, g.vis));
        }
        // A click (no drag) leaves the spot alone.
        let mut p = PipPos { spot: Some((0, 1)), ..PipPos::default() };
        snap_pip(&layout_pip(tw, th, AR, CAM, false, &p), &mut p);
        assert_eq!(p.spot, Some((0, 1)));
        // The middle of the picture is no spot: a PIP dropped there goes to a side or corner.
        let mut p = PipPos::default();
        let centre = (base.vis.center() - base.rect.center()) + vec2(0.0, 0.0);
        move_pip(&base, centre, &mut p);
        snap_pip(&layout_pip(tw, th, AR, CAM, false, &p), &mut p);
        assert_ne!(p.spot, Some((1, 1)));
    }

    /// D1: "a drag past an edge stays inside the visible picture, in Crop too".
    #[test]
    fn a_drag_stops_at_the_edge_of_the_visible_picture() {
        for (tw, th, crop) in [(1000.0, 1000.0 / AR, false), (400.0, 700.0, true), (1900.0, 600.0, true)] {
            let base = layout_pip(tw, th, AR, CAM, crop, &PipPos::default());
            for d in [vec2(-9999.0, -9999.0), vec2(9999.0, 9999.0), vec2(-9999.0, 9999.0), vec2(37.0, -11.0)] {
                let mut p = PipPos::default();
                move_pip(&base, d, &mut p);
                let g = layout_pip(tw, th, AR, CAM, crop, &p);
                assert!(inside(g.rect, g.vis), "{tw}x{th} crop={crop} d={d:?}: {:?} outside {:?}", g.rect, g.vis);
                assert!((g.rect.size() - base.rect.size()).length() < 1e-2, "a move never resizes");
            }
        }
        // A small move is followed one to one.
        let base = layout_pip(1000.0, 1000.0 / AR, AR, CAM, false, &PipPos::default());
        let mut p = PipPos::default();
        move_pip(&base, vec2(-40.0, -25.0), &mut p);
        let g = layout_pip(1000.0, 1000.0 / AR, AR, CAM, false, &p);
        assert!((g.rect.min - base.rect.min - vec2(-40.0, -25.0)).length() < 1e-2);
    }

    /// D1: "a resize keeps the aspect"; the corner opposite the handle stays; it stays inside; the minimum holds.
    #[test]
    fn a_resize_keeps_the_aspect_and_the_opposite_corner() {
        for (tw, th, crop) in [(1000.0, 1000.0 / AR, false), (500.0, 700.0, true)] {
            let base = layout_pip(tw, th, AR, CAM, crop, &PipPos::default());
            let c = base.corner;
            assert_eq!(c, Corner { right: false, bottom: false });
            let fixed = base.rect.max;
            // Pulling the handle up and left grows the PIP, down and right shrinks it.
            let mut grown = PipPos::default();
            resize_pip(&base, c, vec2(-80.0, -45.0), &mut grown);
            let g = layout_pip(tw, th, AR, CAM, crop, &grown);
            assert!(g.rect.width() > base.rect.width() + 20.0, "{crop}: grows");
            assert!((g.rect.width() / g.rect.height() - CAM).abs() < 1e-3, "aspect holds");
            assert!(inside(g.rect, g.vis));
            assert!((g.rect.max - fixed).length() < 1.0, "the corner opposite the handle stays: {:?} vs {fixed:?}", g.rect.max);
            let mut shrunk = PipPos::default();
            resize_pip(&base, c, vec2(500.0, 500.0), &mut shrunk);
            let g = layout_pip(tw, th, AR, CAM, crop, &shrunk);
            assert!((g.rect.width() - PIP_MIN.min(g.vis.width())).abs() < 1e-2, "down to the minimum, not below");
            // Far past the picture: capped by what shows.
            let mut huge = PipPos::default();
            resize_pip(&base, c, vec2(-9999.0, -9999.0), &mut huge);
            let g = layout_pip(tw, th, AR, CAM, crop, &huge);
            assert!(inside(g.rect, g.vis) && g.rect.width() <= g.vis.width() + 1e-3);
            assert_eq!(huge.spot, Some((2, 2)), "a resize leaves the spot");
        }
    }

    /// The handle is on the corner facing the middle, whichever spot the PIP is on.
    #[test]
    fn the_handle_faces_the_middle_of_the_picture() {
        let at = |s: (u8, u8)| layout_pip(1000.0, 1000.0 / AR, AR, CAM, false, &PipPos { spot: Some(s), ..PipPos::default() }).corner;
        assert_eq!(at((0, 0)), Corner { right: true, bottom: true });
        assert_eq!(at((2, 0)), Corner { right: false, bottom: true });
        assert_eq!(at((0, 2)), Corner { right: true, bottom: false });
        assert_eq!(at((2, 2)), Corner { right: false, bottom: false });
    }
}
