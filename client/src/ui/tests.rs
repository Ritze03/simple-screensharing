//! UI tests: the session-model lookups and bandwidth wiring ported from the
//! old `ui.rs` (their logic is lib logic the UI relies on), the geometry
//! helpers, and the new shell: room list, navigation actions, panel layout.

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use super::*;

/// Points `XDG_CONFIG_HOME` at a private temp dir while held, so nothing
/// here reads or writes the developer's real `rooms.toml` / settings. Same
/// approach as the lib's `session::test_support::isolated_config_home`.
struct IsolatedHome {
    _guard: MutexGuard<'static, ()>,
    dir: PathBuf,
}

impl Drop for IsolatedHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn isolated_home() -> IsolatedHome {
    static LOCK: Mutex<()> = Mutex::new(());
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let guard = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sss-ui-test-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // SAFETY: only these tests touch the variable, serialized by `LOCK`.
    unsafe { std::env::set_var("XDG_CONFIG_HOME", &dir) };
    IsolatedHome { _guard: guard, dir }
}

/// A syntactically valid join string on TEST-NET-1 (never routes): a
/// connect to it stays pending, which is the "reconnecting" state.
fn unreachable_join_string(id: u8) -> String {
    simple_screensharing_client::net::format_join_string("192.0.2.1:4433", &[id; 16], &[0x42u8; 32])
}

// ---------------------------------------------------------------------------
// Ported from the old `ui.rs` `session_model_tests`
// ---------------------------------------------------------------------------

mod session_model {
    use indexmap::IndexMap;
    use simple_screensharing_client::capture;
    use simple_screensharing_client::protocol::{StreamId, StreamKind};
    use simple_screensharing_client::session::{
        AppState, CaptureSourceId, DEFAULT_BITRATE_KBPS, DEFAULT_FRAMERATE, DestEdit, Destination, DestinationId, LocalCapture,
        RoomHandle, ShareStatus, capture_feeding, find_destination, room_label,
    };
    use tokio::sync::oneshot;


    fn capture_with(destinations: IndexMap<DestinationId, Destination>) -> LocalCapture {
        let (_tx, rx) = oneshot::channel();
        LocalCapture {
            kind: StreamKind::Video,
            label: "test".to_string(),
            status: ShareStatus::Starting(rx),
            audio_for_capture: None,
            destinations,
        }
    }

    fn destination(room: RoomHandle, stream_id: StreamId) -> Destination {
        let params = capture::destination::VideoParams {
            width: 0,
            height: 0,
            framerate: DEFAULT_FRAMERATE,
            bitrate_kbps: DEFAULT_BITRATE_KBPS,
            backend: capture::EncoderBackend::default(),
            tune: capture::TuneMode::default(),
            quality_level: capture::QualityLevel::default(),
            gop_millis: capture::DEFAULT_GOP_MILLIS,
            codec: capture::VideoCodec::default(),
        };
        Destination {
            room,
            stream_id,
            params,
            runtime: None,
            pending: None,
            edit: DestEdit {
                resolution_height: 0,
                framerate: DEFAULT_FRAMERATE,
                bitrate_kbps: DEFAULT_BITRATE_KBPS,
                tune: capture::TuneMode::default(),
                quality_level: capture::QualityLevel::default(),
                gop_millis: capture::DEFAULT_GOP_MILLIS,
                codec: capture::VideoCodec::default(),
            },
            apply_rx: None,
        }
    }

    /// Two rooms, each fed by its own capture, both using `stream_id` 0.
    fn two_rooms_same_stream_id() -> (IndexMap<CaptureSourceId, LocalCapture>, RoomHandle, RoomHandle) {
        let (room_a, room_b) = (RoomHandle(0), RoomHandle(1));
        let mut captures = IndexMap::new();
        captures.insert(CaptureSourceId(10), capture_with(IndexMap::from([(DestinationId(100), destination(room_a, 0))])));
        captures.insert(CaptureSourceId(11), capture_with(IndexMap::from([(DestinationId(101), destination(room_b, 0))])));
        (captures, room_a, room_b)
    }

    #[test]
    fn destination_without_a_runtime_reports_starting() {
        let dest = destination(RoomHandle(0), 0);
        assert_eq!(dest.state(), capture::destination::DestinationState::Starting);
    }

    #[test]
    fn attaching_a_runtime_makes_the_destination_report_the_real_state() {
        let mut dest = destination(RoomHandle(0), 0);
        let runtime = capture::destination::DestinationRuntime::shared(std::time::Instant::now(), dest.params);
        dest.runtime = Some(runtime.clone());
        assert_eq!(dest.state(), capture::destination::DestinationState::Starting);
        runtime.lock().unwrap().note_encoded_frame(true, b"idr", std::time::Instant::now());
        assert_eq!(dest.state(), capture::destination::DestinationState::Live);
    }

    /// #95: a live destination reports the backend its branch really runs on (x264 after
    /// a per-branch VA fallback), the probed one before any branch is up.
    #[test]
    fn a_destination_reports_the_backend_its_branch_runs_on() {
        let mut dest = destination(RoomHandle(0), 0);
        assert_eq!(dest.encoder_backend(), capture::detect_encoder_backend(), "no runtime: the probe");
        let runtime = capture::destination::DestinationRuntime::shared(std::time::Instant::now(), dest.params);
        dest.runtime = Some(runtime.clone());
        assert_eq!(dest.encoder_backend(), capture::detect_encoder_backend(), "runtime without a branch: the probe");
        for backend in [capture::EncoderBackend::Software, capture::EncoderBackend::Vaapi] {
            runtime.lock().unwrap().set_actual_backend(backend);
            assert_eq!(dest.encoder_backend(), backend);
        }
    }

    #[test]
    fn capture_feeding_disambiguates_the_same_stream_id_in_two_rooms() {
        let (captures, room_a, room_b) = two_rooms_same_stream_id();
        let (a, a_dest) = capture_feeding(&captures, room_a, 0).expect("room A's stream 0 must resolve");
        let (b, b_dest) = capture_feeding(&captures, room_b, 0).expect("room B's stream 0 must resolve");
        assert!(std::ptr::eq(a, &captures[&CaptureSourceId(10)]));
        assert!(std::ptr::eq(b, &captures[&CaptureSourceId(11)]));
        assert_eq!(a_dest, DestinationId(100));
        assert_eq!(b_dest, DestinationId(101));
        assert!(capture_feeding(&captures, room_a, 1).is_none());
        assert!(capture_feeding(&captures, RoomHandle(2), 0).is_none(), "an unknown room must never match");
    }

    #[test]
    fn find_destination_resolves_a_room_back_reference_to_its_owning_capture() {
        let (captures, room_a, room_b) = two_rooms_same_stream_id();
        let (capture_id, _, dest) = find_destination(&captures, DestinationId(101)).expect("destination must resolve");
        assert_eq!(capture_id, CaptureSourceId(11));
        assert_eq!(dest.room, room_b);
        let (capture_id, _, dest) = find_destination(&captures, DestinationId(100)).expect("destination must resolve");
        assert_eq!(capture_id, CaptureSourceId(10));
        assert_eq!(dest.room, room_a);
        assert!(find_destination(&captures, DestinationId(999)).is_none());
    }

    /// A room label must never contain the join string's key or server.
    #[test]
    fn room_label_falls_back_to_an_id_prefix_and_never_leaks_the_key() {
        let room_id = "00112233445566778899aabbccddeeff";
        let key = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
        let join_string = format!("relay.example:4433|{room_id}|{key}");
        let store = simple_screensharing_client::rooms::RoomStore::default();
        let label = room_label(&store, &join_string);
        assert!(label.contains("00112233"), "expected the room-id prefix in {label:?}");
        assert!(!label.contains(key));
        assert!(!label.contains("relay.example"));
        let mut store = simple_screensharing_client::rooms::RoomStore::default();
        store.upsert("movie night".to_string(), join_string.clone());
        assert_eq!(room_label(&store, &join_string), "movie night");
    }

    #[tokio::test]
    async fn session_ids_are_monotonic_and_allocated_from_separate_spaces() {
        let _home = super::isolated_home();
        let mut state = AppState::default();
        assert_eq!(state.alloc_capture_id(), CaptureSourceId(0));
        assert_eq!(state.alloc_capture_id(), CaptureSourceId(1));
        assert_eq!(state.alloc_destination_id(), DestinationId(0));
        assert_eq!(state.alloc_capture_id(), CaptureSourceId(2));
        assert_eq!(state.alloc_destination_id(), DestinationId(1));
    }

    /// #98: the room is free the moment Stop is clicked, not when the
    /// teardown ends ("Share screen" back at once, no LIVE / "Stop sharing"
    /// left over while a hung driver teardown runs).
    #[tokio::test]
    async fn share_state_is_idle_right_after_stop_share() {
        let _home = super::isolated_home();
        let mut state = AppState::default();
        let room = RoomHandle(0);
        let capture = CaptureSourceId(7);
        let (_tx, rx) = oneshot::channel();
        let mut cap = capture_with(IndexMap::from([(DestinationId(70), destination(room, 0))]));
        cap.status = ShareStatus::Starting(rx);
        state.captures.insert(capture, cap);
        let shell = crate::ui::Shell::default();
        assert!(matches!(crate::ui::share_state(&state, &shell, room), crate::ui::ShareState::Live { .. }));

        state.stop_share(capture);

        assert!(matches!(state.captures[&capture].status, ShareStatus::Stopping(_)), "the teardown is still running");
        assert!(matches!(crate::ui::share_state(&state, &shell, room), crate::ui::ShareState::Idle));
    }
}

// ---------------------------------------------------------------------------
// Ported from the old `ui.rs` `bandwidth_wiring_tests` (unchanged logic)
// ---------------------------------------------------------------------------

mod bandwidth_wiring {
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

    use simple_screensharing_client::bandwidth::{AllocInput, DestId, DestSpec};
    use simple_screensharing_client::session::{
        ALLOC_RECOMPUTE_INTERVAL, BandwidthController, DestinationId, MAX_BITRATE_KBPS, needs_reapply,
    };

    fn spec(id: u32, width: u32, height: u32, fps: u32) -> DestSpec {
        DestSpec { id: DestId(id), width, height, fps, floor_kbps: 500, ceiling_kbps: Some(MAX_BITRATE_KBPS) }
    }

