//! Local TOML-backed storage of saved rooms ("lounges").
//!
//! Stores each saved room as the whole pasted `server|room-id|key` join
//! string plus a friendly name, rather than splitting it back into fields —
//! that matches the single-paste-field join UX (`ui/modals.rs`) and avoids a
//! second place that needs to agree on the join-string encoding
//! (see `net.rs` module docs for the encoding itself).
//!
//! # Identity: one saved room per room, not per name
//!
//! A saved room's identity is [`room_identity`] of its join string: server +
//! room id + key, *without* the optional 4th cert-hash field. Every lookup in
//! [`RoomStore`] (`upsert`, `get`, `name_for`, `rename`, `remove`,
//! `set_auto_connect`) goes through it, so any spelling of the same room
//! reaches the same single entry.
//!
//! `Why` not the name: names are local nicknames the user can pick freely, so
//! keying by name let "MovieNight" and "Films" both point at one room (two
//! entries, both shown connected, one leave dropping both, forget removing only
//! one). `Why` not the whole string: the relay's cert hash rotates, and a
//! rotated cert must update the existing entry, not create a second one.
//!
//! # The UI's `RoomKey`
//!
//! The UI (`ui/mod.rs`) identifies a saved room by `RoomKey = SavedRoom::
//! join_string` and also *connects* with that key, so the key has to stay a
//! full, connectable join string (an identity string has no cert hash and
//! would connect unpinned). Guarantee: an `upsert` that only changes the
//! *name*, or re-saves the identical string, never changes the entry's
//! `join_string`, so its `RoomKey` is stable. The stored string is replaced
//! only by a *different spelling* of the same room (typically a fresh cert
//! hash), because the newest link is the one that connects; that is the only
//! event that changes a `RoomKey`. Use [`RoomStore::same_room`] to compare a
//! live session's join string against a key across such a change.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::capture::{QualityLevel, TuneMode, VideoCodec};
use crate::presets::EncoderPreset;
use crate::net::{format_join_string, parse_join_string};

/// The identity of the room a join string points at: `server|room-id|key`
/// with the optional cert-hash field dropped and the room id / key re-encoded
/// canonically. Two join strings name the same room iff their identities are
/// equal.
///
/// A string that doesn't parse (hand-edited or legacy `rooms.toml` entry) falls
/// back to its first three `|`-separated fields, trimmed, so it still has a
/// stable identity and can be forgotten/renamed instead of being stuck.
pub fn room_identity(join_string: &str) -> String {
    let s = join_string.trim();
    match parse_join_string(s) {
        Ok(p) => format_join_string(&p.server, &p.room_id, &p.room_key),
        Err(_) => s.splitn(4, '|').take(3).collect::<Vec<_>>().join("|"),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedRoom {
    pub name: String,
    /// The full `server|room-id|key` join string (see `net.rs`).
    pub join_string: String,
    /// When `true`, this room is joined automatically at app startup (see
    /// `main.rs`'s `.setup()`) — a deliberate, per-room, user-set preference,
    /// independent of whether the room happened to be connected when the app
    /// last closed. `#[serde(default)]` so existing `rooms.toml` files
    /// written before this field existed still parse (they all mean "not
    /// auto-connected" under the old behavior).
    #[serde(default)]
    pub auto_connect: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoomStore {
    #[serde(default)]
    pub rooms: Vec<SavedRoom>,
}

/// The directory the app's config files live under: `$SSS_CONFIG_HOME` when
/// set, else the platform's config dir (`dirs::config_dir()`).
///
/// Why an own variable: `dirs` honours `XDG_CONFIG_HOME` on Linux but asks the
/// shell for the Roaming AppData folder on Windows, where no environment
/// variable steers it. Scratch runs and the unit tests need to redirect the
/// config (they must never touch a real user's saved rooms), so they set this.
pub fn config_base_dir() -> Option<PathBuf> {
    match std::env::var_os("SSS_CONFIG_HOME") {
        Some(dir) if !dir.is_empty() => Some(PathBuf::from(dir)),
        _ => dirs::config_dir(),
    }
}

impl RoomStore {
    /// `$XDG_CONFIG_HOME/simple-screensharing/rooms.toml` (or the platform
    /// equivalent via the `dirs` crate), falling back to a relative path if
    /// no config directory can be determined.
    pub fn config_path() -> PathBuf {
        match config_base_dir() {
            Some(dir) => dir.join("simple-screensharing").join("rooms.toml"),
            None => PathBuf::from("simple-screensharing-rooms.toml"),
        }
    }

    /// Load the saved-rooms file, or return an empty store if it doesn't
    /// exist yet (first run). Parse errors are surfaced, not silently
    /// swallowed, since silently discarding a corrupt file would lose the
    /// user's saved rooms without telling them.
    pub fn load() -> Result<Self> {
        let path = Self::config_path();
        if !path.exists() {
            return Ok(Self::default());
        }
        let contents = fs::read_to_string(&path)
            .with_context(|| format!("failed to read saved rooms from {}", path.display()))?;
        let mut store: Self = toml::from_str(&contents)
            .with_context(|| format!("failed to parse saved rooms file at {}", path.display()))?;
        // Migration: a file written while the store was keyed by name may hold
        // several entries for one room. Merge them and write the cleaned file
        // back right away (best effort: a failed write-back is not an error,
        // the next normal `save` rewrites the file anyway).
        if store.merge_duplicates() {
            let _ = store.save();
        }
        Ok(store)
    }

    /// Merge entries that share an identity ([`room_identity`]) into one.
    /// Returns whether anything was merged.
    ///
    /// Rule, per group of duplicates: the merged entry keeps the **first**
    /// entry's position (stable sidebar order); its **name** is the *last*
    /// non-blank name in the group; its **join string** is the last entry's
    /// (newest form, e.g. freshest cert hash); `auto_connect` is the OR of all.
    ///
    /// `Why` last-wins: the file has no timestamps, so file order is the only
    /// recency signal. The old name-keyed store appended an entry on every new
    /// name (a join under a new name, and a rename = remove + upsert), so a
    /// later entry is the more recently typed or renamed one, which is exactly
    /// the "typed name wins" rule `upsert` applies from now on.
    pub fn merge_duplicates(&mut self) -> bool {
        let mut merged: Vec<(String, SavedRoom)> = Vec::with_capacity(self.rooms.len());
        let mut changed = false;
        for room in std::mem::take(&mut self.rooms) {
            let id = room_identity(&room.join_string);
            if let Some((_, kept)) = merged.iter_mut().find(|(k, _)| *k == id) {
                if !room.name.trim().is_empty() {
                    kept.name = room.name;
                }
                kept.join_string = room.join_string;
                kept.auto_connect |= room.auto_connect;
                changed = true;
            } else {
                merged.push((id, room));
            }
        }
        self.rooms = merged.into_iter().map(|(_, r)| r).collect();
        changed
    }

    fn position(&self, join_string: &str) -> Option<usize> {
        let id = room_identity(join_string);
        self.rooms.iter().position(|r| room_identity(&r.join_string) == id)
    }

    /// Whether two join strings name the same room (equal [`room_identity`]).
    pub fn same_room(a: &str, b: &str) -> bool {
        room_identity(a) == room_identity(b)
    }

    /// The saved entry for the room `join_string` names, whichever spelling
    /// (with or without cert hash) it is given in.
    pub fn get(&self, join_string: &str) -> Option<&SavedRoom> {
        self.position(join_string).map(|i| &self.rooms[i])
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create config directory {}", parent.display()))?;
        }
        let contents = toml::to_string_pretty(self).context("failed to serialize saved rooms")?;
        fs::write(&path, contents)
            .with_context(|| format!("failed to write saved rooms to {}", path.display()))
    }

    /// Save a room, keyed by identity. If the room is already saved: its name
    /// becomes `name` when that is non-blank (the typed name wins; a blank
    /// name keeps the old one) and its stored join string becomes
    /// `join_string` (the newest form, e.g. with a fresh cert hash);
    /// `auto_connect` is untouched. Otherwise a new entry is appended.
    pub fn upsert(&mut self, name: String, join_string: String) {
        let name = name.trim().to_string();
        let join_string = join_string.trim().to_string();
        match self.position(&join_string) {
            Some(i) => {
                let existing = &mut self.rooms[i];
                if !name.is_empty() {
                    existing.name = name;
                }
                existing.join_string = join_string;
            }
            None => self.rooms.push(SavedRoom { name, join_string, auto_connect: false }),
        }
    }

    /// Set the name of the one saved entry for this room. No-op if the room
    /// isn't saved or `name` is blank.
    pub fn rename(&mut self, join_string: &str, name: &str) {
        let name = name.trim();
        if !name.is_empty()
            && let Some(i) = self.position(join_string)
        {
            self.rooms[i].name = name.to_string();
        }
    }

    /// Remove the one saved entry for the room `join_string` names (any
    /// spelling). No-op if it isn't saved.
    pub fn remove(&mut self, join_string: &str) {
        if let Some(i) = self.position(join_string) {
            self.rooms.remove(i);
        }
    }

    /// Flip the `auto_connect` flag on the one saved entry for this room.
    /// No-op (not an error) if the room isn't saved — mirrors
    /// `name_for`'s "no entry" case rather than surfacing a lookup failure,
    /// since the frontend only ever offers this checkbox on a row it already
    /// knows is saved.
    pub fn set_auto_connect(&mut self, join_string: &str, value: bool) {
        if let Some(i) = self.position(join_string) {
            self.rooms[i].auto_connect = value;
        }
    }

    /// The saved name for a join string, if this room is saved under a
    /// non-blank name.
    ///
    /// `Why:` the sidebar's ROOMS section renders `room_store ⟕ rooms` — every
    /// saved room shows, and the ones with a live session get connected
    /// styling — so it needs to join the two collections on something both
    /// sides have. The join string (compared by [`room_identity`], so a
    /// rotated cert hash still matches) is that key: it's the only thing a
    /// `SavedRoom` and a live session provably agree on (a `RoomHandle` is
    /// per-session and a saved room has none; the relay-assigned `ConnId` is
    /// per-connection and a *saved* room has none either). Name is not usable
    /// as the key in the other direction — the same room can be saved under
    /// any name the user likes — so the lookup only ever goes join-string →
    /// name, never the reverse.
    pub fn name_for(&self, join_string: &str) -> Option<&str> {
        self.get(join_string).map(|r| r.name.as_str()).filter(|n| !n.is_empty())
    }
}

/// Which `wgpu::PresentMode` the eframe/wgpu render surface is configured
/// with. See `superdoc/features/presentation-modes.md` for the full
/// rationale, including the runtime-vs-restart constraint this settings
/// value has to work around.
///
/// Its own small enum rather than storing `wgpu::PresentMode` directly:
/// keeps this module's persisted TOML schema stable even across a future
/// `wgpu` upgrade that renames/reorders its variants, and avoids needing
/// `wgpu`'s `serde` feature for three values.
///
/// Limited to three user-facing choices (`AutoVsync`/`Immediate`/`Mailbox`)
/// rather than exposing every `wgpu::PresentMode` variant. Only `AutoVsync`
/// falls back on its own: wgpu 27 rejects an explicit `Immediate`/`Mailbox`
/// that the surface doesn't list (`UnsupportedPresentMode`, fatal at surface
/// configure), so the binary checks the surface's capabilities before eframe
/// configures it and relaunches with `AutoVsync` when the mode is missing
/// (see `main.rs`'s `wgpu_configuration`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PresentationMode {
    /// Vsync-locked to the display refresh rate (Fifo), no tearing —
    /// egui-wgpu's own default. Was this app's default until 2026-10-14.
    AutoVsync,
    /// No vsync ceiling: submits frames as soon as they're ready, may tear.
    Immediate,
    /// No vsync ceiling, no tearing: swaps into a single-slot buffer instead
    /// of waiting for the next vblank rather than queuing several frames.
    ///
    /// The default on Windows (on Linux Vsync is, since frame generation needs it, see [`PresentationMode::default`]).
    /// `Why:` eframe presents its viewports serially on one
    /// thread, and with Fifo every present blocks until that window's own
    /// vblank. With a pop-out window open and a stream faster than the
    /// monitor refresh, the windows starve each other: measured on a 120 Hz
    /// monitor with a 240 fps stream, the main window fell to 69 fps. Mailbox
    /// never blocks on vblank and held 240 fps in both windows, and unlike
    /// Immediate it does not tear. Still applied only at launch (restart to
    /// apply, see `superdoc/features/presentation-modes.md`). Only affects
    /// settings files without a stored mode: every save writes the whole
    /// `AppSettings`, so an existing user's stored `AutoVsync` is kept.
    Mailbox,
}

impl Default for PresentationMode {
    /// Linux: Vsync, because frame generation (Linux only) needs a vsync-locked paint loop. Elsewhere: Mailbox.
    /// See `superdoc/features/presentation-modes.md` "Vsync again on Linux".
    fn default() -> Self {
        if cfg!(target_os = "linux") { Self::AutoVsync } else { Self::Mailbox }
    }
}

impl PresentationMode {
    pub const ALL: [PresentationMode; 3] = [Self::AutoVsync, Self::Immediate, Self::Mailbox];

    /// Human-readable label for the presentation-mode dropdown.
    pub fn label(self) -> &'static str {
        match self {
            Self::AutoVsync => "Vsync",
            Self::Immediate => "Immediate (no vsync)",
            Self::Mailbox => "Mailbox (no vsync, no tearing)",
        }
    }

    /// The actual `wgpu::PresentMode` to configure the render surface with.
    /// `Immediate`/`Mailbox` aren't guaranteed on every backend and wgpu does
    /// **not** fall back for them (only the `Auto*` modes fall back), so the
    /// caller must check the surface's `present_modes` first — `main.rs`
    /// does, and relaunches with `AutoVsync` when the mode is missing.
    pub fn to_wgpu(self) -> wgpu::PresentMode {
        match self {
            Self::AutoVsync => wgpu::PresentMode::AutoVsync,
            Self::Immediate => wgpu::PresentMode::Immediate,
            Self::Mailbox => wgpu::PresentMode::Mailbox,
        }
    }
}

