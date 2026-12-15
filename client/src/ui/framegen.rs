//! Frame generation in the UI (row 242): the streamer's "Offer motion data" card in the stream-settings modal, the viewer's
//! "Frame generation" item in a watched stream's `⋯` menu, and the numbers line in the stream's stats tooltip.
//!
//! Linux only, both ends (frame generation exists on Linux only): [`SUPPORTED`] is false elsewhere and none of it is drawn.
//! The rules (what blocks, what is on) live in `session::frame_generation`; this file only words them. Every text is plain
//! language (no "motion field", "DMA-BUF", "Vulkan" in front of the user) and comes from the locales.
//!
//! *Why the streamer's switch can be flipped while something blocks it:* the blocker may go away by itself (the relay answers
//! a moment after the share starts, the FPS is lowered) and the offer then starts without a second click; the reason is shown
//! under the switch. *Why the viewer's reasons are one short line:* the stream menu is 280 px wide; the full sentence (where
//! to change it, that a restart is needed) is the item's tooltip.

use egui::Ui;
use simple_screensharing_client::decode::{FgReason, FgStats, FgStatus};
use simple_screensharing_client::motion::{Blocker, OfferState};
use simple_screensharing_client::session::{CaptureSourceId, FgBlock, FgView};

use super::stream_settings::Target;
use super::{Cx, StreamKey, UiAction, drive_dump, tr, tr_with};
use crate::widgets::{self, BannerKind, PopItem};

/// Frame generation exists on Linux only.
pub const SUPPORTED: bool = cfg!(target_os = "linux");

// ---------------------------------------------------------------------------------------------------------------- streamer

/// The streamer's tip (`ui.framegen.offer_tip`): what it does, the limits, the upload, and what the viewer's display needs.
const OFFER_TIP: &str = "Lets viewers on Linux turn on frame generation: their app makes the picture smoother.\nWorks up to %{max} fps and needs your graphics card to encode the video. Higher fps needs more of your graphics card; if it cannot keep up, some generated pictures are left out, the video itself is not slowed down.\nWhile at least one viewer uses it, you upload extra, once however many viewers use it, on top of your bitrate limit: about 2 Mbit/s at 60 fps, about 4 Mbit/s at 120 fps.\nThe viewer's display must run at least 10 % faster than your stream (a 120 fps stream needs about 132 Hz or more), otherwise they see the normal stream.";

/// A banner line under the switch: (is it a warning, text).
pub(super) type Line = (bool, String);

/// The plain-language reason a share cannot offer motion data right now.
pub(super) fn blocker_text(b: &Blocker) -> String {
    match b {
        Blocker::NotLinux => tr("ui.framegen.blk_not_linux", "Only available on Linux."),
        Blocker::FpsTooHigh { fps } => tr_with(
            "ui.framegen.blk_fps",
            "Not possible at %{fps} fps. Choose %{max} fps or less.",
            &[("fps", &fps.to_string()), ("max", &simple_screensharing_client::motion::MAX_FPS.to_string())],
        ),
        Blocker::NoDmabufPath(_) => tr(
            "ui.framegen.blk_encoder",
            "Not possible with the current video setup: it needs your graphics card to encode the video.",
        ),
        Blocker::RelayUnknown => tr("ui.framegen.blk_relay_unknown", "Checking whether this room's server supports it…"),
        Blocker::RelayUnsupported => tr("ui.framegen.blk_relay_old", "This room's server is too old for it."),
        Blocker::EstimatorFailed(_) => tr("ui.framegen.blk_failed", "It stopped working on this share. Switch it off and on to try again."),
    }
}