    fn input(total_kbps: u32, destinations: Vec<DestSpec>) -> AllocInput {
        AllocInput { total_kbps, audio_reserved_kbps: 0, destinations }
    }

    #[derive(Default)]
    struct FakeEncoders {
        bitrates: HashMap<DestinationId, u32>,
        writes: u32,
    }

    impl FakeEncoders {
        fn apply(&mut self, controller: &mut BandwidthController, now: Instant, input: &AllocInput) {
            let Some(tick) = controller.tick(now, input) else { return };
            for (id, kbps) in tick.writes {
                self.bitrates.insert(id, kbps);
                self.writes += 1;
                controller.note_applied(id, kbps);
            }
        }
    }

    #[test]
    fn absolute_mode_converges_two_destinations_onto_the_allocators_output() {
        let mut controller = BandwidthController::new();
        let mut encoders = FakeEncoders::default();
        let input = input(20_000, vec![spec(1, 1920, 1080, 60), spec(2, 1280, 720, 30)]);
        encoders.apply(&mut controller, Instant::now(), &input);
        let expected = simple_screensharing_client::bandwidth::allocate(&input);
        for (id, kbps) in &expected.per_destination {
            assert_eq!(encoders.bitrates.get(&DestinationId(id.0)), Some(kbps));
        }
        let big = encoders.bitrates[&DestinationId(1)];
        let small = encoders.bitrates[&DestinationId(2)];
        assert!(big > small * 3);
        assert_eq!(big + small, 20_000);
        assert_eq!(encoders.writes, 2);
    }

    #[test]
    fn starting_another_stream_anywhere_shrinks_every_other_destinations_share() {
        let mut controller = BandwidthController::new();
        let mut encoders = FakeEncoders::default();
        let now = Instant::now();
        let two = input(20_000, vec![spec(1, 1920, 1080, 60), spec(2, 1280, 720, 30)]);
        encoders.apply(&mut controller, now, &two);
        let before = encoders.bitrates.clone();
        let three = input(20_000, vec![spec(1, 1920, 1080, 60), spec(2, 1280, 720, 30), spec(3, 1920, 1080, 30)]);
        encoders.apply(&mut controller, now + ALLOC_RECOMPUTE_INTERVAL, &three);
        for id in [DestinationId(1), DestinationId(2)] {
            assert!(encoders.bitrates[&id] < before[&id]);
        }
        assert_eq!(encoders.bitrates.values().sum::<u32>(), 20_000);
    }

    #[test]
    fn recomputes_are_rate_limited_to_one_per_interval() {
        let mut controller = BandwidthController::new();
        let mut encoders = FakeEncoders::default();
        let now = Instant::now();
        encoders.apply(&mut controller, now, &input(20_000, vec![spec(1, 1920, 1080, 60)]));
        assert_eq!(encoders.writes, 1);
        let two = input(20_000, vec![spec(1, 1920, 1080, 60), spec(2, 1920, 1080, 60)]);
        for step in [10u64, 200, 900] {
            encoders.apply(&mut controller, now + Duration::from_millis(step), &two);
            assert_eq!(encoders.writes, 1, "a recompute at +{step}ms should have been rate-limited away");
        }
        encoders.apply(&mut controller, now + ALLOC_RECOMPUTE_INTERVAL, &two);
        assert_eq!(encoders.writes, 3);
        assert_eq!(encoders.bitrates[&DestinationId(1)], 10_000);
    }

    #[test]
    fn hysteresis_suppresses_redundant_and_tiny_reapplications() {
        let mut controller = BandwidthController::new();
        let mut encoders = FakeEncoders::default();
        let mut now = Instant::now();
        let steady = input(20_000, vec![spec(1, 1920, 1080, 60), spec(2, 1280, 720, 30)]);
        encoders.apply(&mut controller, now, &steady);
        assert_eq!(encoders.writes, 2);
        for _ in 0..5 {
            now += ALLOC_RECOMPUTE_INTERVAL;
            encoders.apply(&mut controller, now, &steady);
        }
        assert_eq!(encoders.writes, 2);
        now += ALLOC_RECOMPUTE_INTERVAL;
        encoders.apply(&mut controller, now, &input(20_050, vec![spec(1, 1920, 1080, 60), spec(2, 1280, 720, 30)]));
        assert_eq!(encoders.writes, 2);
        now += ALLOC_RECOMPUTE_INTERVAL;
        encoders.apply(&mut controller, now, &input(10_000, vec![spec(1, 1920, 1080, 60), spec(2, 1280, 720, 30)]));
        assert_eq!(encoders.writes, 4);
    }

    #[test]
    fn the_hysteresis_threshold_is_the_looser_of_five_percent_and_100_kbps() {
        assert!(needs_reapply(None, 1_000));
        assert!(!needs_reapply(Some(8_000), 8_090));
        assert!(needs_reapply(Some(8_000), 8_150));
        assert!(!needs_reapply(Some(400), 415));
        assert!(needs_reapply(Some(400), 430));
        assert!(!needs_reapply(Some(1_000), 1_000));
    }

    #[test]
    fn overshoot_is_kept_for_the_warning_banner() {
        let mut controller = BandwidthController::new();
        let input = input(800, vec![spec(1, 1920, 1080, 60), spec(2, 1280, 720, 30)]);
        let tick = controller.tick(Instant::now(), &input).expect("first tick always recomputes");
        assert_eq!(tick.allocation.overshoot_kbps, 200);
        for (_, kbps) in &tick.allocation.per_destination {
            assert_eq!(*kbps, 500);
        }
        assert_eq!(controller.allocation().map(|a| a.overshoot_kbps), Some(200));
    }

    #[test]
    fn resetting_forgets_what_the_allocator_had_applied() {
        let mut controller = BandwidthController::new();
        let mut encoders = FakeEncoders::default();
        let now = Instant::now();
        let steady = input(20_000, vec![spec(1, 1920, 1080, 60)]);
        encoders.apply(&mut controller, now, &steady);
        assert_eq!(controller.applied_kbps(DestinationId(1)), Some(20_000));
        controller.reset();
        assert_eq!(controller.applied_kbps(DestinationId(1)), None);
        encoders.apply(&mut controller, now, &steady);
        assert_eq!(encoders.writes, 2);
    }
}

// ---------------------------------------------------------------------------
// The new shell
// ---------------------------------------------------------------------------

fn app_with_rooms(names: &[(&str, String)]) -> App {
    let mut state = AppState::default();
    state.room_store = Default::default();
    for (name, js) in names {
        state.room_store.upsert(name.to_string(), js.clone());
    }
    App::with_state(state)
}

fn frame(app: &mut App, ctx: &egui::Context, size: egui::Vec2) {
    let input = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, size)),
        ..Default::default()
    };
    let _ = ctx.run(input, |ctx| {
        let actions = app.draw(ctx);
        for a in actions {
            app.apply(ctx, a);
        }
    });
}

fn ctx() -> egui::Context {
    let ctx = egui::Context::default();
    theme::apply(&ctx);
    ctx
}

#[tokio::test]
async fn room_list_is_saved_order_and_a_pending_connect_reads_as_connecting() {
    let _home = isolated_home();
    let a = unreachable_join_string(1);
    let b = unreachable_join_string(2);
    let mut app = app_with_rooms(&[("Alpha", a.clone()), ("Beta", b.clone())]);
    let rooms = room_entries(&app.state);
    assert_eq!(rooms.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["Alpha", "Beta"]);
    assert!(rooms.iter().all(|r| r.conn == ConnState::Disconnected && r.handle.is_none()));
    // First saved room is selected at startup.
    assert_eq!(app.nav.view, View::Room(a.clone()));

    app.state.start_connect(b.clone(), false).unwrap();
    let rooms = room_entries(&app.state);
    assert_eq!(rooms[1].conn, ConnState::Connecting);
    // A connect to a link that isn't saved still gets a row.
    app.state.cancel_connect();
    let c = unreachable_join_string(3);
    app.state.start_connect(c.clone(), false).unwrap();
    let rooms = room_entries(&app.state);
    assert_eq!(rooms.len(), 3);
    assert_eq!(rooms[2].key, c);
    assert_eq!(rooms[2].conn, ConnState::Connecting);
    assert!(!rooms[2].name.contains("AAAA"), "a row name must never contain the key");
    app.state.cancel_connect();
}

/// #31: a join string re-spelled with a (different) relay cert hash is the
/// same room: one row, found by either spelling, never queued twice.
#[tokio::test]
async fn a_cert_hash_respelling_is_the_same_room() {
    let _home = isolated_home();
    let a = unreachable_join_string(1);
    let hashed = format!("{a}|aZzvDUgnp0ZwLozhaaRsgsdWKtMyGPIwNikFgwbCJlg");
    assert!(same_room(&a, &hashed));
    let mut app = app_with_rooms(&[("Alpha", a.clone())]);
    let ctx = ctx();
    app.state.start_connect(hashed.clone(), false).unwrap();
    let rooms = room_entries(&app.state);
    assert_eq!(rooms.len(), 1, "the in-flight respelling must not add a second row");
    assert_eq!(rooms[0].conn, ConnState::Connecting);
    app.apply(&ctx, UiAction::SelectRoom(hashed.clone()));
    assert!(view_is_room(&app.nav.view, &a));
    app.apply(&ctx, UiAction::Connect(a.clone()));
    app.apply(&ctx, UiAction::Connect(hashed.clone()));
    assert_eq!(app.state.auto_connect_queue.len(), 1, "queued once whatever the spelling");
    app.state.cancel_connect();
}

#[tokio::test]
async fn auto_connect_rooms_are_queued_at_startup() {
    let _home = isolated_home();
    let a = unreachable_join_string(1);
    let mut state = AppState::default();
    state.room_store = Default::default();
    state.room_store.upsert("A".into(), a.clone());
    state.room_store.upsert("B".into(), unreachable_join_string(2));
    state.room_store.set_auto_connect(&a, true);
    let app = App::with_state(state);
    assert_eq!(app.state.auto_connect_queue, vec![a]);
}