/// How the Stream Control tab decides each outgoing destination's bitrate.
/// The two modes the plan doc names (`superdoc/brainstorm/
/// ui-redesign-multiroom-streaming.md`, round-2 Q6).
///
/// `Why` these are two modes rather than one number with a checkbox: they
/// answer different questions. "Per-Stream Maximum" answers *how good should
/// this one stream be* (the user sets each destination's rate by hand, and
/// starting another stream doesn't change any existing one). "Absolute
/// Maximum" answers *how much of my uplink may this app ever use in total*
/// — one per-client aggregate across every destination in every room, so
/// starting another stream anywhere shrinks every other destination's share.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum BandwidthMode {
    /// The user sets a bitrate per destination; nothing is shared or
    /// re-divided. Default: it is the behaviour that surprises nobody, and
    /// it's what a user who never opens the bandwidth card gets.
    #[default]
    PerStream,
    /// The user sets one total; `bandwidth::allocate` divides it across every
    /// active destination by `width*height*fps` weight.
    Absolute,
}

/// Minimal app-wide settings: UI language, the render presentation mode, and
/// the Stream Control bandwidth preferences. Kept in its own small TOML file
/// alongside `rooms.toml` rather than folded into `RoomStore` — none of it is
/// a saved room, and this keeps each file's schema focused.
///
/// Preferences only, never session state: no active stream, watch, room
/// connection or per-destination manual bitrate is persisted (plan doc,
/// round-1 Q9 — every launch starts fresh).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default = "AppSettings::default_language")]
    pub language: String,
    /// Read once at startup and passed into `NativeOptions.wgpu_options` in
    /// `main.rs` — changing it takes effect on the next launch, not live.
    /// See `superdoc/features/presentation-modes.md`.
    #[serde(default)]
    pub presentation_mode: PresentationMode,
    /// The one-time switch to Vsync (Linux, frame generation) has been done: set by [`AppSettings::migrate_presentation`]
    /// (or from the start on a fresh install, [`AppSettings::default`]). A file without the key is an older one that
    /// has not had it yet. Never cleared, so the user's later choice is never touched again.
    #[serde(default)]
    pub presentation_default_applied: bool,
    /// Which bandwidth mode the Stream Control tab is in.
    #[serde(default)]
    pub bandwidth_mode: BandwidthMode,
    /// Absolute-Maximum mode's single per-client total, in kbit/s.
    ///
    /// `Why` this is stored independently of any per-destination rate, and
    /// why both survive a mode switch: the two modes' numbers mean different
    /// things (a total vs. one stream's rate), so folding them into one field
    /// would silently destroy whichever the user isn't currently looking at.
    /// Toggling modes back and forth must be lossless.
    #[serde(default = "AppSettings::default_absolute_total_kbps")]
    pub absolute_total_kbps: u32,
    /// Absolute-Maximum mode's guaranteed floor *per destination*, in kbit/s
    /// (plan doc, round-2 Q7: "full guaranteed floor per destination").
    /// Feeds `bandwidth::DestSpec::floor_kbps`; when the floors don't all fit
    /// the total, `allocate` overshoots and reports it rather than starving
    /// anyone (round-1 Q8).
    #[serde(default = "AppSettings::default_destination_floor_kbps")]
    pub destination_floor_kbps: u32,
    /// Ceiling on the View tab's jitter buffer, in milliseconds (plan doc:
    /// user-configurable instead of the buffer's earlier hardcoded 2000ms).
    /// The buffer itself still grows only as far as live jitter demands —
    /// this just caps how far it's allowed to grow.
    #[serde(default = "AppSettings::default_max_jitter_buffer_ms")]
    pub max_jitter_buffer_ms: u32,
    /// Settings > Playback > "Automatically watch new streams": a stream that appears in a joined room after
    /// you are there is watched at once. On by default (user request 2026-11-11).
    #[serde(default = "AppSettings::default_auto_watch")]
    pub auto_watch: bool,
    /// Settings > Interface > "Window sharing": the share picker also offers single windows (user request
    /// 2026-12-12). Off by default; read at the start of each share (`capture::portal_source_types`).
    #[serde(default)]
    pub offer_window_sharing: bool,
    /// Settings > Interface > "Updates" (Windows build only, row 252): look for a newer build once at start. On by
    /// default; the Linux build never reads it.
    #[serde(default = "AppSettings::default_auto_watch")]
    pub check_for_updates: bool,
    /// Ceiling, as a percent of wall-clock time, on how much faster than
    /// live the View tab's jitter buffer is allowed to play back queued
    /// video while shrinking back down after a jitter spike
    /// (`tile-video.js`'s `updateAppliedBuffer`) — e.g. 5 means "at most 5%
    /// faster than real time" while catching up. Project owner, verbatim:
    /// "It should run at max 5%-10% faster... to basically catch up to live
    /// again." The dynamic shrink itself is always on; this only bounds how
    /// aggressively it's allowed to speed up.
    #[serde(default = "AppSettings::default_catch_up_speed_percent")]
    pub catch_up_speed_percent: u32,
    /// The "START A STREAM" form's last-used values (`stream-control.js`'s
    /// `renderStartStreamCard`) — framerate, bitrate, and the three
    /// testing-oriented encoder tuning knobs, saved on every change so the
    /// form pre-fills with what was last used instead of resetting to
    /// hardcoded defaults on each launch (see `superdoc/features/stream/encoder-tuning.md`
    /// "Start-stream defaults").
    ///
    /// `Why its own nested struct rather than five flat fields:` every field
    /// here is set together by `session::save_start_stream_defaults`
    /// whenever the form changes, unlike the
    /// bandwidth/jitter fields above which are each their own independent
    /// setting with its own save call — grouping them mirrors that they are
    /// one cohesive "form state", the same way `edit_destination` already
    /// takes the destination edit panel's fields as one bundle rather than
    /// five separate commands.
    #[serde(default)]
    pub start_stream_defaults: StartStreamDefaults,
    /// The global display name shown to everyone in every room this client
    /// joins or creates (Settings tab). Replaces what used to be a per-join
    /// "Display name" field on the Join/Create dialogs. Why: the
    /// wire protocol has no concept of changing a display name after joining
    /// a given room anyway (`net.rs`/`protocol.rs` send it once, at connect),
    /// so "one name, set once" is just this client choosing not to re-ask
    /// for something it would use identically every time regardless.
    ///
    /// Empty string means "not set yet" — `AppState::default()` falls back to
    /// `whoami_fallback()` in that case, same as before this setting existed.
    #[serde(default)]
    pub display_name: String,
    /// Settings > Diagnostics > "Send diagnostics to the relay" (task #110): while on, the
    /// client uploads its recent log lines to the relay of every room it is connected to
    /// (`diag_upload.rs`). Opt-in: off unless the user ticks it.
    #[serde(default)]
    pub send_diagnostics: bool,
    /// Settings > Audio boost (task #114): the multiplier applied to the audio this client
    /// *shares*, before it is encoded (`audio::build_pipeline`'s `volume` + limiter). 1.0 = no
    /// change; range `audio_gain::MIN_GAIN..=MAX_GAIN` (50-200 %, #119; a larger value on disk is
    /// clamped to 2.0 when read). A float so the file reads `audio_gain = 1.5`;
    /// `AppSettings::audio_gain()` clamps whatever is on disk.
    #[serde(default = "AppSettings::default_audio_gain")]
    pub audio_gain: f64,
    /// Settings > Playback > "Level loudness" (task #119): the viewer-side automatic loudness
    /// levelling of watched audio (`leveller.rs`). On by default; an old settings file without the
    /// key gets it on.
    #[serde(default = "AppSettings::default_level_loudness")]
    pub level_loudness: bool,
    /// The viewer's remembered frame-generation choice: switched on by hand = streams watched later start with it; switched off by
    /// hand = they do not. Off by default; an old file without the key gets off. Linux only, ignored elsewhere
    /// (`session/frame_generation.rs`).
    #[serde(default)]
    pub frame_generation: bool,
    /// Settings > Sounds > Volume (task I9): how loud the notification sounds are, percent 0-100 (0 = silent),
    /// separate from every stream's volume. A file from before the setting gets 50; a larger value is read as 100.
    #[serde(default = "AppSettings::default_sound_volume")]
    pub sound_volume: u32,
    /// Settings > Profile: the emoji shown as this person's avatar instead of their initial, one of
    /// `widgets::EMOJI` or any other emoji the embedded font draws as one glyph ("" = none; a value that does not draw shows the initial). Sent to every room's relay
    /// (spec §9.2). An old settings file without the key gets none.
    #[serde(default)]
    pub emoji: String,
    /// Audio settings > Desktop audio > Exclude (task I7): texts matched against source names, ignoring
    /// case. A source whose name contains one stays out of desktop audio and off every source list.
    /// A file from before the setting gets Discord and TeamSpeak (voice chat must not end up in a
    /// share); an empty list that was saved stays empty, so the user can remove both.
    #[serde(default = "AppSettings::default_audio_exclusions")]
    pub audio_exclusions: Vec<String>,
    /// The webcam menu's choices (task I8). A file from before the setting gets the defaults.
    #[serde(default)]
    pub webcam: WebcamSettings,
    /// The Layout menu's choices (2026-11-04, #131). A file from before the setting gets the defaults.
    #[serde(default)]
    pub stage: StagePrefs,
}