/// The line under the switch for the share's state. `None` = nothing to say.
pub(super) fn offer_line(on: bool, live: bool, state: Option<&OfferState>, blocker: Option<&Blocker>) -> Option<Line> {
    if !live {
        return Some((
            false,
            if on {
                tr("ui.framegen.staged_on", "On. It starts when you go live.")
            } else {
                tr("ui.framegen.off", "Off. Viewers cannot use frame generation on this share.")
            },
        ));
    }
    match (state, blocker) {
        (Some(OfferState::NotPossible(b)), _) => Some((true, blocker_text(b))),
        (Some(OfferState::Starting), _) => Some((false, tr("ui.framegen.starting", "Starting…"))),
        (Some(OfferState::Offered), _) => Some((false, tr("ui.framegen.offered", "On. Nobody uses it right now, so nothing extra is sent."))),
        (Some(OfferState::Active { viewers }), _) => Some((
            false,
            if *viewers == 1 {
                tr("ui.framegen.active_one", "1 viewer uses it. About 2 Mbit/s of extra upload at 60 fps, up to about double at 120.")
            } else {
                tr_with("ui.framegen.active_many", "%{n} viewers use it. About 2 Mbit/s of extra upload at 60 fps, up to about double at 120.", &[("n", &viewers.to_string())])
            },
        )),
        // Off: say it, and what would stop it, so the reason is known before the switch is flipped.
        (_, Some(b)) if !matches!(b, Blocker::NotLinux) => Some((false, format!("{} {}", tr("ui.framegen.off_short", "Off."), blocker_text(b)))),
        _ => Some((false, tr("ui.framegen.off", "Off. Viewers cannot use frame generation on this share."))),
    }
}

/// The stream-settings modal's "Frame generation" card (Linux): the "Offer motion data" switch of this share and its state.
pub(super) fn offer_card(ui: &mut Ui, cx: &Cx, capture: CaptureSourceId, target: Target, out: &mut Vec<UiAction>) {
    if !SUPPORTED {
        return;
    }
    let on = cx.state.offer_motion_of(capture);
    let (state, blocker, live) = match target {
        Target::Live(d, _) => (cx.state.motion_offer_state(d), cx.state.motion_offer_blocker(d), true),
        Target::Staged => (None, None, false),
    };
    widgets::card(ui, &tr("ui.framegen.card", "Frame generation"), None, |ui| {
        let mut v = on;
        let tip = tr_with("ui.framegen.offer_tip", OFFER_TIP, &[("max", &simple_screensharing_client::motion::MAX_FPS.to_string())]);
        let label = tr("ui.framegen.offer_check", "Offer motion data");
        let r = widgets::ctrl_row(ui, &tr("ui.framegen.offer_label", "Motion data"), Some(&tip), |ui| widgets::checkbox(ui, &mut v, &label));
        drive_dump::rect(|| "motion.offer".into(), r.rect);
        if r.changed() {
            out.push(UiAction::SetOfferMotion { capture, on: v });
        }
        let line = offer_line(on, live, state.as_ref(), blocker.as_ref());
        drive_dump::line(|| {
            format!(
                "motion_offer {}\nmotion_state {}\nmotion_line {}",
                if on { "on" } else { "off" },
                state.as_ref().map_or("-".into(), OfferState::describe),
                line.as_ref().map_or("-", |l| l.1.as_str())
            )
        });
        if let Some((warn, text)) = line {
            widgets::banner(ui, if warn { BannerKind::Warn } else { BannerKind::Info }, if warn { "warning" } else { "info" }, &text, None);
        }
    });
}

// ---------------------------------------------------------------------------------------------------------------- viewer

/// `(short line, full sentence)` for why a stream's switch cannot be turned on.
pub(super) fn block_texts(b: FgBlock) -> (String, String) {
    match b {
        FgBlock::NoMotionData => (
            tr("ui.framegen.v_no_motion", "The sharer does not offer it"),
            tr("ui.framegen.v_no_motion_tip", "Frame generation needs motion data from the person sharing. They can turn it on in their stream settings."),
        ),
        FgBlock::NeedsVsync => (
            tr("ui.framegen.v_vsync", "Needs Vsync (Settings), then restart"),
            tr(
                "ui.framegen.v_vsync_tip",
                "Frame generation needs the Vsync presentation mode. Choose it in Settings > Interface > Display, then restart the app.",
            ),
        ),
        FgBlock::InUse => (
            tr("ui.framegen.v_in_use", "Already on for another stream"),
            tr("ui.framegen.v_in_use_tip", "Frame generation works for one stream at a time. Turn it off on the other stream first."),
        ),
        FgBlock::Failed(r) => failure_texts(r),
    }
}

