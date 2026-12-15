//! framegen's [`Field`](simple_screensharing_framegen::Field) -> the wire's `protocol::motion::Field`.

use simple_screensharing_framegen as fg;

use crate::protocol::motion as wire;

/// The packet's field for one estimated pair; `prev_delta_us` is left 0 for the caller (it is the difference of the two WIRE PTS values).
/// `None` when the library's grid is not the grid the wire format expects for this frame size (the packet could not be decoded).
pub fn to_wire(f: &fg::Field, width: u32, height: u32) -> Option<wire::Field> {
    let (w, h) = (u16::try_from(width).ok()?, u16::try_from(height).ok()?);
    if wire::grid_for(w, h) != (f.gw, f.gh) || !f.is_consistent() {
        return None;
    }
    let clamp = |v: [i16; 2]| [v[0].clamp(-wire::MAX_VEC, wire::MAX_VEC), v[1].clamp(-wire::MAX_VEC, wire::MAX_VEC)];
    let mut v1: [Vec<[i16; 2]>; 2] = [Vec::new(), Vec::new()];
    let mut v0: [Vec<[i16; 2]>; 2] = [Vec::new(), Vec::new()];
    let mut any_v0 = false;
    for d in 0..2 {
        v1[d] = f.dirs[d].iter().map(|b| clamp(b.v1)).collect();
        // an entry equal to v1 means "no second vector here"
        v0[d] = f.dirs[d].iter().map(|b| b.v0.map(clamp).unwrap_or_else(|| clamp(b.v1))).collect();
        any_v0 |= f.dirs[d].iter().any(|b| b.v0.is_some());
    }
    if !any_v0 {
        v0 = [Vec::new(), Vec::new()];
    }
    Some(wire::Field {
        width: w,
        height: h,
        gw: f.gw,
        gh: f.gh,
        prev_delta_us: 0,
        v1,
        v0,
        // HUD evidence is not sent (the viewer assumes every block); the plane stays absent
        hud: [Vec::new(), Vec::new()],
        camera: f.camera.valid.then_some(f.camera.aff),
        // (the caller adds what changed in the interface mask, in sending order)
        ui: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_field_maps_one_to_one_and_survives_the_codec() {
        let (w, h) = (1920u32, 1080u32);
        let (gw, gh) = wire::grid_for(w as u16, h as u16);
        let mut f = fg::Field::zero(gw, gh);
        f.camera = fg::Camera { valid: true, aff: [1.0, 0.5, -0.25, 2.0, 0.0, 0.125] };
        f.dirs[0][3] = fg::Block { v1: [12, -8], v0: Some([40, 4]), hud: true };
        f.dirs[1][7] = fg::Block { v1: [i16::MAX, i16::MIN], v0: None, hud: false };
        let mut m = to_wire(&f, w, h).unwrap();
        m.prev_delta_us = 16_667;
        assert_eq!(m.v1[0][3], [12, -8]);
        assert_eq!(m.v0[0][3], [40, 4]);
        assert_eq!(m.v0[0][4], m.v1[0][4], "no second vector: equal to v1");
        assert_eq!(m.v1[1][7], [wire::MAX_VEC, -wire::MAX_VEC], "library vectors are clamped to the codec's range");
        assert!(m.hud[0].is_empty());
        let back = wire::decode(&wire::encode(&m)).unwrap();
        assert_eq!(back, m.canonical());
        assert_eq!(back.camera, Some([1.0, 0.5, -0.25, 2.0, 0.0, 0.125]));
    }

    #[test]
    fn no_second_vectors_means_no_plane_and_a_foreign_grid_is_refused() {
        let (gw, gh) = wire::grid_for(1280, 720);
        let f = fg::Field::zero(gw, gh);
        let m = to_wire(&f, 1280, 720).unwrap();
        assert!(m.v0[0].is_empty() && m.camera.is_none());
        assert!(to_wire(&f, 1920, 1080).is_none(), "the grid is not the one for this size");
        assert!(to_wire(&f, 70_000, 720).is_none());
    }
}