#[tokio::test]
async fn opening_a_modal_closes_the_popover_and_escape_like_close_actions_apply() {
    let _home = isolated_home();
    let mut app = app_with_rooms(&[]);
    let ctx = ctx();
    assert_eq!(app.nav.view, View::Welcome);
    let anchor = Rect::from_min_size(egui::pos2(10.0, 10.0), egui::vec2(20.0, 20.0));
    app.apply(&ctx, UiAction::OpenPopover(Popover { kind: PopoverKind::Outgoing, anchor }));
    assert!(app.nav.popover.is_some());
    app.apply(&ctx, UiAction::OpenModal(Modal::Settings));
    assert_eq!(app.nav.modal, Some(Modal::Settings));
    assert!(app.nav.popover.is_none(), "a modal must close the popover");
    app.apply(&ctx, UiAction::CloseModal);
    assert!(app.nav.modal.is_none());
    app.apply(&ctx, UiAction::ShowWatching);
    assert_eq!(app.nav.view, View::Watching);
}

/// The share menu's Resolution pick of an idle room is saved at once (the next share, from the bar's button or the
/// menu's entry, starts with the saved settings), while a staged share is edited in the modal and saved at Go live.
#[tokio::test]
async fn the_resolution_pick_of_the_idle_share_menu_is_saved_but_a_staged_one_waits_for_go_live() {
    use simple_screensharing_client::presets::EncoderPreset;
    let _home = isolated_home();
    let mut app = app_with_rooms(&[]);
    let ctx = ctx();
    assert_eq!(NextStream::of(&app.state).resolution_height, 0, "Native by default");

    app.apply(&ctx, UiAction::SetNextStream(NextStream { resolution_height: 720, ..NextStream::of(&app.state) }));
    assert_eq!(AppState::start_stream_defaults().resolution_height, 720, "saved at the click");
    app.apply(&ctx, UiAction::ApplyPresetToNextStream(EncoderPreset::Gaming));
    assert_eq!(app.state.resolution_height, 720, "a preset does not touch the resolution");
    assert_eq!(AppState::start_stream_defaults().framerate, EncoderPreset::Gaming.framerate(), "the preset is saved too");

    app.shell.staged.insert(RoomHandle(0), StagedShare { capture: CaptureSourceId(0), modal_opened: false, auto: false });
    app.apply(&ctx, UiAction::SetNextStream(NextStream { resolution_height: 1080, ..NextStream::of(&app.state) }));
    assert_eq!(app.state.resolution_height, 1080);
    assert_eq!(AppState::start_stream_defaults().resolution_height, 720, "a staged card saves at Go live only");
}

/// After a restart the idle share menu shows the saved settings, and an idle pick of one field keeps the others
/// (the pick saves the whole struct): a saved 144 fps + 720p survives a fresh app and a 1080p pick.
#[tokio::test]
async fn saved_stream_settings_survive_a_restart_and_an_idle_pick_of_another_field() {
    let _home = isolated_home();
    AppState::set_start_stream_defaults(simple_screensharing_client::rooms::StartStreamDefaults {
        framerate: 144,
        resolution_height: 720,
        ..AppState::start_stream_defaults()
    });
    let mut app = app_with_rooms(&[]);
    let ctx = ctx();
    let shown = NextStream::of(&app.state);
    assert_eq!((shown.framerate, shown.resolution_height), (144, 720), "the idle menu shows the saved values");

    app.apply(&ctx, UiAction::SetNextStream(NextStream { resolution_height: 1080, ..shown }));
    let saved = AppState::start_stream_defaults();
    assert_eq!((saved.framerate, saved.resolution_height), (144, 1080), "only the picked field changed");
}

#[tokio::test]
async fn copy_logs_puts_the_dump_on_the_clipboard_and_toasts() {
    let _home = isolated_home();
    let mut app = app_with_rooms(&[]);
    let ctx = ctx();
    app.apply(&ctx, UiAction::CopyLogs);
    let copied = ctx.output(|o| {
        o.commands.iter().find_map(|c| match c {
            egui::OutputCommand::CopyText(t) => Some(t.clone()),
            _ => None,
        })
    });
    assert!(copied.is_some_and(|t| t.starts_with("Simple Screensharing client log\n")));
    assert_eq!(app.shell.toasts.len(), 1);
}

#[tokio::test]
async fn the_send_diagnostics_checkbox_is_off_by_default_and_persists() {
    // The upload switch is process-wide; the diag_upload tests assert on it under this lock.
    let _lock = simple_screensharing_client::logbuf::TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let _home = isolated_home();
    let mut app = app_with_rooms(&[]);
    let ctx = ctx();
    assert!(!app.state.send_diagnostics, "opt-in: off until ticked");
    assert!(!simple_screensharing_client::diag_upload::enabled());
    app.apply(&ctx, UiAction::SetSendDiagnostics(true));
    assert!(app.state.send_diagnostics && simple_screensharing_client::diag_upload::enabled());
    assert!(simple_screensharing_client::rooms::AppSettings::load().send_diagnostics, "saved to settings.toml");
    app.apply(&ctx, UiAction::SetSendDiagnostics(false));
    assert!(!app.state.send_diagnostics && !simple_screensharing_client::diag_upload::enabled());
    assert!(!simple_screensharing_client::rooms::AppSettings::load().send_diagnostics);
}

#[tokio::test]
async fn toggle_popover_opens_then_closes_the_same_kind() {
    let _home = isolated_home();
    let app = app_with_rooms(&[]);
    let anchor = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(10.0, 10.0));
    let mut actions = Vec::new();
    {
        let mut cx = Cx::new(&app.state, &app.nav, &app.shell, &app.videos, &mut actions);
        cx.toggle_popover(PopoverKind::Outgoing, anchor);
    }
    assert!(matches!(actions.as_slice(), [UiAction::OpenPopover(_)]));
    let nav = Nav { popover: Some(Popover { kind: PopoverKind::Outgoing, anchor }), ..app.nav.clone() };
    let mut actions = Vec::new();
    {
        let mut cx = Cx::new(&app.state, &nav, &app.shell, &app.videos, &mut actions);
        cx.toggle_popover(PopoverKind::Outgoing, anchor);
    }
    assert!(matches!(actions.as_slice(), [UiAction::ClosePopover]));
}

#[tokio::test]
async fn forgetting_the_selected_room_removes_it_and_selects_the_next() {
    let _home = isolated_home();
    let a = unreachable_join_string(1);
    let b = unreachable_join_string(2);
    let mut app = app_with_rooms(&[("Alpha", a.clone()), ("Beta", b.clone())]);
    let ctx = ctx();
    app.apply(&ctx, UiAction::OpenModal(Modal::ForgetConfirm { room: a.clone() }));
    app.apply(&ctx, UiAction::Forget(a.clone()));
    assert!(app.state.room_store.name_for(&a).is_none());
    assert_eq!(app.nav.view, View::Room(b.clone()));
    assert!(app.nav.modal.is_none());
}

#[tokio::test]
async fn joining_a_bad_link_reports_inline_and_starts_nothing() {
    let _home = isolated_home();
    let mut app = app_with_rooms(&[]);
    let ctx = ctx();
    app.apply(&ctx, UiAction::JoinRoom { join_string: "not a link".into(), room_name: String::new() });
    assert!(app.shell.join_error.is_some());
    assert!(app.state.pending_connect.is_none());
    let good = unreachable_join_string(9);
    app.apply(&ctx, UiAction::JoinRoom { join_string: good.clone(), room_name: "Nine".into() });
    assert!(app.shell.join_error.is_none());
    assert_eq!(app.shell.awaiting_join.as_deref(), Some(good.as_str()));
    assert_eq!(app.state.room_store.name_for(&good), Some("Nine"));
    app.state.cancel_connect();
}

/// The shell geometry the spec pins: sidebar 272, every band 56, the header over the whole central width, the
/// centre taking the rest (no People panel and no action band since task I3), at the 800x600 design minimum
/// (PR #4) and three common sizes; and with the sidebar hidden the header spans the window.
#[tokio::test]
async fn shell_regions_match_the_spec_sizes() {
    let _home = isolated_home();
    let a = unreachable_join_string(1);
    let mut app = app_with_rooms(&[("Alpha", a.clone())]);
    // A pending first connect makes the selected room "connecting": the scrolling body, not a stage.
    app.state.start_connect(a.clone(), false).unwrap();
    let ctx = ctx();
    for (w, h) in [(800.0, 600.0), (1280.0, 800.0), (1600.0, 900.0), (1920.0, 1080.0)] {
        frame(&mut app, &ctx, egui::vec2(w, h));
        frame(&mut app, &ctx, egui::vec2(w, h));
        let regions: HashMap<&str, Rect> = shell_regions(&ctx).into_iter().collect();
        let get = |n: &str| *regions.get(n).unwrap_or_else(|| panic!("region {n} missing at {w}x{h}: {regions:?}"));
        let (brand, body, user) = (get("brand"), get("sidebar_body"), get("user_band"));
        assert_eq!(brand.width(), theme::SIDEBAR_W - 1.0, "sidebar inner width (1 px border) at {w}");
        assert_eq!((brand.top(), brand.height()), (0.0, theme::BAND_H));
        assert_eq!((user.bottom(), user.height()), (h, theme::BAND_H));
        assert_eq!((body.top(), body.bottom()), (theme::BAND_H, h - theme::BAND_H));
        let (header, center) = (get("room_header"), get("room_body"));
        assert_eq!((header.left(), header.right(), header.top(), header.height()), (theme::SIDEBAR_W, w, 0.0, theme::BAND_H));
        assert_eq!((center.left(), center.right()), (theme::SIDEBAR_W, w));
        assert_eq!((center.top(), center.bottom()), (theme::BAND_H, h));
        assert!(!regions.contains_key("people") && !regions.contains_key("action_bar"), "the People panel and the action band are gone");
    }
    // The bar's button hides the sidebar: the header takes the whole window width.
    app.apply(&ctx, UiAction::ToggleSidebar);
    frame(&mut app, &ctx, egui::vec2(1280.0, 800.0));
    frame(&mut app, &ctx, egui::vec2(1280.0, 800.0));
    let regions: HashMap<&str, Rect> = shell_regions(&ctx).into_iter().collect();
    assert!(!regions.contains_key("brand"), "no sidebar while hidden");
    assert_eq!((regions["room_header"].left(), regions["room_header"].right()), (0.0, 1280.0));
    assert_eq!(regions["room_body"], Rect::from_min_max(egui::pos2(0.0, theme::BAND_H), egui::pos2(1280.0, 800.0)));
    app.apply(&ctx, UiAction::ToggleSidebar);
    assert!(!app.nav.sidebar_hidden);
    app.state.cancel_connect();
}