fn failure_texts(r: FgReason) -> (String, String) {
    match r {
        FgReason::NotVulkan | FgReason::CreateFailed | FgReason::Unsupported => (
            tr("ui.framegen.v_driver", "Your graphics driver is not supported"),
            tr("ui.framegen.v_driver_tip", "Frame generation could not start with your graphics driver or card."),
        ),
        FgReason::TooSmall => (
            tr("ui.framegen.v_small", "The picture is too small"),
            tr("ui.framegen.v_small_tip", "The picture of this stream is too small for frame generation."),
        ),
        FgReason::GpuError => (
            tr("ui.framegen.v_gpu", "Stopped after graphics errors"),
            tr("ui.framegen.v_gpu_tip", "Frame generation stopped because of repeated graphics errors. Turn it on again to retry."),
        ),
        // Reported before a try, never as a failure.
        FgReason::NeedsVsync => block_texts(FgBlock::NeedsVsync),
        FgReason::InUse => block_texts(FgBlock::InUse),
    }
}

/// `(short line, full sentence)` for the viewer's menu item in this state.
pub(super) fn viewer_texts(v: &FgView) -> (String, String) {
    if v.wish {
        if v.waiting_for_motion {
            return (
                tr("ui.framegen.v_waiting", "Waiting for the sharer's motion data"),
                tr("ui.framegen.v_waiting_tip", "The sharer turned motion data off. Frame generation starts again by itself when they turn it back on."),
            );
        }
        return match v.status {
            // The numbers come once per stats window (about 5 s): until the first one is in, "0 -> 0 fps +0 ms" would be a lie.
            // Running but nothing to add: the display is not 10 % faster than the stream (the pacer's `too_slow`). Said plainly
            // instead of an "On" that does nothing; derived from the numbers the UI already has (`refresh_hz`, `real_in_fps`).
            FgStatus::Running if display_too_slow(&v.stats) => (
                tr("ui.framegen.v_slow", "Your display is too slow for it"),
                tr("ui.framegen.v_slow_tip", "Your display runs less than 10 % faster than this stream, so there is nothing to add and you see the normal stream. A 120 fps stream needs a display of about 132 Hz or more."),
            ),
            FgStatus::Running if v.stats.out_fps > 0.0 => {
                let line = stats_text(v);
                (line.clone(), line)
            }
            _ => (tr("ui.framegen.starting", "Starting…"), tr("ui.framegen.v_starting_tip", "Frame generation is starting.")),
        };
    }
    match v.block {
        Some(b) => block_texts(b),
        None => (
            tr("ui.framegen.v_off", "Makes the picture smoother"),
            tr(
                "ui.framegen.v_off_tip",
                "Makes this stream look smoother by adding pictures in between. Adds a little delay.\nYour display must run at least 10 % faster than the stream (a 120 fps stream needs about 132 Hz or more), otherwise you see the normal stream.\nYour choice is remembered: streams you watch later start with it.",
            ),
        ),
    }
}

/// The measured display refresh is under 1.1 x the stream's frame rate (as the pacer decides it, `decode/fg/run.rs`), so no picture is
/// generated. Needs a first stats window (`real_in_fps`, `refresh_hz` both known).
pub(super) fn display_too_slow(s: &FgStats) -> bool {
    s.real_in_fps > 0.0 && s.refresh_hz > 0.0 && s.refresh_hz < s.real_in_fps * 1.1
}

/// "On · 60 → 120 fps · +20 ms" (the numbers of a running stream).
pub(super) fn stats_text(v: &FgView) -> String {
    tr_with(
        "ui.framegen.v_running",
        "On · %{in} → %{out} fps · +%{ms} ms",
        &[
            ("in", &format!("{:.0}", v.stats.real_in_fps)),
            ("out", &format!("{:.0}", v.stats.out_fps)),
            ("ms", &format!("{:.0}", v.stats.delay_ms)),
        ],
    )
}

