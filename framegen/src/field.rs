use crate::error::Error;

/// The camera model of one pair (the library's affine model G_AFF, or its first dominant motion as a constant when no affine one fits).
/// `aff = [a0, a1, a2, b0, b1, b2]`: the displacement prev -> curr in FLOW pixels (full pixels / 4) at the flow-frame position (X, Y), both in
/// [-1, 1] around the frame's centre, is `x = a0 + a1 X + a2 Y`, `y = b0 + b1 X + b2 Y`. `valid == false`: no camera (`aff` is zero).
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Camera {
    pub valid: bool,
    pub aff: [f32; 6],
}

/// One level-0 block (8 x 8 flow pixels = 32 x 32 full pixels at the fixed flow scale 4) of one direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Block {
    /// The regularised vector, in whole FULL-resolution pixels (x, y).
    pub v1: [i16; 2],
    /// The search's own vector, in whole full-resolution pixels, only where it differs from `v1` by more than 1 flow pixel (4 full pixels).
    pub v0: Option<[i16; 2]>,
    /// Evidence of a still part (HUD) in the block: the library's zero-vector evidence above its threshold.
    pub hud: bool,
}

/// The motion data of one pair of consecutive streamed frames, at the streamed resolution: what the sender's search found, what a viewer's
/// import replaces its own search by. `gw x gh` level-0 blocks (60 x 34 at 1080p), row-major; `dirs[0]` = prev -> curr, `dirs[1]` = curr -> prev,
/// each `gw * gh` blocks. Plain data: the packet codec (`protocol/src/motion.rs`) maps it one to one.
#[derive(Clone, Debug, PartialEq)]
pub struct Field {
    pub gw: u16,
    pub gh: u16,
    pub camera: Camera,
    pub dirs: [Vec<Block>; 2],
}

/// The flow scale of the fixed preset (flow pixels = full pixels / 4).
pub(crate) const FLOW_SCALE: u32 = 4;
const HEADER_WORDS: usize = 16;
/// The largest grid `from_words` accepts (a bound on allocation for untrusted input; 1024 blocks = 32768 full pixels per side).
pub const MAX_GRID: u16 = 1024;

impl Field {
    /// A field of all-zero vectors, no camera, no HUD evidence (what an import of a lost packet would be: no motion).
    pub fn zero(gw: u16, gh: u16) -> Field {
        let n = gw as usize * gh as usize;
        Field { gw, gh, camera: Camera::default(), dirs: [vec![Block::default(); n], vec![Block::default(); n]] }
    }

    /// Whether `dirs` and the grid agree (every public way to build a `Field` by hand can break this; the viewer checks it before an import).
    pub fn is_consistent(&self) -> bool {
        let n = self.gw as usize * self.gh as usize;
        self.dirs[0].len() == n && self.dirs[1].len() == n
    }

    /// Number of 32-bit words of the library's packed layout for this grid.
    pub fn word_count(gw: u16, gh: u16) -> usize {
        HEADER_WORDS + 6 * gw as usize * gh as usize
    }

    /// The library's packed layout (third_party/frame-gen-ritz/framegen.h "Motion field"). Errors if the field is not [`consistent`](Field::is_consistent).
    pub fn to_words(&self) -> Result<Vec<u32>, Error> {
        if !self.is_consistent() {
            return Err(Error::InvalidField("block count does not match the grid".into()));
        }
        let mut w = vec![0u32; Self::word_count(self.gw, self.gh)];
        w[0] = self.gw as u32;
        w[1] = self.gh as u32;
        w[2] = FLOW_SCALE;
        w[3] = self.camera.valid as u32;
        for k in 0..6 {
            w[4 + k] = if self.camera.valid { self.camera.aff[k].to_bits() } else { 0 };
        }
        let pack = |v: [i16; 2]| (v[0] as u16 as u32) | ((v[1] as u16 as u32) << 16);
        let mut i = HEADER_WORDS;
        for d in 0..2 {
            for b in &self.dirs[d] {
                w[i] = pack(b.v1);
                w[i + 1] = b.v0.map(pack).unwrap_or(0);
                w[i + 2] = b.v0.is_some() as u32 | ((b.hud as u32) << 1);
                i += 3;
            }
        }
        Ok(w)
    }

    /// Inverse of [`to_words`](Field::to_words), for untrusted input too: checks the length against the header's grid (bounded by [`MAX_GRID`])
    /// and rejects a flow scale other than 4.
    pub fn from_words(w: &[u32]) -> Result<Field, Error> {
        if w.len() < HEADER_WORDS {
            return Err(Error::InvalidField("shorter than the header".into()));
        }
        let (gw, gh) = (w[0], w[1]);
        if gw == 0 || gh == 0 || gw > MAX_GRID as u32 || gh > MAX_GRID as u32 {
            return Err(Error::InvalidField(format!("grid {gw}x{gh} out of range")));
        }
        if w[2] != FLOW_SCALE {
            return Err(Error::InvalidField(format!("flow scale {}", w[2])));
        }
        let (gw, gh) = (gw as u16, gh as u16);
        if w.len() != Self::word_count(gw, gh) {
            return Err(Error::InvalidField(format!("{} words for a {gw}x{gh} grid", w.len())));
        }
        let valid = w[3] == 1;
        let mut aff = [0f32; 6];
        if valid {
            for k in 0..6 {
                aff[k] = f32::from_bits(w[4 + k]);
            }
        }
        let n = gw as usize * gh as usize;
        let unpack = |x: u32| [(x & 0xFFFF) as u16 as i16, (x >> 16) as u16 as i16];
        let mut dirs = [Vec::with_capacity(n), Vec::with_capacity(n)];
        let mut i = HEADER_WORDS;
        for d in 0..2 {
            for _ in 0..n {
                let has0 = w[i + 2] & 1 != 0;
                dirs[d].push(Block { v1: unpack(w[i]), v0: has0.then(|| unpack(w[i + 1])), hud: w[i + 2] & 2 != 0 });
                i += 3;
            }
        }
        Ok(Field { gw, gh, camera: Camera { valid, aff }, dirs })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_round_trip() {
        let mut f = Field::zero(3, 2);
        f.camera = Camera { valid: true, aff: [1.0, -2.5, 0.25, 4.0, 0.0, -0.125] };
        f.dirs[0][1] = Block { v1: [-7, 12], v0: Some([30, -31]), hud: true };
        f.dirs[1][5] = Block { v1: [i16::MIN, i16::MAX], v0: None, hud: false };
        let w = f.to_words().unwrap();
        assert_eq!(w.len(), Field::word_count(3, 2));
        assert_eq!(Field::from_words(&w).unwrap(), f);
    }

    #[test]
    fn untrusted_words_are_checked() {
        assert!(Field::from_words(&[]).is_err());
        let mut w = Field::zero(2, 2).to_words().unwrap();
        w.pop();
        assert!(Field::from_words(&w).is_err());
        let mut w = Field::zero(2, 2).to_words().unwrap();
        w[0] = 0xFFFF_FFFF;
        assert!(Field::from_words(&w).is_err());
        let mut w = Field::zero(2, 2).to_words().unwrap();
        w[2] = 2;
        assert!(Field::from_words(&w).is_err());
    }

    #[test]
    fn inconsistent_field_is_refused() {
        let mut f = Field::zero(2, 2);
        f.dirs[0].pop();
        assert!(f.to_words().is_err());
    }
}
