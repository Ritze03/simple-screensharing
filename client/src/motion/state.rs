//! What the "offer motion data" switch of one share can say: pure rules, no GPU, no network.

use std::fmt;

/// Highest frame rate a share may offer motion data at. A pair takes 1 to 3 ms with the interface search, single ones up to about 8 while a game loads the
/// GPU, against 8.3 ms between two frames: the average fits, and `dest::frame_slots` holds what a slow pair delays. A GPU that cannot keep up skips
/// frames (two pairs are lost per frame, the viewer shows the real ones there); the video never waits.
pub const MAX_FPS: u32 = 120;

/// Whether the relay carries Motion streams (it answered our hello, spec §4.1.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum MotionSupport {
    /// Still asking (the hello goes out once a second, ten times).
    #[default]
    Unknown,
    /// The relay acked.
    Yes,
    /// Ten hellos without an answer: an older relay.
    No,
}

/// Why motion data cannot be offered right now (the switch may still be flipped: the reason is shown and the offer starts by itself when
/// it goes away, except [`Blocker::EstimatorFailed`], which lasts until the switch is turned off and on again).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Blocker {
    /// Motion data exists on Linux only.
    NotLinux,
    /// The share runs above [`MAX_FPS`].
    FpsTooHigh { fps: u32 },
    /// The encoder's frames do not reach the estimator as DMA-BUFs (software encoder, system memory, encoder inside the app).
    NoDmabufPath(String),
    /// The relay has not answered yet.
    RelayUnknown,
    /// The relay is older than motion data.
    RelayUnsupported,
    /// The estimator failed on this share (its reason); motion data is off for the rest of it.
    EstimatorFailed(String),
}

impl fmt::Display for Blocker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Blocker::NotLinux => write!(f, "motion data is only available on Linux"),
            Blocker::FpsTooHigh { fps } => write!(f, "the share runs at {fps} fps; motion data works up to {MAX_FPS} fps"),
            Blocker::NoDmabufPath(why) => write!(f, "motion data needs the hardware encoder path ({why})"),
            Blocker::RelayUnknown => write!(f, "checking whether the relay supports motion data"),
            Blocker::RelayUnsupported => write!(f, "the relay does not support motion data"),
            Blocker::EstimatorFailed(why) => write!(f, "motion data stopped: {why}"),
        }
    }
}

/// The state of one share's "offer motion data" switch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OfferState {
    /// Switch off.
    Off,
    /// Switch on, but it cannot be offered (the reason).
    NotPossible(Blocker),
    /// Switch on and possible; the Motion stream is being announced.
    Starting,
    /// Announced, nobody subscribed: nothing is estimated or sent.
    Offered,
    /// Estimating and sending for this many subscribers.
    Active { viewers: u32 },
}

impl OfferState {
    /// A short line for a tooltip or a log.
    pub fn describe(&self) -> String {
        match self {
            OfferState::Off => "off".into(),
            OfferState::NotPossible(b) => format!("not possible: {b}"),
            OfferState::Starting => "starting".into(),
            OfferState::Offered => "offered, no viewer uses it".into(),
            OfferState::Active { viewers } => format!("active for {viewers} viewer{}", if *viewers == 1 { "" } else { "s" }),
        }
    }
}

/// Everything the state is computed from.
#[derive(Clone, Debug, Default)]
pub struct Inputs {
    pub offer: bool,
    pub fps: u32,
    /// `Some(why)` while the current encode branch does not hand DMA-BUF frames to the tap.
    pub no_dmabuf: Option<String>,
    pub relay: MotionSupport,
    pub failed: Option<String>,
    pub announced: bool,
    pub subscribers: u32,
}

/// What stops this share from offering motion data, whether or not the switch is on. Order: the permanent reasons first.
pub fn blocker(i: &Inputs) -> Option<Blocker> {
    if !cfg!(target_os = "linux") {
        return Some(Blocker::NotLinux);
    }
    if let Some(why) = &i.failed {
        return Some(Blocker::EstimatorFailed(why.clone()));
    }
    if i.fps > MAX_FPS {
        return Some(Blocker::FpsTooHigh { fps: i.fps });
    }
    if let Some(why) = &i.no_dmabuf {
        return Some(Blocker::NoDmabufPath(why.clone()));
    }
    match i.relay {
        MotionSupport::Unknown => Some(Blocker::RelayUnknown),
        MotionSupport::No => Some(Blocker::RelayUnsupported),
        MotionSupport::Yes => None,
    }
}

pub fn offer_state(i: &Inputs) -> OfferState {
    if !i.offer {
        return OfferState::Off;
    }
    if let Some(b) = blocker(i) {
        return OfferState::NotPossible(b);
    }
    match (i.announced, i.subscribers) {
        (false, _) => OfferState::Starting,
        (true, 0) => OfferState::Offered,
        (true, n) => OfferState::Active { viewers: n },
    }
}

/// Whether frames should be estimated: offered, possible, announced and somebody subscribed.
pub fn wants_estimation(i: &Inputs) -> bool {
    matches!(offer_state(i), OfferState::Active { .. })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok() -> Inputs {
        Inputs { offer: true, fps: 60, relay: MotionSupport::Yes, ..Inputs::default() }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_states_follow_the_inputs() {
        let mut i = ok();
        assert_eq!(offer_state(&i), OfferState::Starting);
        i.announced = true;
        assert_eq!(offer_state(&i), OfferState::Offered);
        assert!(!wants_estimation(&i));
        i.subscribers = 2;
        assert_eq!(offer_state(&i), OfferState::Active { viewers: 2 });
        assert!(wants_estimation(&i));
        i.subscribers = 0;
        assert!(!wants_estimation(&i), "0 subscribers: nothing is estimated");
        i.offer = false;
        assert_eq!(offer_state(&i), OfferState::Off);
        assert_eq!(blocker(&i), None, "the blocker is independent of the switch");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn every_blocker_has_a_reason_and_wins_over_the_announcement() {
        let mut i = Inputs { announced: true, subscribers: 3, ..ok() };
        i.fps = 121;
        assert_eq!(offer_state(&i), OfferState::NotPossible(Blocker::FpsTooHigh { fps: 121 }));
        i.fps = 120;
        assert!(wants_estimation(&i), "120 fps is the highest allowed");
        i.no_dmabuf = Some("software encoder".into());
        assert!(matches!(offer_state(&i), OfferState::NotPossible(Blocker::NoDmabufPath(_))));
        i.no_dmabuf = None;
        i.relay = MotionSupport::No;
        assert_eq!(offer_state(&i), OfferState::NotPossible(Blocker::RelayUnsupported));
        i.relay = MotionSupport::Unknown;
        assert_eq!(offer_state(&i), OfferState::NotPossible(Blocker::RelayUnknown));
        i.relay = MotionSupport::Yes;
        i.failed = Some("device lost".into());
        assert_eq!(offer_state(&i), OfferState::NotPossible(Blocker::EstimatorFailed("device lost".into())));
        for b in [
            Blocker::FpsTooHigh { fps: 144 },
            Blocker::NoDmabufPath("x".into()),
            Blocker::RelayUnknown,
            Blocker::RelayUnsupported,
            Blocker::EstimatorFailed("y".into()),
            Blocker::NotLinux,
        ] {
            assert!(!b.to_string().is_empty());
        }
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn never_possible_off_linux() {
        assert_eq!(offer_state(&ok()), OfferState::NotPossible(Blocker::NotLinux));
    }
}