/// Whether frame generation really runs with numbers in (the overlay shows them only then: before the first stats window "0 → 0 fps"
/// would be a lie). Pure, for tests.
pub(super) fn running(v: &FgView) -> bool {
    v.wish && !v.waiting_for_motion && v.status == FgStatus::Running && v.stats.out_fps > 0.0
}

/// "60 → 120 fps": the real frame rate next to the rate shown, the overlay's short form of [`stats_text`] (no delay).
pub(super) fn fps_pair(real: f64, shown: f64) -> String {
    format!("{real:.0} → {shown:.0} fps")
}

/// The overlay's fps text while frame generation runs on `key` (`real` = decoded, `shown` = presented fps, both live counters;
/// the latter counts every generated picture). `None` when it is off, starting or not supported: the overlay is then as before.
pub(super) fn overlay_fps(cx: &Cx, key: StreamKey, real: f64, shown: f64) -> Option<String> {
    if !SUPPORTED {
        return None;
    }
    let v = cx.state.frame_generation_view(key.0, key.1, key.2)?;
    running(&v).then(|| fps_pair(real, shown))
}

/// The "Frame generation" item of a watched stream's `⋯` menu (Linux). The menu stays open on a click so the state it
/// reaches (starting, running with its numbers, or the reason it went off) is seen.
pub(super) fn viewer_item(ui: &mut Ui, cx: &Cx, key: StreamKey, out: &mut Vec<UiAction>) {
    if !SUPPORTED {
        return;
    }
    let Some(view) = cx.state.frame_generation_view(key.0, key.1, key.2) else { return };
    let (sub, tip) = viewer_texts(&view);
    let label = tr("ui.framegen.v_label", "Frame generation");
    let item = PopItem::new("bolt", &label).sub(&sub).selected(view.wish).enabled(view.can_toggle());
    let r = widgets::pop_item(ui, &item);
    drive_dump::rect(|| "menu.framegen".into(), r.rect);
    drive_dump::line(|| format!("framegen {}\nframegen_text {sub}", if view.wish { "on" } else { "off" }));
    let clicked = r.clicked();
    r.on_hover_text(tip);
    if clicked {
        out.push(UiAction::SetFrameGeneration { stream: key, on: !view.wish });
    }
}