/// A stage layout (the Layout menu's three choices). Lives here so [`StagePrefs`] can save it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StageLayout {
    #[default]
    Split,
    Crop,
    Floating,
}

/// Which way the Split / Crop grid runs (the Layout menu's "Direction"): Auto picks the shape from the tile count and
/// the arena (`ui::stage::geom::grid_counts`), Horizontal puts every stream in one row, Vertical in one column.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GridDirection {
    #[default]
    Auto,
    Horizontal,
    Vertical,
}

/// One stage's saved choices ([`StagePrefs::views`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewPrefs {
    #[serde(default)]
    pub layout: StageLayout,
    /// The Split / Crop grid's direction; Auto by default (a file from before the choice gets Auto).
    #[serde(default)]
    pub direction: GridDirection,
    /// "Webcam in picture"; on by default.
    #[serde(default = "ViewPrefs::default_pip")]
    pub pip: bool,
}

impl ViewPrefs {
    fn default_pip() -> bool {
        true
    }
}

impl Default for ViewPrefs {
    fn default() -> Self {
        Self { layout: StageLayout::default(), direction: GridDirection::default(), pip: true }
    }
}

/// What the Layout menu remembers ([`AppSettings::stage`]). The three switches are global; layout, grid direction and webcam in
/// picture are per stage: `views` maps `"watched"` (the Watched view) or a room's `room_identity` to its choices,
/// and holds only stages that differ from the defaults (Split, Auto direction, webcam in picture on). Sizes, positions and order
/// are not saved.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagePrefs {
    #[serde(default)]
    pub hide_own: bool,
    #[serde(default)]
    pub always_names: bool,
    #[serde(default)]
    pub show_stats: bool,
    /// "Hide when unfocused" unchecked: the own live preview keeps running while the window is unfocused.
    /// Stored inverted so a missing key (an older file) and a fresh install keep the default, hiding.
    #[serde(default)]
    pub preview_unfocused: bool,
    #[serde(default)]
    pub views: std::collections::BTreeMap<String, ViewPrefs>,
}

/// The `StagePrefs::views` key of the Watched view.
pub const WATCHED_KEY: &str = "watched";

/// What the webcam menu remembers (task I8, [`AppSettings::webcam`]): which camera, which of its modes, and how it
/// is compressed. The encoder's tune and keyframe interval are fixed (`capture::EncodeChoice::webcam`), so they
/// are not here. The camera is its name and the mode its `capture::webcam::Mode::key`, both as strings, so a
/// camera that is not plugged in (or a mode it no longer offers) just falls back to the first camera and its
/// default mode (`capture::webcam::resolve`) without losing the saved values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebcamSettings {
    /// The camera's name; "" = the first one.
    #[serde(default)]
    pub camera: String,
    /// The mode as `MJPG 1280x720@30`; "" = the camera's default.
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub codec: VideoCodec,
    #[serde(default = "WebcamSettings::default_bitrate_kbps")]
    pub bitrate_kbps: u32,
}

impl WebcamSettings {
    fn default_bitrate_kbps() -> u32 {
        crate::capture::webcam::DEFAULT_BITRATE_KBPS
    }
}

impl Default for WebcamSettings {
    fn default() -> Self {
        Self { camera: String::new(), mode: String::new(), codec: VideoCodec::default(), bitrate_kbps: Self::default_bitrate_kbps() }
    }
}

/// See [`AppSettings::start_stream_defaults`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct StartStreamDefaults {
    #[serde(default = "StartStreamDefaults::default_framerate")]
    pub framerate: u32,
    #[serde(default = "StartStreamDefaults::default_bitrate_kbps")]
    pub bitrate_kbps: u32,
    /// Not shown any more (the presets set it, `presets.rs`); kept so an old file's value loads.
    #[serde(default)]
    pub tune: TuneMode,
    /// A stored `balanced` (the retired middle level) loads as `quality` (`QualityLevel`'s serde alias);
    /// a file without the key gets the Quality preset's.
    #[serde(default = "StartStreamDefaults::default_quality_level")]
    pub quality_level: QualityLevel,
    /// Keyframe interval in ms, saved since 2026-11-04 (it used to reset on every start).
    /// A file that predates it gets the Quality preset's, `DEFAULT_GOP_MILLIS`.
    #[serde(default = "StartStreamDefaults::default_gop_millis")]
    pub gop_millis: u32,
    /// `#[serde(default)]` (-> `VideoCodec::H264`) is load-bearing here:
    /// every existing user's on-disk `settings.toml` predates this field, so
    /// it must deserialize to exactly the behavior they already had rather
    /// than fail to load — see `VideoCodec`'s own `#[default]` doc comment.
    #[serde(default)]
    pub codec: VideoCodec,
    /// The resolution tier of a share, saved like the other stream settings: a target height in pixels
    /// (`capture::destination::RESOLUTION_TIERS`: 1440, 1080, 720) or 0 = Native, the source's own size.
    /// A file that predates the field gets Native. *Why a height and not a percentage:* the user picks
    /// "720p", and 720p means the same on every screen (`capture::destination::size_for_tier`).
    #[serde(default)]
    pub resolution_height: u32,
    /// "Offer motion data" (frame generation for viewers on Linux), saved like the other stream settings so the next
    /// share starts with it as it was left. A file that predates it gets off. It is not part of a preset.
    #[serde(default)]
    pub offer_motion: bool,
}

impl StartStreamDefaults {
    /// `self` with a hand-edited `resolution_height` that is neither Native (0) nor one of
    /// `capture::destination::RESOLUTION_TIERS` reset to Native, so a file saying 900 cannot start a 900p stream.
    pub fn sanitized(mut self) -> Self {
        self.resolution_height = crate::capture::destination::clamp_tier(self.resolution_height);
        self
    }