/// Mockup `positionPopup`: below and left-aligned; above when it would cross
/// the bottom; pushed left (never flipped to right-aligned) at the right edge.
#[test]
fn popover_hangs_off_the_anchor_like_the_mockup() {
    let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
    let size = egui::vec2(340.0, 200.0);
    let a = Rect::from_min_size(egui::pos2(100.0, 50.0), egui::vec2(120.0, 32.0));
    assert_eq!(popover_pos(screen, a, size), egui::pos2(100.0, 88.0));
    // A bottom-bar button near the right edge: above it, pushed left to 8 px in.
    let b = Rect::from_min_size(egui::pos2(1000.0, 750.0), egui::vec2(124.0, 36.0));
    assert_eq!(popover_pos(screen, b, size), egui::pos2(1280.0 - 8.0 - 340.0, 750.0 - 6.0 - 200.0));
}

/// Stage-6 QC: our capture's label is stored in its creation language; the
/// UI shows any locale's default in the current one, and other labels as is.
#[test]
fn share_label_translates_known_defaults_only() {
    let here = tr("share.video_label", "Screen share");
    assert_eq!(share_label("Screen share"), here);
    assert_eq!(share_label("Bildschirmfreigabe"), here);
    assert_eq!(share_label(""), here);
    assert_eq!(share_label("Screen"), tr("ui.stream.screen", "Screen"));
    assert_eq!(share_label("Spotify"), "Spotify");
    // Task I8: the webcam's wire label is `Webcam` in every language.
    assert_eq!(share_label("Webcam"), tr("ui.stream.webcam", "Webcam"));
}

/// A failed Connect's reason is kept per room (any spelling of it) and
/// cleared by the next attempt.
#[test]
fn connect_errors_are_per_room_and_cleared_by_a_new_attempt() {
    let a = unreachable_join_string(1);
    let hashed = format!("{a}|aZzvDUgnp0ZwLozhaaRsgsdWKtMyGPIwNikFgwbCJlg");
    let mut shell = Shell::default();
    shell.connect_errors.push((a.clone(), "timed out".into()));
    assert_eq!(shell.connect_error(&hashed), Some("timed out"));
    assert_eq!(shell.connect_error(&unreachable_join_string(2)), None);
    shell.clear_connect_error(&hashed);
    assert_eq!(shell.connect_error(&a), None);
    assert_eq!(short_error("\n  first line\nsecond"), "first line");
    assert_eq!(short_error(&"x".repeat(200)).chars().count(), 90);
}

// ---------------------------------------------------------------------------
// "Choose your name" modal
// ---------------------------------------------------------------------------

#[tokio::test]
async fn choose_name_modal_opens_once_while_the_name_is_unset() {
    let _home = isolated_home();
    let mut app = app_with_rooms(&[]);
    let ctx = ctx();
    assert!(!app.state.display_name_set, "a fresh config has no saved name");
    app.prompt_for_name();
    assert_eq!(app.nav.modal, Some(Modal::ChooseName));
    // Later (CloseModal): not offered again this run.
    app.apply(&ctx, UiAction::CloseModal);
    app.prompt_for_name();
    assert!(app.nav.modal.is_none());
    // A new start (fresh App, still nothing saved): offered again.
    let mut app = app_with_rooms(&[]);
    app.prompt_for_name();
    assert_eq!(app.nav.modal, Some(Modal::ChooseName));
}

#[tokio::test]
async fn choose_name_modal_waits_for_another_open_modal() {
    let _home = isolated_home();
    let mut app = app_with_rooms(&[]);
    app.nav.modal = Some(Modal::Settings);
    app.prompt_for_name();
    assert_eq!(app.nav.modal, Some(Modal::Settings));
    app.nav.modal = None;
    app.prompt_for_name();
    assert_eq!(app.nav.modal, Some(Modal::ChooseName));
}

#[tokio::test]
async fn saving_a_name_closes_the_modal_and_it_never_comes_back() {
    let _home = isolated_home();
    let mut app = app_with_rooms(&[]);
    let ctx = ctx();
    app.prompt_for_name();
    // What the modal's Save pushes.
    app.apply(&ctx, UiAction::SetDisplayName("Mo".into()));
    app.apply(&ctx, UiAction::CloseModal);
    assert!(app.state.display_name_set);
    assert_eq!(app.state.display_name, "Mo");
    assert!(app.nav.modal.is_none());
    // Restart: the name is saved, so no prompt even on a fresh App.
    let mut app = app_with_rooms(&[]);
    assert!(app.state.display_name_set);
    app.prompt_for_name();
    assert!(app.nav.modal.is_none());
}

/// #73: "Live in <room>" is announced once per on-air spell, never for a
/// share that is only starting or has failed (those are not in `on_air`).
#[test]
fn live_in_toast_fires_once_per_on_air_spell() {
    use super::newly_on_air;
    use simple_screensharing_client::session::RoomHandle;
    let mut announced = Vec::new();
    assert!(newly_on_air(&mut announced, &[]).is_empty(), "starting or failed share: nothing on air");
    assert_eq!(newly_on_air(&mut announced, &[RoomHandle(7)]), vec![RoomHandle(7)]);
    assert!(newly_on_air(&mut announced, &[RoomHandle(7)]).is_empty(), "no repeat while it stays on air");
    assert!(newly_on_air(&mut announced, &[]).is_empty());
    assert_eq!(newly_on_air(&mut announced, &[RoomHandle(7)]), vec![RoomHandle(7)], "announced again after leaving air");
}

#[tokio::test]
async fn stream_fullscreen_needs_a_watched_stream_and_exit_restores_the_window_state() {
    let _home = isolated_home();
    let mut app = app_with_rooms(&[]);
    let ctx = ctx();
    let key = (RoomHandle(1), 5, 1);
    // No such watched stream: nothing happens.
    app.apply(&ctx, UiAction::EnterStreamFullscreen(key));
    assert!(app.nav.fullscreen.is_none());
    // A stale state (stream gone) is dropped by the next frame.
    app.nav.fullscreen = Some(FullscreenStream { key, was_fullscreen: true });
    app.apply(&ctx, UiAction::ExitStreamFullscreen);
    assert!(app.nav.fullscreen.is_none());
    app.nav.fullscreen = Some(FullscreenStream { key, was_fullscreen: false });
    frame(&mut app, &ctx, egui::vec2(1000.0, 700.0));
    assert!(app.nav.fullscreen.is_none(), "the stream is not watched, so the layout comes back");
}

// ---------------------------------------------------------------------------
// Audio boost (task #114, capped at 200 % and calibration-free since #119) and the viewer's
// "Level loudness" switch (#119). No PipeWire stream is ever created.
// ---------------------------------------------------------------------------

mod audio_boost {
    use super::*;
    use simple_screensharing_client::audio_gain;
    use simple_screensharing_client::rooms::AppSettings;

    #[tokio::test]
    async fn the_boost_defaults_to_one_persists_and_is_clamped_to_200_percent() {
        let _home = isolated_home();
        let mut app = app_with_rooms(&[]);
        let ctx = ctx();
        assert_eq!(app.state.audio_gain, 1.0, "no boost until the user sets one");
        app.apply(&ctx, UiAction::SetAudioGain(1.5));
        assert_eq!(app.state.audio_gain, 1.5);
        assert_eq!(AppSettings::load().audio_gain(), 1.5, "saved to settings.toml");
        app.apply(&ctx, UiAction::SetAudioGain(100.0));
        assert_eq!(app.state.audio_gain, audio_gain::MAX_GAIN);
        assert_eq!(audio_gain::MAX_GAIN, 2.0);
        app.apply(&ctx, UiAction::SetAudioGain(0.0));
        assert_eq!(app.state.audio_gain, audio_gain::MIN_GAIN);
        // A new start picks the saved value up (the next audio share starts with it).
        app.apply(&ctx, UiAction::SetAudioGain(1.8));
        let again = AppState::default();
        assert_eq!(again.audio_gain, 1.8);
    }

    /// #135: a drag previews the boost (state only, nothing written), the release persists it.
    #[tokio::test]
    async fn previewing_the_boost_applies_it_without_saving_until_set() {
        let _home = isolated_home();
        let mut app = app_with_rooms(&[]);
        let ctx = ctx();
        app.apply(&ctx, UiAction::PreviewAudioGain(1.7));
        assert_eq!(app.state.audio_gain, 1.7, "applied at once");
        assert_eq!(AppSettings::load().audio_gain(), 1.0, "not written mid-drag");
        app.apply(&ctx, UiAction::PreviewAudioGain(100.0));
        assert_eq!(app.state.audio_gain, audio_gain::MAX_GAIN, "clamped like the saved one");
        app.apply(&ctx, UiAction::SetAudioGain(1.7));
        assert_eq!(AppSettings::load().audio_gain(), 1.7, "saved on release");
    }

    /// Levelling is on by default, the switch is persisted and drives the process-wide flag
    /// every audio pipeline reads, and Settings draws with it on and off.
    #[tokio::test]
    async fn level_loudness_defaults_on_persists_and_drives_the_leveller_switch() {
        let _home = isolated_home();
        let mut app = app_with_rooms(&[]);
        let ctx = ctx();
        let size = egui::vec2(1000.0, 900.0);
        assert!(app.state.level_loudness, "on by default");
        app.apply(&ctx, UiAction::OpenModal(Modal::Settings));
        frame(&mut app, &ctx, size);
        app.apply(&ctx, UiAction::SetLevelLoudness(false));
        assert!(!app.state.level_loudness);
        // ponytail: no assert on the process-wide `leveller::ENABLED` here: every parallel test that
        // builds an app stores its own setting into it (#130 run: flaky). The flag is a plain store
        // in `SetLevelLoudness`; a serial test lock if it ever grows logic.
        assert!(!AppSettings::load().level_loudness, "saved to settings.toml");
        frame(&mut app, &ctx, size);
        assert!(!AppState::default().level_loudness, "the next start remembers it");
        app.apply(&ctx, UiAction::SetLevelLoudness(true));
        assert!(AppSettings::load().level_loudness);
        frame(&mut app, &ctx, size);
        assert_eq!(app.nav.modal, Some(Modal::Settings));
    }