/// The line the stats tooltip adds for a stream with frame generation on (`None` when it is off or not supported).
pub(super) fn tooltip_line(cx: &Cx, key: StreamKey) -> Option<String> {
    if !SUPPORTED {
        return None;
    }
    let v = cx.state.frame_generation_view(key.0, key.1, key.2)?;
    if !v.wish || v.waiting_for_motion {
        return None;
    }
    Some(match v.status {
        FgStatus::Running if v.stats.out_fps > 0.0 => format!("{}: {}", tr("ui.framegen.v_label", "Frame generation"), stats_text(&v)),
        _ => format!("{}: {}", tr("ui.framegen.v_label", "Frame generation"), tr("ui.framegen.starting", "Starting…")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use simple_screensharing_client::decode::FgStats;

    fn view(wish: bool, block: Option<FgBlock>, status: FgStatus, waiting: bool) -> FgView {
        FgView { wish, block, status, waiting_for_motion: waiting, stats: FgStats { real_in_fps: 60.0, out_fps: 119.6, delay_ms: 19.8, ..FgStats::default() } }
    }

    #[test]
    fn every_blocker_has_a_plain_sentence_without_internals() {
        let all = [
            Blocker::NotLinux,
            Blocker::FpsTooHigh { fps: 144 },
            Blocker::NoDmabufPath("software encoder".into()),
            Blocker::RelayUnknown,
            Blocker::RelayUnsupported,
            Blocker::EstimatorFailed("vkQueueSubmit failed".into()),
        ];
        for b in all {
            let t = blocker_text(&b);
            assert!(!t.is_empty());
            for word in ["DMA", "Vulkan", "estimator", "vkQueue", "software encoder"] {
                assert!(!t.contains(word), "{t:?} shows an internal term");
            }
        }
        assert!(blocker_text(&Blocker::FpsTooHigh { fps: 144 }).contains("144"));
    }

    #[test]
    fn the_streamer_line_follows_the_state() {
        let line = |on, live, st: Option<OfferState>, b: Option<Blocker>| offer_line(on, live, st.as_ref(), b.as_ref()).unwrap();
        assert!(line(true, false, None, None).1.contains("go live"));
        assert!(line(false, false, None, None).1.starts_with("Off"));
        assert!(!line(true, true, Some(OfferState::Offered), None).0);
        assert!(line(true, true, Some(OfferState::Active { viewers: 1 }), None).1.starts_with("1 viewer uses"));
        assert!(line(true, true, Some(OfferState::Active { viewers: 3 }), None).1.starts_with("3 viewers use"));
        let (warn, t) = line(true, true, Some(OfferState::NotPossible(Blocker::RelayUnsupported)), Some(Blocker::RelayUnsupported));
        assert!(warn && t.contains("too old"));
        // Off with a blocker says why it would not work, without alarm.
        let (warn, t) = line(false, true, Some(OfferState::Off), Some(Blocker::FpsTooHigh { fps: 120 }));
        assert!(!warn && t.starts_with("Off.") && t.contains("120"));
    }

    #[test]
    fn a_display_that_is_too_slow_says_so_instead_of_on() {
        let mut v = view(true, None, FgStatus::Running, false);
        v.stats.refresh_hz = 60.0;
        let (s, t) = viewer_texts(&v);
        assert!(s.contains("too slow") && t.contains("132 Hz"), "{s} / {t}");
        v.stats.refresh_hz = 144.0;
        assert!(viewer_texts(&v).0.starts_with("On"));
        assert!(!display_too_slow(&FgStats::default()), "no numbers yet: not too slow");
    }

    #[test]
    fn the_overlay_pair_shows_only_while_it_runs() {
        assert_eq!(fps_pair(60.2, 119.6), "60 → 120 fps");
        assert!(running(&view(true, None, FgStatus::Running, false)));
        assert!(!running(&view(false, None, FgStatus::Running, false)), "off");
        assert!(!running(&view(true, None, FgStatus::Starting, false)), "starting");
        assert!(!running(&view(true, None, FgStatus::Running, true)), "waiting for motion data");
        let mut early = view(true, None, FgStatus::Running, false);
        early.stats = FgStats::default();
        assert!(!running(&early), "no numbers yet");
    }

    #[test]
    fn the_viewer_item_says_why_it_is_off_and_what_runs() {
        let (s, t) = viewer_texts(&view(false, Some(FgBlock::NoMotionData), FgStatus::Off, false));
        assert!(s.contains("sharer") && t.contains("stream settings"));
        let (s, t) = viewer_texts(&view(false, Some(FgBlock::NeedsVsync), FgStatus::Off, false));
        assert!(s.contains("Vsync") && s.contains("restart"), "{s}");
        assert!(t.contains("Settings") && t.contains("restart"), "where to change it and that a restart is needed: {t}");
        assert!(viewer_texts(&view(false, Some(FgBlock::InUse), FgStatus::Off, false)).0.contains("another stream"));
        assert!(viewer_texts(&view(false, Some(FgBlock::Failed(FgReason::NotVulkan)), FgStatus::Off, false)).0.contains("driver"));
        assert_eq!(viewer_texts(&view(true, None, FgStatus::Running, false)).0, "On · 60 → 120 fps · +20 ms");
        assert!(viewer_texts(&view(true, None, FgStatus::Starting, false)).0.starts_with("Starting"));
        // Running, but the first stats window (about 5 s) is not in yet: no "0 -> 0 fps" numbers.
        let mut early = view(true, None, FgStatus::Running, false);
        early.stats = FgStats::default();
        assert!(viewer_texts(&early).0.starts_with("Starting"));
        assert!(viewer_texts(&view(true, None, FgStatus::Off, true)).0.starts_with("Waiting"));
    }
}