    fn default_framerate() -> u32 {
        crate::session::DEFAULT_FRAMERATE
    }

    fn default_bitrate_kbps() -> u32 {
        crate::session::DEFAULT_BITRATE_KBPS
    }

    fn default_quality_level() -> QualityLevel {
        EncoderPreset::Quality.tuning().quality_level
    }

    fn default_gop_millis() -> u32 {
        EncoderPreset::Quality.tuning().gop_millis
    }
}

impl Default for StartStreamDefaults {
    /// The Quality preset's encoder fields at the default frame rate and bitrate.
    fn default() -> Self {
        let t = EncoderPreset::Quality.tuning();
        Self {
            framerate: Self::default_framerate(),
            bitrate_kbps: Self::default_bitrate_kbps(),
            tune: t.tune,
            quality_level: t.quality_level,
            gop_millis: t.gop_millis,
            codec: VideoCodec::default(),
            resolution_height: 0,
            offer_motion: false,
        }
    }
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            language: Self::default_language(),
            presentation_mode: PresentationMode::default(),
            // A fresh install starts on the new default: nothing to migrate.
            presentation_default_applied: true,
            bandwidth_mode: BandwidthMode::default(),
            absolute_total_kbps: Self::default_absolute_total_kbps(),
            destination_floor_kbps: Self::default_destination_floor_kbps(),
            max_jitter_buffer_ms: Self::default_max_jitter_buffer_ms(),
            auto_watch: true,
            offer_window_sharing: false,
            check_for_updates: true,
            catch_up_speed_percent: Self::default_catch_up_speed_percent(),
            start_stream_defaults: StartStreamDefaults::default(),
            display_name: String::new(),
            send_diagnostics: false,
            audio_gain: Self::default_audio_gain(),
            level_loudness: true,
            frame_generation: false,
            sound_volume: Self::default_sound_volume(),
            emoji: String::new(),
            audio_exclusions: Self::default_audio_exclusions(),
            webcam: WebcamSettings::default(),
            stage: StagePrefs::default(),
        }
    }
}

impl AppSettings {
    fn default_auto_watch() -> bool {
        true
    }

    fn default_level_loudness() -> bool {
        true
    }

    fn default_sound_volume() -> u32 {
        crate::sounds::DEFAULT_VOLUME
    }

    /// Voice chat that must not end up in a share by default.
    pub fn default_audio_exclusions() -> Vec<String> {
        vec!["Discord".to_string(), "TeamSpeak".to_string()]
    }

    fn default_audio_gain() -> f64 {
        crate::audio_gain::DEFAULT_GAIN
    }

    /// The stored boost, clamped (a hand-edited file may hold anything, `NaN` included).
    pub fn audio_gain(&self) -> f64 {
        crate::audio_gain::clamp_gain(self.audio_gain)
    }

    fn default_language() -> String {
        "en".to_string()
    }

    /// 20 Mbit/s: comfortably above a single good 1080p stream's ~8 Mbit/s
    /// default (so switching to Absolute mode with one stream running doesn't
    /// immediately throttle it) and comfortably below the project's 40 Mbit/s
    /// per-stream ceiling, so the mode has visible room to divide.
    fn default_absolute_total_kbps() -> u32 {
        20_000
    }

    /// 500 kbit/s: low enough that a handful of destinations can all be
    /// guaranteed their floor out of a modest total without overshooting, high
    /// enough that a destination clamped to it is still watchable rather than
    /// a slideshow.
    fn default_destination_floor_kbps() -> u32 {
        500
    }

    /// 2000ms: the jitter buffer's original hardcoded ceiling, kept as the
    /// default so this setting's introduction is a no-op for anyone who
    /// never touches it.
    fn default_max_jitter_buffer_ms() -> u32 {
        2000
    }

    /// Clamp range for `max_jitter_buffer_ms`: 0 (buffer effectively
    /// disabled) to 5000ms (well above any jitter this app is expected to
    /// smooth; a higher ceiling just adds playout latency for no benefit).
    pub fn clamp_max_jitter_buffer_ms(ms: u32) -> u32 {
        ms.clamp(0, 5000)
    }

    /// 5%: the conservative end of the owner's requested 5-10% range, kept
    /// as the default so the catch-up speedup starts subtle (barely
    /// perceptible) rather than aggressive — the user can dial it up to
    /// 10% from Settings if they want faster recovery after a jitter spike.
    fn default_catch_up_speed_percent() -> u32 {
        5
    }

    /// Clamp range for `catch_up_speed_percent`: 5 to 10, matching the
    /// range the project owner asked for explicitly ("max 5%-10% faster").
    pub fn clamp_catch_up_speed_percent(percent: u32) -> u32 {
        percent.clamp(5, 10)
    }

    /// `$XDG_CONFIG_HOME/simple-screensharing/settings.toml` (or the
    /// platform equivalent), mirroring `RoomStore::config_path`.
    pub fn config_path() -> PathBuf {
        match config_base_dir() {
            Some(dir) => dir.join("simple-screensharing").join("settings.toml"),
            None => PathBuf::from("simple-screensharing-settings.toml"),
        }
    }

    /// Load the settings file, or return defaults if it doesn't exist yet or
    /// fails to parse — a missing/corrupt language preference shouldn't
    /// block the app from starting, unlike saved rooms.
    pub fn load() -> Self {
        let path = Self::config_path();
        let Ok(contents) = fs::read_to_string(&path) else {
            return Self::default();
        };
        toml::from_str(&contents).unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create config directory {}", parent.display()))?;
        }
        let contents = toml::to_string_pretty(self).context("failed to serialize app settings")?;
        fs::write(&path, contents).with_context(|| format!("failed to write app settings to {}", path.display()))
    }
}

/// What [`AppSettings::migrate_presentation_at`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PresentationMigration {
    /// Nothing to do: not Linux, a fresh install (no file: the defaults are already Vsync with the marker set) or already done.
    NotNeeded,
    /// The file now says Vsync with the marker set.
    Applied,
    /// The file could not be read, parsed or written (the reason). It was left exactly as it was, and the marker stays unset,
    /// so a later start tries again; no choice of the user is overridden because nothing was changed.
    Skipped(String),
}

impl AppSettings {
    /// The one-time switch to Vsync (Linux only, because frame generation needs it), run at start-up before the presentation
    /// mode is read. See [`Self::migrate_presentation_at`] and `superdoc/features/presentation-modes.md`.
    pub fn migrate_presentation() -> PresentationMigration {
        Self::migrate_presentation_at(&Self::config_path(), cfg!(target_os = "linux"))
    }