    /// Task I9: the sound volume defaults to 50, a drag applies it live without saving, the release saves,
    /// the next start remembers it, and Test never plays in a test (the output is only enabled by `App::new`).
    #[tokio::test]
    async fn sound_volume_defaults_to_50_previews_live_and_saves_on_release() {
        let _home = isolated_home();
        let mut app = app_with_rooms(&[]);
        let ctx = ctx();
        let size = egui::vec2(1000.0, 1400.0);
        assert_eq!(app.state.sound_volume, 50);
        app.apply(&ctx, UiAction::OpenModal(Modal::Settings));
        frame(&mut app, &ctx, size);
        app.apply(&ctx, UiAction::PreviewSoundVolume(75));
        assert_eq!(app.state.sound_volume, 75, "applied at once");
        assert_eq!(AppSettings::load().sound_volume, 50, "not written mid-drag");
        app.apply(&ctx, UiAction::PreviewSoundVolume(500));
        assert_eq!(app.state.sound_volume, 100, "clamped");
        app.apply(&ctx, UiAction::SetSoundVolume(35));
        assert_eq!(AppSettings::load().sound_volume, 35, "saved on release");
        assert_eq!(AppState::default().sound_volume, 35, "the next start remembers it");
        for sound in simple_screensharing_client::sounds::Sound::ALL {
            app.apply(&ctx, UiAction::TestSound(sound));
        }
        app.apply(&ctx, UiAction::SetSoundVolume(0));
        app.apply(&ctx, UiAction::TestSound(simple_screensharing_client::sounds::Sound::Join));
        frame(&mut app, &ctx, size);
        assert_eq!(app.nav.modal, Some(Modal::Settings));
    }
}

/// Task #113: the mouse-wheel step of the viewer volume slider.
#[test]
fn wheel_step_is_5_up_to_200_and_10_above_and_symmetric_at_the_boundary() {
    // Up: 5 steps below 200, 10 from 200 on.
    assert_eq!(wheel_step(0, true), 5);
    assert_eq!(wheel_step(95, true), 100);
    assert_eq!(wheel_step(100, true), 105, "passes through the 100 % detent");
    assert_eq!(wheel_step(195, true), 200);
    assert_eq!(wheel_step(200, true), 210);
    assert_eq!(wheel_step(205, true), 210, "an off-grid 205 lands on the 10 grid");
    assert_eq!(wheel_step(490, true), 500);
    assert_eq!(wheel_step(500, true), 500, "clamped");
    // Down: the mirror image.
    assert_eq!(wheel_step(500, false), 490);
    assert_eq!(wheel_step(220, false), 210);
    assert_eq!(wheel_step(210, false), 200);
    assert_eq!(wheel_step(205, false), 200);
    assert_eq!(wheel_step(200, false), 195);
    assert_eq!(wheel_step(105, false), 100);
    assert_eq!(wheel_step(5, false), 0);
    assert_eq!(wheel_step(0, false), 0, "clamped");
    // Up then down is the identity everywhere on the grid.
    for p in (0..500).step_by(5).filter(|p| *p <= 195 || p % 10 == 0) {
        assert_eq!(wheel_step(wheel_step(p, true), false), p, "p={p}");
    }
}

/// Task #113: real egui events. A wheel notch over the slider steps the value and
/// is consumed (the `ScrollArea` around it does not move); a notch beside it
/// scrolls the area and leaves the value alone.
#[test]
fn wheel_over_the_volume_slider_steps_it_and_does_not_scroll_the_panel() {
    let ctx = ctx();
    let size = egui::vec2(300.0, 200.0);
    let mut percent = 195u32;
    let mut changed = false;
    let mut offset = 0.0f32;
    let mut slider_rect = Rect::NOTHING;
    let run = |events: Vec<egui::Event>, percent: &mut u32, changed: &mut bool, offset: &mut f32, slider_rect: &mut Rect| {
        let input = egui::RawInput { screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, size)), events, ..Default::default() };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let out = egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    ui.set_width(200.0);
                    let r = volume_slider(ui, percent);
                    *slider_rect = r.rect;
                    *changed = r.changed();
                    ui.allocate_space(egui::vec2(10.0, 2000.0));
                });
                *offset = out.state.offset.y;
            });
        });
    };
    let wheel = |y: f32| egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Line, delta: egui::vec2(0.0, y), modifiers: egui::Modifiers::NONE };
    run(vec![], &mut percent, &mut changed, &mut offset, &mut slider_rect);
    let on = slider_rect.center();
    run(vec![egui::Event::PointerMoved(on)], &mut percent, &mut changed, &mut offset, &mut slider_rect);
    // Wheel forward over the slider: 195 -> 200 -> 210, then back 210 -> 200 -> 195.
    for want in [200, 210] {
        run(vec![wheel(1.0)], &mut percent, &mut changed, &mut offset, &mut slider_rect);
        assert_eq!(percent, want);
        assert!(changed);
    }
    for want in [200, 195] {
        run(vec![wheel(-1.0)], &mut percent, &mut changed, &mut offset, &mut slider_rect);
        assert_eq!(percent, want);
    }
    // Let the smoothing tail drain; the area never moved.
    for _ in 0..5 {
        run(vec![], &mut percent, &mut changed, &mut offset, &mut slider_rect);
    }
    assert_eq!(offset, 0.0, "the wheel was consumed by the slider");
    // Beside the slider the wheel scrolls the area and leaves the value alone.
    let off = egui::pos2(slider_rect.center().x, 150.0);
    run(vec![egui::Event::PointerMoved(off)], &mut percent, &mut changed, &mut offset, &mut slider_rect);
    run(vec![wheel(-1.0)], &mut percent, &mut changed, &mut offset, &mut slider_rect);
    for _ in 0..5 {
        run(vec![], &mut percent, &mut changed, &mut offset, &mut slider_rect);
    }
    assert_eq!(percent, 195);
    assert!(offset > 0.0, "the panel scrolls when the pointer is not on the slider");
}

/// #135, user: "make sure that when the volume slider is moved it instantly sets the volume even
/// while moving and not only when the user actually lifts his mouse button". Real egui events: press
/// on the tile's volume slider and drag, never release; every moved frame must already push a
/// `SetVolume` (which is what reaches the decoder's `volume` element).
#[test]
fn the_tile_volume_slider_pushes_set_volume_while_the_button_is_still_down() {
    let ctx = ctx();
    let size = egui::vec2(300.0, 100.0);
    let key: StreamKey = (RoomHandle(1), 7, 2);
    let mut st: Option<(StreamKey, u32)> = None;
    let mut applied = 100u32;
    let mut slider = Rect::NOTHING;
    let run = |events: Vec<egui::Event>, st: &mut Option<(StreamKey, u32)>, applied: u32, slider: &mut Rect| -> Vec<UiAction> {
        let mut acts = Vec::new();
        let input = egui::RawInput { screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, size)), events, ..Default::default() };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(200.0);
                *slider = stage::tile_volume_slider(ui, st, key, applied, applied, &mut acts).rect;
            });
        });
        acts
    };
    run(vec![], &mut st, applied, &mut slider);
    let rect = slider;
    let at = |t: f32| egui::pos2(rect.left() + 7.0 + (rect.width() - 14.0) * t, rect.center().y);
    let button = |pos, pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
    run(vec![egui::Event::PointerMoved(at(0.2))], &mut st, applied, &mut slider);
    run(vec![button(at(0.2), true)], &mut st, applied, &mut slider);
    let mut pushed = Vec::new();
    for t in [0.3, 0.4, 0.5, 0.6] {
        for a in run(vec![egui::Event::PointerMoved(at(t))], &mut st, applied, &mut slider) {
            if let UiAction::SetVolume { stream, volume_percent, muted } = a {
                assert_eq!(stream, key);
                assert!(!muted);
                pushed.push(volume_percent);
                applied = volume_percent; // the session applied it
            }
        }
    }
    assert!(ctx.input(|i| i.pointer.any_down()), "the button was never released");
    assert!(pushed.len() >= 3, "a SetVolume per moved frame while dragging, got {pushed:?}");
    assert!(pushed.windows(2).all(|w| w[0] < w[1]), "following the pointer to the right: {pushed:?}");
}

/// D1: scrolling on the stream menu's volume slider moves it (5 % a notch up to 200 %, 10 % above) and pushes
/// `SetVolume` for every notch, like a drag does.
#[test]
fn the_stream_menus_volume_slider_steps_with_the_wheel_and_pushes_every_notch() {
    let ctx = ctx();
    let size = egui::vec2(300.0, 100.0);
    let key: StreamKey = (RoomHandle(1), 7, 2);
    let mut st: Option<(StreamKey, u32)> = None;
    let mut slider = Rect::NOTHING;
    let mut shown = 195u32;
    let run = |events: Vec<egui::Event>, st: &mut Option<(StreamKey, u32)>, shown: &mut u32, slider: &mut Rect| -> Vec<u32> {
        let mut acts = Vec::new();
        let input = egui::RawInput { screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, size)), events, ..Default::default() };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(200.0);
                *slider = stage::tile_volume_slider(ui, st, key, *shown, *shown, &mut acts).rect;
            });
        });
        let pushed: Vec<u32> = acts.iter().filter_map(|a| if let UiAction::SetVolume { volume_percent, .. } = a { Some(*volume_percent) } else { None }).collect();
        if let Some(v) = pushed.last() {
            *shown = *v; // the session applied it
        }
        pushed
    };
    let wheel = |y: f32| egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Line, delta: egui::vec2(0.0, y), modifiers: egui::Modifiers::NONE };
    run(vec![], &mut st, &mut shown, &mut slider);
    run(vec![egui::Event::PointerMoved(slider.center())], &mut st, &mut shown, &mut slider);
    assert_eq!(run(vec![wheel(1.0)], &mut st, &mut shown, &mut slider), [200], "195 -> 200");
    assert_eq!(run(vec![wheel(1.0)], &mut st, &mut shown, &mut slider), [210], "above 200 the step is 10");
    assert_eq!(run(vec![wheel(-1.0)], &mut st, &mut shown, &mut slider), [200]);
    assert_eq!(run(vec![wheel(-1.0)], &mut st, &mut shown, &mut slider), [195], "and 5 again at or below 200");
}

/// The stage's layout choice is per view (each room and Watched keep their own) and only
/// `UiAction`s change it; the two stage options are global.
#[tokio::test]
async fn the_stage_layout_is_per_view_and_set_through_actions() {
    let _home = isolated_home();
    let mut app = app_with_rooms(&[]);
    let ctx = ctx();
    let (a, b) = (StageView::Room(RoomHandle(1)), StageView::Room(RoomHandle(2)));
    assert_eq!(app.shell.stage.layout(&a), StageLayout::Split, "Split until changed");
    app.apply(&ctx, UiAction::SetStageLayout { view: a.clone(), layout: StageLayout::Floating });
    app.apply(&ctx, UiAction::SetStageLayout { view: StageView::Watched, layout: StageLayout::Crop });
    assert_eq!(app.shell.stage.layout(&a), StageLayout::Floating);
    assert_eq!(app.shell.stage.layout(&b), StageLayout::Split);
    assert_eq!(app.shell.stage.layout(&StageView::Watched), StageLayout::Crop);
    assert!(!app.shell.stage.hide_own && !app.shell.stage.always_names);
    app.apply(&ctx, UiAction::SetHideOwnStreams(true));
    app.apply(&ctx, UiAction::SetAlwaysShowNames(true));
    assert!(!app.shell.stage.show_stats, "stats are off until switched on");
    app.apply(&ctx, UiAction::SetShowStats(true));
    assert!(app.shell.stage.hide_own && app.shell.stage.always_names && app.shell.stage.show_stats);
    // The grid direction is per view too: Auto until changed, saved with the view.
    assert_eq!(app.shell.stage.direction(&a), GridDirection::Auto);
    app.apply(&ctx, UiAction::SetGridDirection { view: a.clone(), direction: GridDirection::Horizontal });
    app.apply(&ctx, UiAction::SetGridDirection { view: StageView::Watched, direction: GridDirection::Vertical });
    assert_eq!(app.shell.stage.direction(&a), GridDirection::Horizontal);
    assert_eq!(app.shell.stage.direction(&b), GridDirection::Auto);
    assert_eq!(app.shell.stage.direction(&StageView::Watched), GridDirection::Vertical);
    assert_eq!(app.shell.stage.layout(&a), StageLayout::Floating, "the direction leaves the layout alone");
    let saved = simple_screensharing_client::rooms::AppSettings::load().stage;
    assert_eq!(saved.views[simple_screensharing_client::rooms::WATCHED_KEY].direction, GridDirection::Vertical);
}

/// The control bar, an open menu and stage fullscreen draw at the 800 px design minimum and bigger ones; stage
/// fullscreen draws the stage alone (no sidebar, no header) over the whole window and ends with the stage.
#[tokio::test]
async fn the_stage_bar_menus_and_fullscreen_draw_at_every_window_size() {
    use super::stage::BarMenu;
    let _home = isolated_home();
    let mut app = app_with_rooms(&[]);
    app.nav.view = View::Watching;
    let ctx = ctx();
    let anchor =Rect::from_min_size(egui::pos2(500.0, 540.0), egui::vec2(68.0, 40.0));
    for (w, h) in [(800.0, 600.0), (1280.0, 800.0), (1920.0, 1080.0)] {
        let size = egui::vec2(w, h);
        frame(&mut app, &ctx, size);
        frame(&mut app, &ctx, size);
        for menu in [BarMenu::Layout, BarMenu::Share, BarMenu::Audio] {
            app.apply(&ctx, UiAction::OpenPopover(Popover { kind: PopoverKind::Bar(menu), anchor }));
            frame(&mut app, &ctx, size);
            frame(&mut app, &ctx, size);
            app.apply(&ctx, UiAction::ClosePopover);
        }
        app.apply(&ctx, UiAction::EnterStageFullscreen);
        frame(&mut app, &ctx, size);
        frame(&mut app, &ctx, size);
        let regions: HashMap<&str, Rect> = shell_regions(&ctx).into_iter().collect();
        assert!(!regions.contains_key("room_header") && !regions.contains_key("brand"), "fullscreen draws the stage alone at {w}x{h}");
        assert_eq!(regions["room_body"], Rect::from_min_size(egui::Pos2::ZERO, size));
        app.apply(&ctx, UiAction::ExitStageFullscreen);
        assert!(app.nav.stage_fullscreen.is_none());
    }
    // It ends with the stage: leaving "Watched" for the welcome view drops a stale fullscreen at the next frame.
    app.apply(&ctx, UiAction::EnterStageFullscreen);
    app.nav.view = View::Welcome;
    frame(&mut app, &ctx, egui::vec2(1280.0, 800.0));
    assert!(app.nav.stage_fullscreen.is_none());
}

/// The window may be as narrow as 100 px (a tiling compositor's thin column). Nothing has to be usable there, but no
/// view, menu or modal may panic (an inverted `clamp`, a negative size), with the sidebar shown or hidden.
#[tokio::test]
async fn every_view_menu_and_modal_draws_in_a_very_narrow_window() {
    use super::modals::SettingsTab;
    use super::stage::BarMenu;
    let _home = isolated_home();
    let a = unreachable_join_string(1);
    let mut app = app_with_rooms(&[("Alpha", a.clone())]);
    app.state.start_connect(a.clone(), false).unwrap();
    let ctx = ctx();
    let room = RoomHandle(1);
    for w in [100.0, 180.0, 272.0, 320.0, 500.0] {
        let size = egui::vec2(w, 600.0);
        let anchor = Rect::from_min_size(egui::pos2(w / 2.0, 540.0), egui::vec2(68.0, 40.0));
        for _sidebar in 0..2 {
            for view in [View::Welcome, View::Watching, View::Room(a.clone())] {
                app.nav.view = view;
                frame(&mut app, &ctx, size);
                frame(&mut app, &ctx, size);
                for menu in [BarMenu::Share, BarMenu::Audio, BarMenu::Webcam, BarMenu::Layout, BarMenu::Room, BarMenu::Invite] {
                    app.apply(&ctx, UiAction::OpenPopover(Popover { kind: PopoverKind::Bar(menu), anchor }));
                    frame(&mut app, &ctx, size);
                    frame(&mut app, &ctx, size);
                    app.apply(&ctx, UiAction::ClosePopover);
                }
                for modal in [
                    Modal::CreateJoin,
                    Modal::ChooseName,
                    Modal::AudioSettings { room },
                    Modal::WebcamSettings { room },
                    Modal::LeaveConfirm { room },
                    Modal::SharePick { room, auto: false, nodes: Vec::new() },
                    Modal::ForgetConfirm { room: a.clone() },
                    Modal::Rename { room: a.clone() },
                ] {
                    app.apply(&ctx, UiAction::OpenModal(modal));
                    frame(&mut app, &ctx, size);
                    frame(&mut app, &ctx, size);
                    app.apply(&ctx, UiAction::CloseModal);
                }
                for tab in [SettingsTab::Profile, SettingsTab::Interface, SettingsTab::Playback, SettingsTab::Diagnostics] {
                    app.apply(&ctx, UiAction::OpenModal(Modal::Settings));
                    frame(&mut app, &ctx, size);
                    app.modals.settings_tab = tab;
                    frame(&mut app, &ctx, size);
                    frame(&mut app, &ctx, size);
                    app.apply(&ctx, UiAction::CloseModal);
                }
            }
            app.apply(&ctx, UiAction::ToggleSidebar);
        }
    }
}

/// Task I7: the audio settings menu draws; the exclusion list is saved, hides matching sources from every list, and
/// an entry removed brings them back; a saved empty list stays empty.
#[tokio::test]
async fn the_audio_settings_menu_draws_and_the_exclusion_list_filters_the_source_lists() {
    use simple_screensharing_client::audio::{AudioGroup, AudioSource};
    let _home = isolated_home();
    let mut app = app_with_rooms(&[]);
    let ctx = ctx();
    let src = |id: u32, name: &str, group| AudioSource { id, name: name.to_string(), serial: Some(u64::from(id)), group, aliases: vec![name.to_string()] };
    app.state.set_audio_sources(vec![src(1, "Skill Up!.exe", AudioGroup::Games), src(2, "Discord", AudioGroup::VoiceChat), src(3, "Firefox", AudioGroup::Browsers)]);
    let names = |app: &App| app.state.audio_sources.iter().map(|s| s.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(&app), vec!["Skill Up!.exe", "Firefox"], "Discord is on the default list: off every source list");
    assert_eq!(app.state.audio_exclusions.get(), vec!["Discord", "TeamSpeak"]);

    app.apply(&ctx, UiAction::OpenModal(Modal::AudioSettings { room: RoomHandle(1) }));
    let size = egui::vec2(1280.0, 800.0);
    frame(&mut app, &ctx, size);
    frame(&mut app, &ctx, size);
    app.apply(&ctx, UiAction::OpenPopover(Popover { kind: PopoverKind::AudioExclude, anchor: Rect::from_min_size(egui::pos2(700.0, 500.0), egui::vec2(70.0, 32.0)) }));
    frame(&mut app, &ctx, size);
    frame(&mut app, &ctx, size);

    // Any case, any part of the name; blanks and duplicates are dropped.
    app.apply(&ctx, UiAction::SetAudioExclusions(vec!["  fire".into(), "".into(), "FIRE".into()]));
    assert_eq!(app.state.audio_exclusions.get(), vec!["fire"]);
    assert_eq!(names(&app), vec!["Skill Up!.exe", "Discord"], "Discord is back, Firefox is gone");
    assert!(simple_screensharing_client::rooms::AppSettings::load().audio_exclusions == vec!["fire".to_string()], "saved");
    app.apply(&ctx, UiAction::SetAudioExclusions(vec![]));
    assert_eq!(names(&app).len(), 3);
    assert!(simple_screensharing_client::rooms::AppSettings::load().audio_exclusions.is_empty(), "an empty list stays empty");
    frame(&mut app, &ctx, size);
}