    /// [`Self::migrate_presentation`] on an explicit file (what the tests drive).
    ///
    /// A settings file that has no `presentation_default_applied = true` is from before the switch: its presentation mode
    /// becomes Vsync and the marker is written, in the same file write, so the next start finds the marker and never
    /// touches the mode again (whatever the user picked after is theirs). The file is edited as a TOML table, so every
    /// other key survives as it is, and written through a temporary file and a rename, so a failed write leaves the old
    /// file whole. A missing file is a fresh install (nothing to do: the defaults are Vsync with the marker set); a file
    /// that cannot be read or parsed is left alone (`Skipped`): rewriting it could lose what is in it.
    pub fn migrate_presentation_at(path: &Path, linux: bool) -> PresentationMigration {
        if !linux {
            return PresentationMigration::NotNeeded;
        }
        let contents = match fs::read_to_string(path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return PresentationMigration::NotNeeded,
            Err(e) => return PresentationMigration::Skipped(format!("cannot read {}: {e}", path.display())),
        };
        let mut table: toml::Table = match toml::from_str(&contents) {
            Ok(t) => t,
            Err(e) => return PresentationMigration::Skipped(format!("cannot parse {}: {e}", path.display())),
        };
        if table.get("presentation_default_applied").and_then(toml::Value::as_bool) == Some(true) {
            return PresentationMigration::NotNeeded;
        }
        table.insert("presentation_mode".into(), toml::Value::String("AutoVsync".into()));
        table.insert("presentation_default_applied".into(), toml::Value::Boolean(true));
        let out = match toml::to_string_pretty(&table) {
            Ok(o) => o,
            Err(e) => return PresentationMigration::Skipped(format!("cannot serialize settings: {e}")),
        };
        // A settings file that is a symlink (a dotfile setup) stays one: the real file is replaced, next to itself, with its
        // permissions kept.
        let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let tmp = real.with_extension("toml.tmp");
        let perms = fs::metadata(&real).map(|m| m.permissions());
        let written = fs::write(&tmp, out)
            .and_then(|()| match perms {
                Ok(p) => fs::set_permissions(&tmp, p),
                Err(_) => Ok(()),
            })
            .and_then(|()| fs::rename(&tmp, &real));
        match written {
            Ok(()) => PresentationMigration::Applied,
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                PresentationMigration::Skipped(format!("cannot write {}: {e}", path.display()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::net::format_join_string_with_hash;
    use crate::protocol::{cert_hash_of_der, encode_cert_hash};

    /// Real, parseable join strings for the same room (`id` byte picks the
    /// room), with and without a cert hash.
    fn link(server: &str, id: u8, hash: Option<&[u8]>) -> String {
        let hash = hash.map(cert_hash_of_der);
        format_join_string_with_hash(server, &[id; 16], &[0x42u8; 32], hash.as_ref())
    }

    #[test]
    fn upsert_adds_then_updates_in_place() {
        let mut store = RoomStore::default();
        store.upsert("friends".to_string(), "a|b|c".to_string());
        assert_eq!(store.rooms.len(), 1);
        // Same room, new name: still one entry.
        store.upsert("pals".to_string(), "a|b|c".to_string());
        assert_eq!(store.rooms.len(), 1);
        assert_eq!(store.rooms[0].name, "pals");
        // Different room, same name: a second entry (name is not the key).
        store.upsert("pals".to_string(), "x|y|z".to_string());
        assert_eq!(store.rooms.len(), 2);
    }

    /// The reported bug: the same link joined under two names is one entry,
    /// and the second (typed) name wins.
    #[test]
    fn same_link_under_two_names_is_one_entry_with_the_second_name() {
        let mut store = RoomStore::default();
        let js = link("relay:4433", 1, None);
        store.upsert("MovieNight".to_string(), js.clone());
        store.upsert("Films".to_string(), js.clone());
        assert_eq!(store.rooms.len(), 1);
        assert_eq!(store.rooms[0].name, "Films");
        assert_eq!(store.rooms[0].join_string, js);
        // A blank typed name keeps the existing one.
        store.upsert("  ".to_string(), js);
        assert_eq!(store.rooms[0].name, "Films");
    }

    /// A rotated relay cert (different 4th field) is the same room: one entry,
    /// stored link updated to the newest form, name and auto-connect kept.
    #[test]
    fn same_link_with_a_different_cert_hash_is_one_entry_and_updates_the_stored_link() {
        let mut store = RoomStore::default();
        let old = link("relay:4433", 1, Some(b"old cert"));
        let new = link("relay:4433", 1, Some(b"new cert"));
        assert_ne!(old, new);
        store.upsert("Movies".to_string(), old.clone());
        store.set_auto_connect(&old, true);
        store.upsert(String::new(), new.clone());
        assert_eq!(store.rooms.len(), 1);
        assert_eq!(store.rooms[0].join_string, new);
        assert_eq!(store.rooms[0].name, "Movies");
        assert!(store.rooms[0].auto_connect);
        // Hash-less and hashed spellings are the same room too.
        store.upsert(String::new(), link("relay:4433", 1, None));
        assert_eq!(store.rooms.len(), 1);
        // A different room id or server is a different room.
        store.upsert("Other".to_string(), link("relay:4433", 2, None));
        store.upsert("Elsewhere".to_string(), link("other-relay:4433", 1, None));
        assert_eq!(store.rooms.len(), 3);
    }

    /// `RoomKey` (= stored join string) stays stable across upserts that
    /// don't introduce a new spelling of the link: renames and re-saves of
    /// the identical string never move it. Only a different spelling (new
    /// cert hash) replaces it, and then it is the newest, connectable form.
    #[test]
    fn stored_join_string_is_stable_across_name_only_upserts() {
        let mut store = RoomStore::default();
        let js = link("relay:4433", 1, Some(b"cert"));
        store.upsert("A".to_string(), js.clone());
        store.upsert("B".to_string(), js.clone());
        store.rename(&js, "C");
        store.upsert(String::new(), js.clone());
        assert_eq!(store.rooms.len(), 1);
        assert_eq!(store.rooms[0].join_string, js, "the key must not move on name-only changes");
        assert_eq!(store.rooms[0].name, "C");
    }

    /// Rename, forget and auto-connect each hit exactly one entry, found by
    /// identity (so the cert-hash spelling doesn't matter), leaving the rest.
    #[test]
    fn rename_remove_and_auto_connect_affect_exactly_one_entry() {
        let mut store = RoomStore::default();
        let a = link("relay:4433", 1, Some(b"cert"));
        let a_plain = link("relay:4433", 1, None);
        let b = link("relay:4433", 2, None);
        // Two rooms that happen to carry the same name.
        store.upsert("Same".to_string(), a.clone());
        store.upsert("Same".to_string(), b.clone());
        assert_eq!(store.rooms.len(), 2);

        store.rename(&a_plain, "Renamed");
        assert_eq!(store.rooms[0].name, "Renamed");
        assert_eq!(store.rooms[1].name, "Same");

        store.set_auto_connect(&a_plain, true);
        assert!(store.rooms[0].auto_connect);
        assert!(!store.rooms[1].auto_connect);

        store.remove(&a_plain);
        assert_eq!(store.rooms.len(), 1);
        assert_eq!(store.rooms[0].join_string, b);

        // Unknown room / blank name: no-ops.
        store.rename(&a, "Ghost");
        store.rename(&b, "   ");
        store.remove(&a);
        assert_eq!(store.rooms.len(), 1);
        assert_eq!(store.rooms[0].name, "Same");
    }

    /// Duplicates already on disk collapse: first position, last non-blank
    /// name, newest join string, auto_connect OR-ed; unrelated rooms untouched.
    #[test]
    fn merge_duplicates_collapses_a_legacy_file() {
        let a_old = link("relay:4433", 1, Some(b"old"));
        let a_new = link("relay:4433", 1, Some(b"new"));
        let b = link("relay:4433", 2, None);
        let toml_str = format!(
            r#"
            [[rooms]]
            name = "MovieNight"
            join_string = "{a_old}"
            auto_connect = true

            [[rooms]]
            name = "Other"
            join_string = "{b}"

            [[rooms]]
            name = "Films"
            join_string = "{a_new}"

            [[rooms]]
            name = ""
            join_string = "{a_new}"
            "#
        );
        let mut store: RoomStore = toml::from_str(&toml_str).unwrap();
        assert!(store.merge_duplicates());
        assert_eq!(store.rooms.len(), 2);
        assert_eq!(store.rooms[0].name, "Films");
        // The last duplicate supplies the join string; a blank name never
        // replaces a real one.
        assert_eq!(store.rooms[0].join_string, a_new);
        assert!(store.rooms[0].auto_connect);
        assert_eq!(store.rooms[1].name, "Other");
        assert!(!store.rooms[1].auto_connect);
        // Idempotent.
        assert!(!store.merge_duplicates());
    }

    #[test]
    fn room_identity_drops_only_the_cert_hash() {
        let plain = link("relay:4433", 1, None);
        let hashed = link("relay:4433", 1, Some(b"cert"));
        assert!(hashed.ends_with(&encode_cert_hash(&cert_hash_of_der(b"cert"))));
        assert_eq!(room_identity(&hashed), plain);
        assert_eq!(room_identity(&format!("  {hashed}\n")), plain);
        assert_ne!(room_identity(&link("relay:4433", 2, None)), plain);
        // Unparseable strings fall back to their first three fields.
        assert_eq!(room_identity("a|b|c|d"), "a|b|c");
        assert_eq!(room_identity("a|b|c"), "a|b|c");
        assert_eq!(room_identity("garbage"), "garbage");
        assert!(RoomStore::same_room(&plain, &hashed));
    }

    /// The sidebar joins saved rooms to live sessions on the join string, so
    /// a hit must be exact and a miss must stay a miss (never fall back to a
    /// name match — see `name_for`'s docs).
    #[test]
    fn name_for_looks_up_by_join_string_only() {
        let mut store = RoomStore::default();
        store.upsert("friends".to_string(), "a|b|c".to_string());
        assert_eq!(store.name_for("a|b|c"), Some("friends"));
        assert_eq!(store.name_for("x|y|z"), None);
        assert_eq!(store.name_for("friends"), None);
    }

    #[test]
    fn toml_round_trip() {
        let mut store = RoomStore::default();
        store.upsert("friends".to_string(), "server:4433|00112233445566778899aabbccddeeff|key".to_string());
        let toml_str = toml::to_string_pretty(&store).unwrap();
        let parsed: RoomStore = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.rooms, store.rooms);
    }

    /// A freshly-`upsert`ed room defaults to not-auto-connecting — the
    /// "Auto-Connect" checkbox in the room-detail panel starts unchecked.
    #[test]
    fn upsert_defaults_auto_connect_to_false() {
        let mut store = RoomStore::default();
        store.upsert("friends".to_string(), "a|b|c".to_string());
        assert!(!store.rooms[0].auto_connect);
    }

    /// `set_auto_connect` flips the flag for the matching join string and
    /// round-trips through TOML — the persisted-preference path this
    /// task's Auto-Connect checkbox actually relies on.
    #[test]
    fn set_auto_connect_flips_the_matching_room_and_round_trips() {
        let mut store = RoomStore::default();
        store.upsert("friends".to_string(), "a|b|c".to_string());
        store.upsert("other".to_string(), "x|y|z".to_string());

        store.set_auto_connect("a|b|c", true);
        assert!(store.rooms.iter().find(|r| r.join_string == "a|b|c").unwrap().auto_connect);
        assert!(!store.rooms.iter().find(|r| r.join_string == "x|y|z").unwrap().auto_connect);

        let toml_str = toml::to_string_pretty(&store).unwrap();
        let parsed: RoomStore = toml::from_str(&toml_str).unwrap();
        assert!(parsed.rooms.iter().find(|r| r.join_string == "a|b|c").unwrap().auto_connect);

        // Unset again — also round-trips.
        store.set_auto_connect("a|b|c", false);
        assert!(!store.rooms.iter().find(|r| r.join_string == "a|b|c").unwrap().auto_connect);
    }

    /// A join string with no saved entry is a silent no-op, not a panic —
    /// mirrors `name_for`'s "miss stays a miss" contract.
    #[test]
    fn set_auto_connect_on_unknown_join_string_is_a_no_op() {
        let mut store = RoomStore::default();
        store.upsert("friends".to_string(), "a|b|c".to_string());
        store.set_auto_connect("does-not-exist", true);
        assert_eq!(store.rooms.len(), 1);
        assert!(!store.rooms[0].auto_connect);
    }

    /// A `rooms.toml` written before `auto_connect` existed (no such key in
    /// the file at all) must still parse, defaulting to `false` — the same
    /// forward-compat contract `#[serde(default)]` gives every other field
    /// in this module (see `app_settings_missing_*_defaults` below).
    #[test]
    fn legacy_toml_without_auto_connect_field_defaults_to_false() {
        let toml_str = r#"
            [[rooms]]
            name = "friends"
            join_string = "a|b|c"
        "#;
        let parsed: RoomStore = toml::from_str(toml_str).unwrap();
        assert_eq!(parsed.rooms.len(), 1);
        assert!(!parsed.rooms[0].auto_connect);
    }

    #[test]
    fn app_settings_defaults_to_english() {
        assert_eq!(AppSettings::default().language, "en");
    }

    /// Mailbox was the default from 2026-10-14 (see `PresentationMode::Mailbox`'s `Why:`: Fifo starves the main
    /// window while a pop-out shows a fast stream); on Linux Vsync is again, for frame generation.
    #[test]
    fn app_settings_default_presentation_mode_per_platform() {
        let want = if cfg!(target_os = "linux") { PresentationMode::AutoVsync } else { PresentationMode::Mailbox };
        assert_eq!(AppSettings::default().presentation_mode, want);
        assert!(AppSettings::default().presentation_default_applied, "a fresh install has nothing to migrate");
    }

    #[test]
    fn app_settings_toml_round_trip() {
        let settings = AppSettings {
            language: "de".to_string(),
            presentation_mode: PresentationMode::Mailbox,
            presentation_default_applied: true,
            bandwidth_mode: BandwidthMode::Absolute,
            absolute_total_kbps: 12_345,
            destination_floor_kbps: 750,
            max_jitter_buffer_ms: 3_500,
            auto_watch: false,
            offer_window_sharing: true,
            check_for_updates: false,
            catch_up_speed_percent: 8,
            start_stream_defaults: StartStreamDefaults::default(),
            display_name: "mo".to_string(),
            send_diagnostics: true,
            audio_gain: 1.5,
            level_loudness: false,
            frame_generation: true,
            sound_volume: 35,
            emoji: "🦊".to_string(),
            audio_exclusions: vec!["Teams".to_string()],
            webcam: WebcamSettings { camera: "C920".into(), mode: "MJPG 1280x720@30".into(), codec: VideoCodec::H265, bitrate_kbps: 1800 },
            stage: StagePrefs { show_stats: true, ..Default::default() },
        };
        let toml_str = toml::to_string_pretty(&settings).unwrap();
        let parsed: AppSettings = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.webcam, settings.webcam);
        assert_eq!(parsed.stage, settings.stage);
        assert_eq!(parsed.language, "de");
        assert_eq!(parsed.presentation_mode, PresentationMode::Mailbox);
        assert_eq!(parsed.bandwidth_mode, BandwidthMode::Absolute);
        assert_eq!(parsed.absolute_total_kbps, 12_345);
        assert_eq!(parsed.destination_floor_kbps, 750);
        assert_eq!(parsed.max_jitter_buffer_ms, 3_500);
        assert!(!parsed.auto_watch);
        assert!(parsed.offer_window_sharing);
        assert!(!AppSettings::default().offer_window_sharing);
        assert!(!parsed.check_for_updates);
        assert!(AppSettings::default().check_for_updates);
        let old: AppSettings = toml::from_str("").unwrap();
        assert!(old.check_for_updates, "a settings file from before the option checks");
        assert_eq!(parsed.catch_up_speed_percent, 8);
        assert_eq!(parsed.display_name, "mo");
        assert!(parsed.send_diagnostics);
        assert_eq!(parsed.audio_gain, 1.5);
        assert!(!parsed.level_loudness);
        assert_eq!(parsed.sound_volume, 35);
        assert_eq!(parsed.emoji, "🦊");
        assert_eq!(parsed.audio_exclusions, vec!["Teams".to_string()]);
        assert!(toml_str.contains("audio_gain = 1.5\n"), "stored readably: {toml_str}");
    }

    /// Task I7: a file from before the exclusion list gets Discord and TeamSpeak; a saved empty list stays empty.
    #[test]
    fn audio_exclusions_default_to_voice_chat_and_an_empty_list_stays_empty() {
        let old: AppSettings = toml::from_str("language = \"de\"\n").unwrap();
        assert_eq!(old.audio_exclusions, vec!["Discord".to_string(), "TeamSpeak".to_string()]);
        let empty: AppSettings = toml::from_str("audio_exclusions = []\n").unwrap();
        assert!(empty.audio_exclusions.is_empty());
        let round: AppSettings = toml::from_str(&toml::to_string_pretty(&empty).unwrap()).unwrap();
        assert!(round.audio_exclusions.is_empty(), "an empty list survives a save and a load");
        assert_eq!(AppSettings::default().audio_exclusions, old.audio_exclusions);
    }

    /// Task I9: a settings file from before the notification sounds loads with volume 50; 0 stays 0 (silent).
    #[test]
    fn old_settings_file_gets_the_default_sound_volume() {
        let old: AppSettings = toml::from_str("language = \"de\"\n").unwrap();
        assert_eq!(old.sound_volume, 50);
        assert_eq!(AppSettings::default().sound_volume, 50);
        let silent: AppSettings = toml::from_str("sound_volume = 0\n").unwrap();
        assert_eq!(silent.sound_volume, 0);
    }

    /// #106: a settings file from before emoji avatars loads with none, and none is not written as junk.
    #[test]
    fn old_settings_file_has_no_emoji() {
        let parsed: AppSettings = toml::from_str("language = \"de\"\n").unwrap();
        assert_eq!(parsed.emoji, "");
        assert_eq!(AppSettings::default().emoji, "");
    }

    /// Task #114: no boost unless set; a file from before the setting, or a corrupt value, is safe.
    #[test]
    fn audio_gain_defaults_to_no_boost_and_is_clamped_on_load() {
        assert_eq!(AppSettings::default().audio_gain(), 1.0);
        let old: AppSettings = toml::from_str("language = \"de\"\n").unwrap();
        assert_eq!(old.audio_gain(), 1.0);
        let wild: AppSettings = toml::from_str("audio_gain = 99.0\n").unwrap();
        assert_eq!(wild.audio_gain(), crate::audio_gain::MAX_GAIN);
        let neg: AppSettings = toml::from_str("audio_gain = -2.0\n").unwrap();
        assert_eq!(neg.audio_gain(), crate::audio_gain::MIN_GAIN);
        let nan: AppSettings = toml::from_str("audio_gain = nan\n").unwrap();
        assert_eq!(nan.audio_gain(), 1.0);
        // #119: the cap is 200 %; a boost saved by the old 800 % range is clamped to 2.0.
        let old_boost: AppSettings = toml::from_str("audio_gain = 3.2\n").unwrap();
        assert_eq!(old_boost.audio_gain(), 2.0);
    }

    /// #119: levelling is on unless the user switched it off; a file from before the setting has it on.
    #[test]
    fn auto_watch_defaults_to_on() {
        assert!(AppSettings::default().auto_watch);
        let old: AppSettings = toml::from_str("language = \"de\"\n").unwrap();
        assert!(old.auto_watch, "a file from before the option keeps the default, on");
        let off: AppSettings = toml::from_str("auto_watch = false\n").unwrap();
        assert!(!off.auto_watch);
    }

    #[test]
    fn frame_generation_choice_defaults_to_off_and_old_files_load_unchanged() {
        assert!(!AppSettings::default().frame_generation);
        let old: AppSettings = toml::from_str("language = \"de\"\nlevel_loudness = false\n").unwrap();
        assert!(!old.frame_generation, "a file from before the setting gets off");
        assert_eq!(old.language, "de");
        let on: AppSettings = toml::from_str("frame_generation = true\n").unwrap();
        assert!(on.frame_generation);
        // A file with a key from a later version still loads (no deny_unknown_fields).
        assert!(toml::from_str::<AppSettings>("frame_generation = true\nsome_future_key = 3\n").is_ok());
    }

    #[test]
    fn level_loudness_defaults_to_on() {
        assert!(AppSettings::default().level_loudness);
        let old: AppSettings = toml::from_str("language = \"de\"\n").unwrap();
        assert!(old.level_loudness);
        let off: AppSettings = toml::from_str("level_loudness = false\n").unwrap();
        assert!(!off.level_loudness);
    }

    /// Opt-in (#110): a settings file without the key, and the default, mean "do not upload".
    #[test]
    fn send_diagnostics_is_off_by_default() {
        assert!(!AppSettings::default().send_diagnostics);
        let parsed: AppSettings = toml::from_str("language = \"de\"\n").unwrap();
        assert!(!parsed.send_diagnostics);
    }

    /// #131: an old file gets the Layout menu defaults; a saved one round-trips.
    #[test]
    fn stage_prefs_default_load_and_round_trip() {
        let old: AppSettings = toml::from_str("language = \"en\"\n").unwrap();
        assert_eq!(old.stage, StagePrefs::default());
        assert!(!old.stage.hide_own && !old.stage.always_names && !old.stage.show_stats);
        assert_eq!(ViewPrefs::default(), ViewPrefs { layout: StageLayout::Split, direction: GridDirection::Auto, pip: true });
        let mut s = AppSettings::default();
        s.stage.show_stats = true;
        s.stage.views.insert(link("relay:4433", 1, None), ViewPrefs { layout: StageLayout::Crop, direction: GridDirection::Vertical, pip: false });
        s.stage.views.insert(WATCHED_KEY.into(), ViewPrefs { layout: StageLayout::Floating, direction: GridDirection::Horizontal, pip: true });
        let back: AppSettings = toml::from_str(&toml::to_string_pretty(&s).unwrap()).unwrap();
        assert_eq!(back.stage, s.stage);
        let part: AppSettings = toml::from_str("[stage.views.watched]\nlayout = \"crop\"\n").unwrap();
        assert_eq!(part.stage.views[WATCHED_KEY], ViewPrefs { layout: StageLayout::Crop, direction: GridDirection::Auto, pip: true });
        let dir: AppSettings = toml::from_str("[stage.views.watched]\ndirection = \"horizontal\"\n").unwrap();
        assert_eq!(dir.stage.views[WATCHED_KEY].direction, GridDirection::Horizontal);
    }

    /// Task I8: a file from before the webcam menu loads with the defaults, and a file that names only a camera
    /// keeps that and defaults the rest.
    #[test]
    fn webcam_settings_default_and_load_from_old_files() {
        let old: AppSettings = toml::from_str("language = \"de\"\n").unwrap();
        assert_eq!(old.webcam, WebcamSettings::default());
        assert_eq!((old.webcam.camera.as_str(), old.webcam.mode.as_str(), old.webcam.bitrate_kbps), ("", "", 2500));
        let part: AppSettings = toml::from_str("[webcam]\ncamera = \"C920\"\n").unwrap();
        assert_eq!((part.webcam.camera.as_str(), part.webcam.bitrate_kbps), ("C920", 2500));
        assert_eq!(part.webcam.codec, VideoCodec::default());
    }

    /// A settings file written before `display_name` existed must still
    /// parse, defaulting it to empty (not failing to load) — same
    /// missing-field tolerance as every other field here. Empty is
    /// `AppState::default()`'s cue to fall back to `whoami_fallback()`, so
    /// this preserves pre-setting behavior for anyone who never touches it.
    #[test]
    fn app_settings_missing_display_name_defaults_to_empty() {
        let parsed: AppSettings = toml::from_str("language = \"de\"\n").unwrap();
        assert_eq!(parsed.display_name, "");
    }

    /// Both modes' numbers are independent fields, so a settings file written
    /// while in one mode still carries the other's value — switching modes can
    /// never destroy what the other mode was configured with.
    #[test]
    fn both_bandwidth_modes_values_survive_a_round_trip_together() {
        let settings = AppSettings {
            bandwidth_mode: BandwidthMode::PerStream,
            absolute_total_kbps: 33_000,
            ..AppSettings::default()
        };
        let parsed: AppSettings = toml::from_str(&toml::to_string_pretty(&settings).unwrap()).unwrap();
        assert_eq!(parsed.bandwidth_mode, BandwidthMode::PerStream);
        assert_eq!(parsed.absolute_total_kbps, 33_000, "the Absolute total must survive being saved in Per-Stream mode");
    }

    /// A settings file written before the bandwidth fields existed must still
    /// parse, defaulting them rather than failing to load.
    #[test]
    fn app_settings_missing_bandwidth_fields_default() {
        let parsed: AppSettings = toml::from_str("language = \"en\"\n").unwrap();
        assert_eq!(parsed.bandwidth_mode, BandwidthMode::PerStream);
        assert_eq!(parsed.absolute_total_kbps, AppSettings::default_absolute_total_kbps());
        assert_eq!(parsed.destination_floor_kbps, AppSettings::default_destination_floor_kbps());
    }

    /// A settings file written before this field existed (just `language =
    /// "..."`) must still parse, defaulting the new field rather than
    /// failing to load — the same missing-field tolerance `#[serde(default)]`
    /// already gives `language` itself.
    #[test]
    fn app_settings_missing_presentation_mode_defaults() {
        let parsed: AppSettings = toml::from_str("language = \"de\"\n").unwrap();
        assert_eq!(parsed.presentation_mode, PresentationMode::default());
        assert!(!parsed.presentation_default_applied, "an older file has not been migrated");
    }

    // ----- the one-time switch to Vsync (frame generation needs it) -----

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sss-presentation-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn migrate(name: &str, file: Option<&str>) -> (PresentationMigration, Option<String>, PathBuf) {
        let dir = scratch_dir(name);
        let path = dir.join("settings.toml");
        if let Some(f) = file {
            fs::write(&path, f).unwrap();
        }
        let r = AppSettings::migrate_presentation_at(&path, true);
        let after = fs::read_to_string(&path).ok();
        (r, after, dir)
    }

    fn mode_in(file: &str) -> PresentationMode {
        toml::from_str::<AppSettings>(file).unwrap().presentation_mode
    }

    #[test]
    fn migration_moves_an_old_mailbox_file_to_vsync_and_keeps_everything_else() {
        let old = "language = \"de\"\npresentation_mode = \"Mailbox\"\ndisplay_name = \"mo\"\nsome_future_key = 7\n\n[start_stream_defaults]\nframerate = 144\nbitrate_kbps = 9000\n";
        let (r, after, dir) = migrate("mailbox", Some(old));
        assert_eq!(r, PresentationMigration::Applied);
        let after = after.unwrap();
        assert_eq!(mode_in(&after), PresentationMode::AutoVsync);
        let parsed: AppSettings = toml::from_str(&after).unwrap();
        assert!(parsed.presentation_default_applied);
        assert_eq!((parsed.language.as_str(), parsed.display_name.as_str()), ("de", "mo"));
        assert_eq!(parsed.start_stream_defaults.framerate, 144);
        assert!(after.contains("some_future_key"), "keys this version does not know survive the rewrite");
        assert!(!dir.join("settings.toml.tmp").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn migration_moves_an_old_immediate_file_to_vsync() {
        let (r, after, dir) = migrate("immediate", Some("presentation_mode = \"Immediate\"\n"));
        assert_eq!(r, PresentationMigration::Applied);
        assert_eq!(mode_in(&after.unwrap()), PresentationMode::AutoVsync);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn migration_gives_a_file_without_the_field_vsync_explicitly() {
        let (r, after, dir) = migrate("nofield", Some("language = \"en\"\n"));
        assert_eq!(r, PresentationMigration::Applied);
        let after = after.unwrap();
        assert!(after.contains("AutoVsync"), "written out, not left to a default that could change");
        assert_eq!(mode_in(&after), PresentationMode::AutoVsync);
        let _ = fs::remove_dir_all(dir);
    }

    /// The marker is the whole point: a choice made after the switch is never touched again, on any later start.
    #[test]
    fn migration_with_the_marker_present_never_touches_a_later_choice() {
        let file = "presentation_mode = \"Mailbox\"\npresentation_default_applied = true\n";
        let (r, after, dir) = migrate("marker", Some(file));
        assert_eq!(r, PresentationMigration::NotNeeded);
        assert_eq!(after.as_deref(), Some(file), "not even rewritten");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn migration_then_a_manual_choice_survives_the_next_start() {
        let dir = scratch_dir("manual");
        let path = dir.join("settings.toml");
        fs::write(&path, "presentation_mode = \"Mailbox\"\n").unwrap();
        assert_eq!(AppSettings::migrate_presentation_at(&path, true), PresentationMigration::Applied);
        // The user picks Immediate in Settings: the whole struct is saved (load, change, write).
        let mut s: AppSettings = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(s.presentation_mode, PresentationMode::AutoVsync);
        s.presentation_mode = PresentationMode::Immediate;
        fs::write(&path, toml::to_string_pretty(&s).unwrap()).unwrap();
        // Next start.
        assert_eq!(AppSettings::migrate_presentation_at(&path, true), PresentationMigration::NotNeeded);
        assert_eq!(mode_in(&fs::read_to_string(&path).unwrap()), PresentationMode::Immediate);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn migration_leaves_a_corrupt_file_alone_and_does_not_mark_it() {
        let junk = "this is [not toml = = =\n";
        let (r, after, dir) = migrate("corrupt", Some(junk));
        assert!(matches!(r, PresentationMigration::Skipped(_)), "{r:?}");
        assert_eq!(after.as_deref(), Some(junk));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn migration_with_no_file_is_a_fresh_install_that_needs_nothing() {
        let (r, after, dir) = migrate("fresh", None);
        assert_eq!(r, PresentationMigration::NotNeeded);
        assert!(after.is_none(), "nothing is written for a fresh install");
        let fresh = AppSettings::default();
        assert!(fresh.presentation_default_applied);
        assert_eq!(fresh.presentation_mode, PresentationMode::AutoVsync);
        let _ = fs::remove_dir_all(dir);
    }

    /// A file that cannot be written (the directory is read-only, so the temporary file fails) stays exactly as it was and
    /// is not marked, so the choice is neither lost nor decided for the user.
    #[test]
    #[cfg(unix)]
    fn migration_with_an_unwritable_directory_changes_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch_dir("readonly");
        let path = dir.join("settings.toml");
        let old = "presentation_mode = \"Mailbox\"\n";
        fs::write(&path, old).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        let r = AppSettings::migrate_presentation_at(&path, true);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        // (a process that may write anyway, such as root, would have applied it)
        if r != PresentationMigration::Applied {
            assert!(matches!(r, PresentationMigration::Skipped(_)), "{r:?}");
            assert_eq!(fs::read_to_string(&path).unwrap(), old);
            assert!(!dir.join("settings.toml.tmp").exists());
        }
        let _ = fs::remove_dir_all(dir);
    }

    /// A symlinked settings.toml (dotfiles) stays a symlink; the real file behind it is updated, with its permissions.
    #[test]
    #[cfg(unix)]
    fn migration_keeps_a_symlinked_settings_file_a_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch_dir("symlink");
        let real_dir = dir.join("dotfiles");
        fs::create_dir_all(&real_dir).unwrap();
        let real = real_dir.join("settings-real.toml");
        fs::write(&real, "presentation_mode = \"Mailbox\"\n").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o640)).unwrap();
        let link = dir.join("settings.toml");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(AppSettings::migrate_presentation_at(&link, true), PresentationMigration::Applied);
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "the link is still a link");
        assert_eq!(mode_in(&fs::read_to_string(&real).unwrap()), PresentationMode::AutoVsync);
        assert_eq!(fs::metadata(&real).unwrap().permissions().mode() & 0o777, 0o640);
        assert!(!real_dir.join("settings-real.toml.tmp").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn migration_is_for_linux_only() {
        let dir = scratch_dir("windows");
        let path = dir.join("settings.toml");
        fs::write(&path, "presentation_mode = \"Mailbox\"\n").unwrap();
        assert_eq!(AppSettings::migrate_presentation_at(&path, false), PresentationMigration::NotNeeded);
        assert_eq!(mode_in(&fs::read_to_string(&path).unwrap()), PresentationMode::Mailbox);
        let _ = fs::remove_dir_all(dir);
    }

    /// Same missing-field tolerance as above, for `max_jitter_buffer_ms`
    /// specifically — a settings file written before this field existed must
    /// still parse and default it to the jitter buffer's original hardcoded
    /// ceiling.
    #[test]
    fn app_settings_missing_max_jitter_buffer_ms_defaults() {
        let parsed: AppSettings = toml::from_str("language = \"de\"\n").unwrap();
        assert_eq!(parsed.max_jitter_buffer_ms, 2000);
    }

    #[test]
    fn clamp_max_jitter_buffer_ms_clamps_to_0_5000() {
        assert_eq!(AppSettings::clamp_max_jitter_buffer_ms(0), 0);
        assert_eq!(AppSettings::clamp_max_jitter_buffer_ms(5000), 5000);
        assert_eq!(AppSettings::clamp_max_jitter_buffer_ms(9999), 5000);
        assert_eq!(AppSettings::clamp_max_jitter_buffer_ms(2000), 2000);
    }

    /// Same missing-field tolerance as above, for `catch_up_speed_percent`
    /// specifically — a settings file written before this field existed
    /// must still parse and default it to the conservative end of the
    /// owner's requested range.
    #[test]
    fn app_settings_missing_catch_up_speed_percent_defaults() {
        let parsed: AppSettings = toml::from_str("language = \"de\"\n").unwrap();
        assert_eq!(parsed.catch_up_speed_percent, 5);
    }

    #[test]
    fn clamp_catch_up_speed_percent_clamps_to_5_10() {
        assert_eq!(AppSettings::clamp_catch_up_speed_percent(0), 5);
        assert_eq!(AppSettings::clamp_catch_up_speed_percent(5), 5);
        assert_eq!(AppSettings::clamp_catch_up_speed_percent(10), 10);
        assert_eq!(AppSettings::clamp_catch_up_speed_percent(9999), 10);
        assert_eq!(AppSettings::clamp_catch_up_speed_percent(7), 7);
    }

    /// A settings file written before `start_stream_defaults` existed must
    /// still parse, defaulting the whole nested struct rather than failing
    /// to load — same missing-field tolerance as the other fields above.
    #[test]
    fn app_settings_missing_start_stream_defaults_defaults() {
        let parsed: AppSettings = toml::from_str("language = \"de\"\n").unwrap();
        assert_eq!(parsed.start_stream_defaults, StartStreamDefaults::default());
    }

    #[test]
    fn start_stream_defaults_toml_round_trip() {
        let settings = AppSettings {
            start_stream_defaults: StartStreamDefaults {
                framerate: 60,
                bitrate_kbps: 12_000,
                tune: crate::capture::TuneMode::LowLatency,
                quality_level: crate::capture::QualityLevel::Performance,
                gop_millis: 250,
                codec: crate::capture::VideoCodec::H265,
                resolution_height: 720,
                offer_motion: true,
            },
            ..AppSettings::default()
        };
        let parsed: AppSettings = toml::from_str(&toml::to_string_pretty(&settings).unwrap()).unwrap();
        assert_eq!(parsed.start_stream_defaults, settings.start_stream_defaults);
        assert_eq!(parsed.start_stream_defaults.gop_millis, 250, "the keyframe interval is saved");
    }

    /// A hand-edited resolution that is no tier loads as Native.
    #[test]
    fn a_hand_edited_resolution_that_is_no_tier_is_clamped_to_native() {
        for (h, want) in [(900, 0), (1, 0), (4320, 0), (0, 0), (720, 720), (1080, 1080), (1440, 1440)] {
            let d = StartStreamDefaults { resolution_height: h, ..StartStreamDefaults::default() };
            assert_eq!(d.sanitized().resolution_height, want, "{h}");
        }
    }

    /// A settings file from before the resolution tiers has no `resolution_height`: it loads as Native (0).
    #[test]
    fn a_file_without_a_resolution_tier_loads_as_native() {
        let old = "[start_stream_defaults]\nframerate = 60\nbitrate_kbps = 12000\ntune = \"low_latency\"\nquality_level = \"performance\"\ncodec = \"h264\"\n";
        assert_eq!(toml::from_str::<AppSettings>(old).unwrap().start_stream_defaults.resolution_height, 0);
        let new = "[start_stream_defaults]\nresolution_height = 720\n";
        assert_eq!(toml::from_str::<AppSettings>(new).unwrap().start_stream_defaults.resolution_height, 720);
    }

    /// A real `settings.toml` of the Low-Latency / Balanced era (no `gop_millis`, a `rate_control`
    /// key of an older era, the retired `balanced` level and `low_latency` tune) still loads: the
    /// retired Balanced level becomes Quality, the tune is kept, the interval defaults to the
    /// Quality preset's, and the preset highlighted is Quality.
    #[test]
    fn old_balanced_settings_load_as_the_quality_preset() {
        let old = "language = \"en\"\n\n[start_stream_defaults]\nframerate = 30\nbitrate_kbps = 8000\ntune = \"best_quality\"\nquality_level = \"balanced\"\ncodec = \"h264\"\n";
        let d = toml::from_str::<AppSettings>(old).unwrap().start_stream_defaults;
        assert_eq!(d.quality_level, crate::capture::QualityLevel::Quality);
        assert_eq!(d.gop_millis, crate::capture::DEFAULT_GOP_MILLIS);
        assert_eq!(d.framerate, 30, "the frame rate stays: a preset sets it only when clicked");
        let tuning = crate::presets::EncoderTuning { tune: d.tune, quality_level: d.quality_level, gop_millis: d.gop_millis };
        assert_eq!(tuning, EncoderPreset::Quality.tuning());

        let old = "[start_stream_defaults]\nframerate = 60\nbitrate_kbps = 12000\ntune = \"low_latency\"\nquality_level = \"balanced\"\n";
        let d = toml::from_str::<AppSettings>(old).unwrap().start_stream_defaults;
        assert_eq!(d.quality_level, crate::capture::QualityLevel::Quality);
        assert_eq!(d.tune, crate::capture::TuneMode::LowLatency, "the hidden tune is kept as stored");
        assert_eq!(d.gop_millis, 1000);
    }

    /// An old Gaming/Low-Latency user (`performance`) keeps Performance; it is no preset until the
    /// interval is 250 ms (the old Gaming's 750 ms was never saved).
    #[test]
    fn old_performance_settings_keep_performance() {
        let old = "[start_stream_defaults]\nframerate = 120\nbitrate_kbps = 12000\ntune = \"low_latency\"\nquality_level = \"performance\"\n";
        let d = toml::from_str::<AppSettings>(old).unwrap().start_stream_defaults;
        assert_eq!(d.quality_level, crate::capture::QualityLevel::Performance);
        assert_eq!(d.gop_millis, 1000);
    }

    /// A `settings.toml` written before `codec` existed (no `codec` key at
    /// all in the nested `start_stream_defaults` table) must still parse and
    /// default `codec` to `VideoCodec::H264` — the same missing-field
    /// tolerance `app_settings_missing_start_stream_defaults_defaults`
    /// exercises for the whole nested struct, but specifically isolating this
    /// one new field so a future regression that makes `codec` accidentally
    /// required is caught here rather than only at the whole-struct level.
    #[test]
    fn start_stream_defaults_missing_codec_defaults_to_h264() {
        let parsed: AppSettings = toml::from_str(
            "[start_stream_defaults]\nframerate = 60\nbitrate_kbps = 12000\ntune = \"low_latency\"\nquality_level = \"performance\"\nrate_control = \"qvbr\"\n",
        )
        .unwrap();
        assert_eq!(parsed.start_stream_defaults.codec, crate::capture::VideoCodec::H264);
    }

    /// Rate control stopped being a setting (#88): settings files saved while
    /// it was (`rate_control = "cqp"` / `"qvbr"`) must still load, ignoring the
    /// removed key (serde skips unknown fields; no `deny_unknown_fields`), and
    /// keep every other value.
    #[test]
    fn start_stream_defaults_ignores_removed_rate_control_key() {
        for old in ["cqp", "qvbr", "adaptive"] {
            let parsed: AppSettings = toml::from_str(&format!(
                "[start_stream_defaults]\nframerate = 60\nbitrate_kbps = 12000\ntune = \"low_latency\"\nquality_level = \"performance\"\nrate_control = \"{old}\"\ncodec = \"h265\"\n"
            ))
            .unwrap();
            let d = parsed.start_stream_defaults;
            assert_eq!((d.framerate, d.bitrate_kbps), (60, 12_000), "rate_control = {old}");
            assert_eq!(d.tune, crate::capture::TuneMode::LowLatency);
            assert_eq!(d.codec, crate::capture::VideoCodec::H265);
        }
    }

    #[test]
    fn presentation_mode_to_wgpu_maps_expected_variants() {
        assert_eq!(PresentationMode::AutoVsync.to_wgpu(), wgpu::PresentMode::AutoVsync);
        assert_eq!(PresentationMode::Immediate.to_wgpu(), wgpu::PresentMode::Immediate);
        assert_eq!(PresentationMode::Mailbox.to_wgpu(), wgpu::PresentMode::Mailbox);
    }
}