/// Task I8: the webcam menu and its modal draw with a camera listed (and with none), a camera or mode picked in it is
/// saved (and a new camera resets the mode), and the Layout menu's "Webcam in picture" is a per-view option.
#[tokio::test]
async fn the_webcam_menu_and_modal_draw_and_picks_are_saved_and_the_pip_option_is_per_view() {
    use super::stage::BarMenu;
    use simple_screensharing_client::capture::webcam::{Camera, Mode};
    use simple_screensharing_client::rooms::{AppSettings, WebcamSettings};
    let _home = isolated_home();
    let mut app = app_with_rooms(&[]);
    let ctx = ctx();
    let size = egui::vec2(1280.0, 800.0);
    let mode = |format: &str, w, h, fps| Mode { format: format.into(), width: w, height: h, fps_num: fps, fps_den: 1 };
    let cams = vec![
        Camera { name: "Cam A".into(), device: "/dev/video0".into(), modes: vec![mode("MJPG", 1280, 720, 30), mode("YUY2", 640, 480, 15)] },
        Camera { name: "Cam B".into(), device: "/dev/video2".into(), modes: vec![mode("MJPG", 640, 480, 30)] },
    ];
    let draw = |app: &mut App| {
        frame(app, &ctx, size);
        frame(app, &ctx, size);
    };

    // No camera listed: the modal and the dropdown still draw.
    app.apply(&ctx, UiAction::OpenModal(Modal::WebcamSettings { room: RoomHandle(1) }));
    draw(&mut app);
    app.apply(&ctx, UiAction::CloseModal);
    app.nav.view = View::Watching;
    app.apply(&ctx, UiAction::OpenPopover(Popover { kind: PopoverKind::Bar(BarMenu::Webcam), anchor: Rect::from_min_size(egui::pos2(500.0, 540.0), egui::vec2(68.0, 40.0)) }));
    draw(&mut app);
    app.apply(&ctx, UiAction::ClosePopover);

    // Two cameras: nothing saved yet resolves to the first camera and its default mode (720p MJPG at 30).
    app.state.webcams = cams.clone();
    assert_eq!(app.state.webcam_choice(), Some((0, 0)));
    assert_eq!(app.state.webcam_spec().map(|s| (s.device, s.mode.key())), Some(("/dev/video0".to_string(), "MJPG 1280x720@30".to_string())));
    app.apply(&ctx, UiAction::OpenModal(Modal::WebcamSettings { room: RoomHandle(1) }));
    draw(&mut app);

    // Picking a mode saves camera and mode; a new camera resets the mode; codec and bitrate keep.
    let saved = || AppSettings::load().webcam;
    app.apply(&ctx, UiAction::SetWebcam(WebcamSettings { camera: "Cam A".into(), mode: "YUYV 640x480@15".into(), ..app.state.webcam.clone() }));
    assert_eq!((saved().camera.as_str(), saved().mode.as_str()), ("Cam A", "YUYV 640x480@15"));
    assert_eq!(app.state.webcam_choice(), Some((0, 1)));
    app.apply(&ctx, UiAction::SetWebcam(WebcamSettings { codec: simple_screensharing_client::capture::VideoCodec::H265, bitrate_kbps: 1800, ..app.state.webcam.clone() }));
    app.apply(&ctx, UiAction::SetWebcam(WebcamSettings { camera: "Cam B".into(), mode: String::new(), ..app.state.webcam.clone() }));
    assert_eq!(app.state.webcam_choice(), Some((1, 0)), "the new camera's default mode");
    assert_eq!((saved().bitrate_kbps, saved().codec), (1800, simple_screensharing_client::capture::VideoCodec::H265));
    draw(&mut app);
    // A saved camera that is unplugged falls back to the first, without forgetting the saved name.
    app.state.webcams = cams[..1].to_vec();
    assert_eq!(app.state.webcam_choice(), Some((0, 0)));
    assert_eq!(app.state.webcam.camera, "Cam B");
    draw(&mut app);

    // "Webcam in picture" belongs to a view: switching it off in one stage leaves the other alone.
    let room = StageView::Room(RoomHandle(1));
    assert!(app.shell.stage.pip(&StageView::Watched) && app.shell.stage.pip(&room), "on until switched off (#131)");
    app.apply(&ctx, UiAction::SetStagePip { view: StageView::Watched, on: false });
    assert!(!app.shell.stage.pip(&StageView::Watched) && app.shell.stage.pip(&room));
    app.apply(&ctx, UiAction::SetStagePip { view: room.clone(), on: false });
    app.apply(&ctx, UiAction::SetStagePip { view: StageView::Watched, on: true });
    assert!(app.shell.stage.pip(&StageView::Watched) && !app.shell.stage.pip(&room));
    draw(&mut app);
}

/// #131: the Layout menu's choices survive a restart: written by the actions, read back by a new
/// `StageSettings`, a room found again by its identity (a new handle, a join string with a cert hash added).
#[tokio::test]
async fn the_layout_menu_choices_are_saved_and_loaded() {
    use simple_screensharing_client::rooms::AppSettings;
    let _home = isolated_home();
    let mut app = app_with_rooms(&[]);
    let ctx = ctx();
    let s = &app.shell.stage;
    assert_eq!((s.hide_own, s.always_names, s.show_stats), (false, false, false), "fresh install defaults");
    assert_eq!((s.layout(&StageView::Watched), s.pip(&StageView::Watched)), (StageLayout::Split, true));
    let js = unreachable_join_string(7);
    app.shell.stage.sync_rooms([(RoomHandle(1), js.as_str())].into_iter());
    let room = StageView::Room(RoomHandle(1));
    app.apply(&ctx, UiAction::SetStageLayout { view: room.clone(), layout: StageLayout::Crop });
    app.apply(&ctx, UiAction::SetStagePip { view: room.clone(), on: false });
    app.apply(&ctx, UiAction::SetStageLayout { view: StageView::Watched, layout: StageLayout::Floating });
    app.apply(&ctx, UiAction::SetHideOwnStreams(true));
    app.apply(&ctx, UiAction::SetShowStats(true));
    assert!(!app.shell.stage.preview_unfocused, "Hide when unfocused is on by default");
    app.apply(&ctx, UiAction::SetHideWhenUnfocused(false));

    let mut restarted = StageSettings::from_saved(AppSettings::load().stage);
    assert_eq!((restarted.hide_own, restarted.always_names, restarted.show_stats), (true, false, true));
    assert!(restarted.preview_unfocused, "unchecking Hide when unfocused survives a restart");
    assert_eq!(restarted.layout(&StageView::Watched), StageLayout::Floating);
    assert!(restarted.pip(&StageView::Watched));
    let other = unreachable_join_string(8);
    restarted.sync_rooms([(RoomHandle(9), js.as_str()), (RoomHandle(10), other.as_str())].into_iter());
    let (r9, r10) = (StageView::Room(RoomHandle(9)), StageView::Room(RoomHandle(10)));
    assert_eq!((restarted.layout(&r9), restarted.pip(&r9)), (StageLayout::Crop, false));
    assert_eq!((restarted.layout(&r10), restarted.pip(&r10)), (StageLayout::Split, true), "another room keeps the defaults");

    // Back to the defaults leaves no entry behind.
    app.apply(&ctx, UiAction::SetStageLayout { view: room.clone(), layout: StageLayout::Split });
    app.apply(&ctx, UiAction::SetStagePip { view: room, on: true });
    assert_eq!(AppSettings::load().stage.views.len(), 1, "only Watched differs");
}

/// "Watched streams" is the stage even with nothing watched, and a frame of it draws (the note) without
/// touching anything; the welcome view is not a stage.
#[tokio::test]
async fn watched_streams_is_a_stage_and_the_welcome_view_is_not() {
    let _home = isolated_home();
    let mut app = app_with_rooms(&[]);
    let ctx = ctx();
    let size = egui::vec2(1280.0, 800.0);
    frame(&mut app, &ctx, size);
    let mut actions = Vec::new();
    assert!(!room::shows_stage(&Cx::new(&app.state, &app.nav, &app.shell, &app.videos, &mut actions)), "welcome");
    app.nav.view = View::Watching;
    assert!(room::shows_stage(&Cx::new(&app.state, &app.nav, &app.shell, &app.videos, &mut actions)));
    frame(&mut app, &ctx, size);
    assert_eq!(Cx::new(&app.state, &app.nav, &app.shell, &app.videos, &mut actions).stage_view(), Some(StageView::Watched));
}

/// #135: the Boost slider's mid-drag action is live and unsaved, the release saves.
#[test]
fn the_boost_slider_previews_while_the_pointer_is_down_and_saves_on_release() {
    use super::audio_settings::boost_action;
    assert!(boost_action(1.5, 1.0, false).is_some_and(|a| matches!(a, UiAction::PreviewAudioGain(g) if g == 1.5)));
    assert!(boost_action(1.5, 1.5, false).is_none(), "nothing new to apply");
    assert!(boost_action(1.5, 1.5, true).is_some_and(|a| matches!(a, UiAction::SetAudioGain(g) if g == 1.5)), "saved even though already applied");
}

/// #126: the loudness-levelling button next to the volume slider reports a click (the
/// caller then sends `SetLevelLoudness(!on)`) and nothing else.
#[test]
fn level_toggle_reports_a_click_only_on_the_button() {
    let ctx = ctx();
    let rect = Rect::from_min_size(egui::pos2(20.0, 20.0), egui::vec2(25.0, 25.0));
    let run = |events: Vec<egui::Event>, on: bool| {
        let input = egui::RawInput { screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(200.0, 100.0))), events, ..Default::default() };
        let mut clicked = false;
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| clicked = level_toggle(ui, rect, egui::Id::new("lt"), on));
        });
        clicked
    };
    let btn = |pos, pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
    for on in [true, false] {
        run(vec![egui::Event::PointerMoved(rect.center())], on);
        run(vec![btn(rect.center(), true)], on);
        assert!(run(vec![btn(rect.center(), false)], on), "click on the button, on={on}");
        let away = egui::pos2(150.0, 80.0);
        run(vec![egui::Event::PointerMoved(away)], on);
        run(vec![btn(away, true)], on);
        assert!(!run(vec![btn(away, false)], on), "click beside it, on={on}");
    }
}

/// #115: after an audio source switch the old share is `Stopping` for a second
/// or more, and both audio captures send into the room. The bar must follow the
/// new one (its level, its mute), not the dying one.
#[test]
fn the_bar_follows_the_live_audio_share_not_the_stopping_one() {
    use simple_screensharing_client::session::{AUDIO_DESTINATION_PARAMS, Destination, DestinationId, LocalCapture, ShareStatus};
    let room = RoomHandle(3);
    let audio = |status: ShareStatus, label: &str, room: RoomHandle| LocalCapture {
        kind: StreamKind::Audio,
        label: label.to_string(),
        status,
        audio_for_capture: None,
        destinations: indexmap::IndexMap::from([(
            DestinationId(label.len() as u32),
            Destination {
                room,
                stream_id: 0,
                params: AUDIO_DESTINATION_PARAMS,
                runtime: None,
                pending: None,
                edit: Destination::edit_from(AUDIO_DESTINATION_PARAMS),
                apply_rx: None,
            },
        )]),
    };
    let (_tx_old, rx_old) = tokio::sync::oneshot::channel();
    let (_tx_new, rx_new) = tokio::sync::oneshot::channel();
    let mut state = AppState::default();
    state.captures.insert(CaptureSourceId(20), audio(ShareStatus::Stopping(rx_old), "old", room));
    assert_eq!(state.audio_share_in(room), Some(CaptureSourceId(20)), "a lone stopping share is still shown");
    state.captures.insert(CaptureSourceId(21), audio(ShareStatus::Starting(rx_new), "newer", room));
    assert_eq!(state.audio_share_in(room), Some(CaptureSourceId(21)));
    assert_eq!(state.audio_share_in(RoomHandle(99)), None, "another room has none");
}

// ---------------------------------------------------------------------------
// Task #132: "the pop-out sometimes just closes all by itself". A re-created watch (reconnect,
// L3, relay restart, the sharer stopping and re-sharing) is a new (ConnId, StreamId) key, and the
// `popped` flag lived on the old key's entry: the window vanished and the stream reappeared in its
// tile. `VideoViews::sync_with` now carries the pop-out over to a *resumed* watch.
// ---------------------------------------------------------------------------

mod popout_survives_resume {
    use std::time::{Duration, Instant};

    use simple_screensharing_client::decode::StreamDecoder;
    use simple_screensharing_client::session::{REWATCH_GRACE, RoomHandle};

    use super::super::video::{LiveWatch, StreamKey, VideoViews};

    const ROOM: RoomHandle = RoomHandle(1);

    fn watch(key: StreamKey, label: &str, resumed: bool) -> LiveWatch {
        let source = StreamDecoder::new(key.2).expect("decoder").frames();
        LiveWatch { key, source, identity: Some(("bob".into(), label.into())), resumed }
    }

    /// bob's "Screen" popped out under `(ROOM, 10, 1)`, then its watch ends.
    fn popped_then_ended(now: Instant) -> VideoViews {
        let mut v = VideoViews::default();
        let old = (ROOM, 10, 1);
        v.sync_with(vec![watch(old, "Screen", false)], &[ROOM], now);
        v.get_mut(old).unwrap().popped = true;
        // The next frame refreshes the remembered identity of a popped entry.
        let source = v.get(old).unwrap().view.lock().unwrap().source().clone();
        v.sync_with(vec![LiveWatch { key: old, source, identity: Some(("bob".into(), "Screen".into())), resumed: false }], &[ROOM], now);
        assert_eq!(v.popped(), vec![old]);
        v.sync_with(vec![], &[ROOM], now);
        assert!(v.keys().is_empty() && v.popped().is_empty(), "the ended watch's entry is gone");
        v
    }

    #[tokio::test]
    async fn a_resumed_watch_of_the_same_stream_is_popped_out_again() {
        let now = Instant::now();
        let mut v = popped_then_ended(now);
        // After a reconnect the owner has a new ConnId and the stream a new StreamId.
        let new = (ROOM, 77, 3);
        v.sync_with(vec![watch(new, "Screen", true)], &[ROOM], now + Duration::from_secs(5));
        assert_eq!(v.popped(), vec![new], "the pop-out window must come back with the stream");
    }

    #[tokio::test]
    async fn only_the_same_stream_resumed_in_time_inherits_the_pop_out() {
        let now = Instant::now();
        let new = (ROOM, 77, 3);
        // A watch the user started by hand never inherits one.
        let mut v = popped_then_ended(now);
        v.sync_with(vec![watch(new, "Screen", false)], &[ROOM], now);
        assert!(v.popped().is_empty());
        // Another stream of the owner does not either.
        let mut v = popped_then_ended(now);
        v.sync_with(vec![watch(new, "Window", true)], &[ROOM], now);
        assert!(v.popped().is_empty());
        // Too late.
        let mut v = popped_then_ended(now);
        v.sync_with(vec![], &[ROOM], now + REWATCH_GRACE + Duration::from_secs(1));
        v.sync_with(vec![watch(new, "Screen", true)], &[ROOM], now + REWATCH_GRACE + Duration::from_secs(2));
        assert!(v.popped().is_empty());
        // The room was left meanwhile (neither joined nor reconnecting).
        let mut v = popped_then_ended(now);
        v.sync_with(vec![], &[], now);
        v.sync_with(vec![watch(new, "Screen", true)], &[ROOM], now);
        assert!(v.popped().is_empty());
        // One pending pop-out is used up by one resumed watch.
        let mut v = popped_then_ended(now);
        v.sync_with(vec![watch(new, "Screen", true)], &[ROOM], now);
        v.get_mut(new).unwrap().popped = false;
        v.sync_with(vec![], &[ROOM], now);
        v.sync_with(vec![watch((ROOM, 78, 4), "Screen", true)], &[ROOM], now);
        assert!(v.popped().is_empty(), "a tile the user brought back is not popped again");
    }
}

/// Settings tabs (2026-11-04): opens on Profile, every tab draws, and the chosen tab survives a close/reopen.
#[tokio::test]
async fn settings_tabs_open_on_profile_draw_each_and_stay_selected() {
    use modals::SettingsTab;
    let _home = isolated_home();
    let mut app = app_with_rooms(&[]);
    let ctx = ctx();
    let size = egui::vec2(1000.0, 900.0);
    assert_eq!(app.modals.settings_tab, SettingsTab::Profile);
    app.apply(&ctx, UiAction::OpenModal(Modal::Settings));
    for tab in [SettingsTab::Profile, SettingsTab::Interface, SettingsTab::Diagnostics] {
        app.modals.settings_tab = tab;
        frame(&mut app, &ctx, size);
        assert_eq!(app.nav.modal, Some(Modal::Settings));
    }
    app.apply(&ctx, UiAction::CloseModal);
    app.apply(&ctx, UiAction::OpenModal(Modal::Settings));
    frame(&mut app, &ctx, size);
    assert_eq!(app.modals.settings_tab, SettingsTab::Diagnostics, "kept while the app runs");
}

/// The bar's Share button stages with `auto`: the ready capture goes live by itself (the remembered settings), the menu's entry
/// does not (it opens the modal); a room that is not joined holds an automatic share back.
#[test]
fn an_automatic_staged_share_goes_live_by_itself_only_in_a_joined_room() {
    let auto = StagedShare { capture: simple_screensharing_client::session::CaptureSourceId(1), modal_opened: false, auto: true };
    let manual = StagedShare { auto: false, ..auto.clone() };
    assert!(auto.goes_live_by_itself(true));
    assert!(!auto.goes_live_by_itself(false), "a suspended room keeps it staged until it is back");
    assert!(!manual.goes_live_by_itself(true), "the menu's entry opens the modal");
}

/// Row 142: a gamescope node asks "Screen or gamescope" first (the bar's main button `auto` and the menu entry alike);
/// without one a Share click goes straight to the portal, as before.
#[test]
fn a_gamescope_node_asks_first_and_none_goes_to_the_portal() {
    let room = RoomHandle(3);
    for auto in [true, false] {
        use simple_screensharing_client::capture::gamescope::{Kind, Node};
        assert_eq!(share_after_probe(room, auto, vec![]), ProbeOutcome::Stage(room, auto));
        let nodes = vec![Node { kind: Kind::Gamescope, name: "gamescope-ritz".into(), serial: None, detail: None, camera: None }, Node { kind: Kind::ObsCamera, name: "OBS Virtual Camera".into(), serial: None, detail: None, camera: None }];
        assert_eq!(share_after_probe(room, auto, nodes.clone()), ProbeOutcome::Ask(Modal::SharePick { room, auto, nodes }));
    }
}

#[tokio::test]
async fn auto_watch_setting_is_on_by_default_and_persists() {
    let _home = isolated_home();
    let mut app = app_with_rooms(&[]);
    let ctx = ctx();
    assert!(app.shell.auto_watch, "on by default");
    app.apply(&ctx, UiAction::SetAutoWatch(false));
    assert!(!app.shell.auto_watch);
    assert!(!simple_screensharing_client::rooms::AppSettings::load().auto_watch, "saved to settings.toml");
}

/// Row 182: which viewport draws the open modal.
#[test]
fn modal_host_follows_the_opening_window() {
    use egui::ViewportId as V;
    let win = V::from_hash_of("w");
    let other = V::from_hash_of("o");
    // No modal, no host.
    assert_eq!(super::modal_host(false, Some(win), win, &[win]), None);
    // A fresh modal goes to the window that last got input, else the main window.
    assert_eq!(super::modal_host(true, None, win, &[win]), Some(win));
    assert_eq!(super::modal_host(true, None, V::ROOT, &[win]), Some(V::ROOT));
    assert_eq!(super::modal_host(true, None, other, &[win]), Some(V::ROOT));
    // It stays where it is while input moves elsewhere; a closed window hands it back to the main window.
    assert_eq!(super::modal_host(true, Some(win), V::ROOT, &[win]), Some(win));
    assert_eq!(super::modal_host(true, Some(V::ROOT), win, &[win]), Some(V::ROOT));
    assert_eq!(super::modal_host(true, Some(win), V::ROOT, &[]), Some(V::ROOT));
}

/// Row 183: which viewport paints a toast.
#[test]
fn toast_host_is_the_raising_window_while_it_lives() {
    use egui::ViewportId as V;
    let win = V::from_hash_of("w");
    assert_eq!(super::toast_host(win, &[win]), win);
    assert_eq!(super::toast_host(V::ROOT, &[win]), V::ROOT);
    // A window that closed hands its toast to the main window.
    assert_eq!(super::toast_host(win, &[]), V::ROOT);
}

/// Row 185: a toast follows a stage window only when it took input within 2 s.
#[test]
fn toast_origin_needs_recent_stage_input() {
    use egui::ViewportId as V;
    let win = V::from_hash_of("w");
    assert_eq!(super::toast_origin(win, 10.0, 11.5), win);
    assert_eq!(super::toast_origin(win, 10.0, 12.5), V::ROOT);
    assert_eq!(super::toast_origin(V::ROOT, 10.0, 10.5), V::ROOT);
}
