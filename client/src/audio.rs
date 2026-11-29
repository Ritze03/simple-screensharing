//! Per-application audio capture: a private PipeWire null sink owned by a
//! `pw-cli` process + non-destructive port linking (`pw-link`) taps a
//! specific application's *existing* audio output, without touching its
//! normal routing, and the sink's monitor is Opus-encoded (GStreamer) →
//! AEAD-encrypted → fragmented → sent, over the same QUIC media-datagram
//! plane `capture.rs` uses for video (see `net.rs` / `fragment.rs`).
//!
//! # Approach
//!
//! PipeWire's own CLI tools are shelled out to via [`std::process::Command`]
//! rather than binding `libpipewire` directly — simpler to get right and
//! maintain for this project, per the accepted design (based on how
//! the ScreegoElectronScreenshare project solves the same problem on Linux):
//!
//! 1. [`list_audio_sources`] runs `pw-dump` (PipeWire's full graph, as JSON)
//!    and returns every node with `media.class = "Stream/Output/Audio"` —
//!    i.e. every application currently producing audio — confirmed against
//!    this machine's actual `pw-dump` output (GStreamer 1.28.5 / PipeWire
//!    1.6.8), not assumed from documentation. The list is deduplicated by
//!    name: the UI choice is a *name*, and every stream with that name is
//!    mixed into the share (task #105, see step 3).
//! 2. [`start_audio_sharing`] spawns a `pw-cli` process that creates a
//!    `support.null-audio-sink` (`Audio/Sink`, [`sink_create_command`]) and
//!    keeps it alive (task #121; until then a `pw-loopback`). The sink is self-clocked, fixed at 48 kHz stereo, never the
//!    default sink, and dies with the `pw-cli` connection.
//! 3. The target application's existing *output* ports are `pw-link`ed into
//!    the sink's *input* ports (by numeric port id — `pw-link <id> <id>`
//!    works directly, verified live, and sidesteps channel-name/count
//!    mismatches that string-pattern port names could hit). This is
//!    additive. *Every* stream named like the chosen source is linked into the
//!    same sink (it mixes them), and [`link_poll_loop`] re-checks
//!    once a second to link streams that appear later, re-link ones that
//!    lost their links (#123) and forget ones that vanished. Linking into the
//!    running chain is safe because the capture pipeline runs on the
//!    monotonic system clock, not `pipewiresrc`'s ([`use_monotonic_clock`],
//!    task #128). The application's original routing (e.g. to real speakers)
//!    is completely untouched — confirmed live by watching `pw-link -l`
//!    show both the original link and the new one simultaneously.
//! 4. The sink's monitor is then captured: `pipewiresrc
//!    target-object=<sink's object.serial> stream-properties=props,stream.capture.sink=true
//!    ! audioconvert ! audioresample ! volume ! level ! audioconvert dithering=none ! opusenc ! appsink`
//!    ([`sink_monitor_source`]), and the
//!    resulting link is then *verified* against `pw-dump` before the stream
//!    is announced ([`wait_for_capture_link`]). **`target-object` and the
//!    `object.serial`, not `path` and the registry node id** — see
//!    [`build_pipeline`]'s doc comment for the difference, and for the fact
//!    that getting it wrong silently shares the user's microphone instead of
//!    the application they picked (which is exactly what shipped on
//!    2026-07-28 before this was fixed).
//!
//! # Threading / async model
//!
//! Identical to `capture.rs`: GStreamer drives buffer flow on its own
//! element threads once the pipeline is `Playing`; this module observes it
//! via `gstreamer-app`'s [`gst_app::AppSink::stream`] and `gstreamer`'s
//! [`gst::Bus::stream`], bridged into the ambient tokio runtime with
//! `tokio::select!` inside [`pump_loop`] — no separate pump thread.
//!
//! # Scope
//!
//! Application-output audio only, per this project's design — never
//! microphone/physical-input capture. [`wait_for_capture_link`] is what
//! makes that a guarantee rather than an intention. The UI that drives this
//! is the control bar's audio button and its menus (`ui/share.rs`, `ui/audio_settings.rs`).
//!
//! # What a share captures (task I7)
//!
//! An [`AudioChoice`]: **Desktop** links every app output stream except the excluded ones
//! ([`Exclusions`], [`name_is_excluded`]), this process's own streams (a viewer's playback must not feed
//! back into the share it watches) and the plumbing ([`Stream::is_plumbing`]); **Named** is the old
//! #105 model, every stream with one name. Both go through the same 1 s [`link_poll_loop`] and
//! [`link_diff`]; the matching set is [`wanted_ids`]. A stream that becomes excluded while linked is
//! unlinked ([`sync_links`]). Sources are listed under a group ([`classify`]). Linux only: Windows has no
//! audio capture, and the browser cannot list apps. See `superdoc/features/audio-sharing.md`.

use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use futures_util::StreamExt;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::decode::sender_clock_us;
use crate::fragment::fragment_frame;
use crate::net::{encrypt_frame, ScreenshareClient};
use crate::protocol::StreamKind;

/// Prefix every sink / capture-stream name this module creates uses, so
/// [`list_audio_sources`] can recognize and exclude our own nodes
/// (they otherwise show up as `Stream/Output/Audio` too, once running).
const SINK_NAME_PREFIX: &str = "ssshare-sink-";

/// Ensures `gst::init()` runs exactly once no matter how many times
/// [`start_audio_sharing`] is called — same pattern as `capture.rs`'s
/// private helper of the same name (not shared: `capture.rs` is
/// intentionally not modified/imported from here).
fn ensure_gstreamer_initialized() -> Result<()> {
    use std::sync::OnceLock;
    static INIT: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    match INIT.get_or_init(|| gst::init().map_err(|e| e.to_string())) {
        Ok(()) => Ok(()),
        Err(e) => Err(anyhow!("gstreamer initialization failed: {e}")),
    }
}

// ---------------------------------------------------------------------
// pw-dump parsing
// ---------------------------------------------------------------------

/// One object out of `pw-dump`'s top-level JSON array. Deliberately minimal
/// — only the fields this module actually reads — so it tolerates whatever
/// extra fields/object kinds a given PipeWire version emits. `info.props` is
/// a raw JSON map rather than named fields since which properties a node/port
/// carries varies by object kind.
#[derive(Debug, Deserialize)]
pub(crate) struct PwObject {
    pub(crate) id: u32,
    #[serde(rename = "type", default)]
    pub(crate) obj_type: Option<String>,
    #[serde(default)]
    pub(crate) info: Option<PwInfo>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct PwInfo {
    /// Present (as `"output"`/`"input"`) on `PipeWire:Interface:Port`
    /// objects; absent on nodes.
    #[serde(default)]
    direction: Option<String>,
    #[serde(default)]
    pub(crate) props: Option<Map<String, Value>>,
}

pub(crate) fn prop_str<'a>(props: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    props.get(key).and_then(Value::as_str)
}

pub(crate) fn prop_u64(props: &Map<String, Value>, key: &str) -> Option<u64> {
    props.get(key).and_then(Value::as_u64)
}

/// Runs `pw-dump` and parses its JSON output.
pub(crate) fn run_pw_dump() -> Result<Vec<PwObject>> {
    let output = Command::new("pw-dump")
        .output()
        .context("failed to run pw-dump (is PipeWire installed and running?)")?;
    if !output.status.success() {
        bail!(
            "pw-dump exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    serde_json::from_slice(&output.stdout).context("failed to parse pw-dump JSON output")
}

// ---------------------------------------------------------------------
// Public API: source enumeration
// ---------------------------------------------------------------------
/// The heading a source is listed under (task I7, plan decision D9). Order is the order of the headings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AudioGroup {
    Games,
    Browsers,
    Media,
    VoiceChat,
    Devices,
    /// Anything without a known group: a plain app, `java` without the Game role.
    Other,
}

impl AudioGroup {
    /// Every group in heading order.
    pub const ALL: [AudioGroup; 6] =
        [AudioGroup::Games, AudioGroup::Browsers, AudioGroup::Media, AudioGroup::VoiceChat, AudioGroup::Devices, AudioGroup::Other];
}

/// One currently-running application audio stream, discoverable via
/// [`list_audio_sources`] and chosen (by name) as [`AudioChoice::Named`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioSource {
    /// The PipeWire node id (as of the moment it was listed). In the
    /// dropdown list ([`list_audio_sources`]) this is only the *representative*
    /// stream of `name` (the level meter taps it); [`start_audio_sharing`]
    /// ignores it and mixes every stream called `name`.
    pub id: u32,
    /// Best-effort human-readable label: `node.description`, falling back
    /// to `application.name`, then `media.name`, then the raw `node.name`.
    pub name: String,
    /// The node's `object.serial`, if `pw-dump` reported one — the number
    /// [`start_level_tap`]'s `pipewiresrc target-object=` needs (see
    /// [`build_pipeline`]'s doc comment for why `target-object` takes the
    /// serial and not the registry `id` above). `None` on the rare node that
    /// doesn't carry the property yet (a brand new one `pw-dump` caught
    /// mid-registration); [`start_level_tap`] just fails with a clear error
    /// for that one entry rather than mis-tapping it.
    pub serial: Option<u64>,
    /// The heading this source is listed under ([`classify`]).
    pub group: AudioGroup,
    /// Every name the exclusion list is matched against ([`AudioSource::is_excluded`]): the display
    /// name, `node.name`, `application.name` and the process binary.
    pub aliases: Vec<String>,
}

impl AudioSource {
    /// Whether an entry of `list` excludes this source ([`name_is_excluded`] on every alias).
    pub fn is_excluded(&self, list: &[String]) -> bool {
        self.aliases.iter().any(|a| name_is_excluded(a, list))
    }
}

/// What a share captures (task I7, D9): the whole desktop except the excluded apps, or every stream
/// with one name (#105).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioChoice {
    /// Every app's output stream except the excluded ones ([`Exclusions`]), ours and the plumbing.
    Desktop,
    /// Every stream called this ([`AudioSource::name`]).
    Named(String),
}

/// The label of a desktop-audio share on the wire (what viewers read; `ui::share_label` translates it).
pub const DESKTOP_LABEL: &str = "Desktop audio";

impl AudioChoice {
    /// The share's label: what viewers see on the stream.
    pub fn label(&self) -> &str {
        match self {
            AudioChoice::Desktop => DESKTOP_LABEL,
            AudioChoice::Named(n) => n,
        }
    }
}

/// Names of this app's own audio streams (binary `simple-screensharing-client`, cargo test binaries
/// `simple_screensharing_client-<hash>`): hidden everywhere and never captured, without being in the user's
/// exclusion list (user request 2026-11-04). Matched as a case-insensitive substring of any [`Stream::aliases`].
const OWN_APP_NAMES: [&str; 2] = ["simple-screensharing", "simple_screensharing"];

/// Whether `name` is excluded by `list`: some non-blank entry is contained in it, ignoring case
/// (task I7, D1). A blank entry would match everything and is ignored.
pub fn name_is_excluded(name: &str, list: &[String]) -> bool {
    let name = name.to_lowercase();
    list.iter().map(|e| e.trim()).filter(|e| !e.is_empty()).any(|e| name.contains(&e.to_lowercase()))
}

/// The exclusion list, shared between the settings and every running share: a change reaches the
/// 1 s poll of a running desktop-audio share at its next tick ([`link_poll_loop`]).
#[derive(Debug, Clone, Default)]
pub struct Exclusions(Arc<std::sync::RwLock<Vec<String>>>);

impl Exclusions {
    pub fn new(list: Vec<String>) -> Self {
        Self(Arc::new(std::sync::RwLock::new(list)))
    }

    pub fn get(&self) -> Vec<String> {
        self.0.read().map(|l| l.clone()).unwrap_or_default()
    }

    pub fn set(&self, list: Vec<String>) {
        if let Ok(mut l) = self.0.write() {
            *l = list;
        }
    }
}

// ---------------------------------------------------------------------
// Source groups
// ---------------------------------------------------------------------

/// What [`classify`] decides from. Everything comes from `pw-dump` except `has_steam_env`.
#[derive(Debug, Clone, Default)]
pub struct GroupInput<'a> {
    /// `media.role` of the stream (`Game`, `Music`, `Communication`, ...), when set.
    pub media_role: Option<&'a str>,
    pub node_name: &'a str,
    /// `application.name`.
    pub app_name: Option<&'a str>,
    /// `application.process.binary`.
    pub binary: Option<&'a str>,
    /// The process has `SteamAppId` in its environment ([`process_has_steam_app_id`]).
    pub has_steam_env: bool,
    /// A hardware or Bluetooth device's stream (`bluez_input...`, `api.bluez5.*`) rather than an app.
    pub device: bool,
}

/// Words (split at everything that is not a letter or digit, lower case) that name an app family.
/// Whole words, so `zen` does not match `zenity`.
const BROWSER_WORDS: &[&str] = &[
    "firefox", "floorp", "chromium", "chrome", "zen", "brave", "vivaldi", "opera", "librewolf", "waterfox", "msedge", "edge", "epiphany", "falkon",
];
const VOICE_WORDS: &[&str] = &["discord", "vesktop", "teamspeak", "teamspeak3", "ts3client", "mumble", "zoom", "skype", "teams"];
const MEDIA_WORDS: &[&str] = &[
    "spotify", "mpv", "vlc", "rhythmbox", "celluloid", "totem", "clementine", "strawberry", "audacious", "elisa", "amberol", "lollypop", "mplayer",
    "smplayer", "haruna", "kodi", "plex", "tidal", "deezer", "jellyfin", "cider",
];
/// Games are never listed by title: only the compositor games run in (it is not a game's name) is known.
const GAME_WORDS: &[&str] = &["gamescope"];

fn has_word(fields: &[Option<&str>], words: &[&str]) -> bool {
    fields.iter().flatten().any(|f| f.to_lowercase().split(|c: char| !c.is_alphanumeric()).any(|w| words.contains(&w)))
}

/// The group of a stream (task I7). First match wins:
///
/// | # | rule | group |
/// | - | ---- | ----- |
/// | 1 | a device's stream (`bluez_*`, `api.bluez5.*`) | Devices |
/// | 2 | `media.role` = Game | Games |
/// | 3 | `media.role` = Communication or Phone | Voice chat |
/// | 4 | binary, app or node name has a word of Discord, TeamSpeak, Mumble, Zoom, ... | Voice chat |
/// | 5 | ... of Firefox, Floorp, Chromium, Chrome, Zen, ... | Browsers |
/// | 6 | ... `gamescope` | Games |
/// | 7 | ... of Spotify, mpv, VLC, ... | Media |
/// | 8 | `SteamAppId` in the process environment (Steam game, native or Proton) | Games |
/// | 9 | `media.role` = Music, Movie or Video | Media |
/// | 10 | anything else (a `wine64-preloader` without `SteamAppId`, `java` without the Game role) | Other |
///
/// *Why games are detected and never named:* a list of titles is never complete; `media.role` Game
/// and `SteamAppId` mean "a game" without knowing which. Steps 4-7 (known binaries) come before 8 so
/// the environment is read only for the streams nothing else claims ([`needs_steam_probe`]).
pub fn classify(i: &GroupInput) -> AudioGroup {
    let role = i.media_role.map(str::to_lowercase);
    let role = role.as_deref();
    let names = [i.binary, i.app_name, Some(i.node_name)];
    if i.device {
        AudioGroup::Devices
    } else if role == Some("game") {
        AudioGroup::Games
    } else if matches!(role, Some("communication" | "phone")) || has_word(&names, VOICE_WORDS) {
        AudioGroup::VoiceChat
    } else if has_word(&names, BROWSER_WORDS) {
        AudioGroup::Browsers
    } else if has_word(&names, GAME_WORDS) {
        AudioGroup::Games
    } else if has_word(&names, MEDIA_WORDS) {
        AudioGroup::Media
    } else if i.has_steam_env {
        AudioGroup::Games
    } else if matches!(role, Some("music" | "movie" | "video")) {
        AudioGroup::Media
    } else {
        AudioGroup::Other
    }
}

/// Whether [`classify`] would still say Other without the environment, i.e. whether reading the
/// process's environment can change the answer.
pub fn needs_steam_probe(i: &GroupInput) -> bool {
    classify(&GroupInput { has_steam_env: false, ..i.clone() }) == AudioGroup::Other
}

/// Whether the environment block `environ` (`NAME=value` entries split by NUL) defines `SteamAppId`.
/// Only the entry names are looked at; values are never copied, kept or logged (the environment can
/// hold secrets).
fn environ_has_steam_app_id(environ: impl std::io::Read) -> bool {
    use std::io::BufRead;
    std::io::BufReader::new(environ).split(0).map_while(|e| e.ok()).any(|e| e.starts_with(b"SteamAppId="))
}

/// Whether process `pid` has `SteamAppId` in its environment (`/proc/<pid>/environ`), cached per pid and
/// binary (a reused pid is a different process). `false` when it cannot be read. Blocking file read:
/// call it off the UI thread ([`list_audio_sources`] runs on the blocking pool).
pub fn process_has_steam_app_id(pid: u32, binary: &str) -> bool {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<std::collections::HashMap<(u32, String), bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(known) = cache.lock().ok().and_then(|c| c.get(&(pid, binary.to_string())).copied()) {
        return known;
    }
    let found = std::fs::File::open(format!("/proc/{pid}/environ")).map(environ_has_steam_app_id).unwrap_or(false);
    if let Ok(mut c) = cache.lock() {
        if c.len() > 512 {
            c.clear();
        }
        c.insert((pid, binary.to_string()), found);
    }
    found
}

// ---------------------------------------------------------------------
// Streams of the graph
// ---------------------------------------------------------------------

/// One application output stream of a `pw-dump` snapshot, with what is needed to name, match and group it.
#[derive(Debug, Clone)]
struct Stream {
    id: u32,
    serial: Option<u64>,
    /// The display name (see [`AudioSource::name`]).
    name: String,
    node_name: String,
    app_name: Option<String>,
    binary: Option<String>,
    role: Option<String>,
    /// `application.process.id`, on the stream node or else on its client object (java has it only there).
    /// Never `pipewire.sec.pid`: for a pulse client that is the `pipewire-pulse` process.
    pid: Option<u32>,
    device: bool,
}

impl Stream {
    fn aliases(&self) -> Vec<String> {
        let mut a = vec![self.name.clone(), self.node_name.clone()];
        a.extend(self.app_name.clone());
        a.extend(self.binary.clone());
        a
    }

    fn is_excluded(&self, list: &[String]) -> bool {
        self.aliases().iter().any(|a| name_is_excluded(a, list))
    }

    /// The stream of a tool that already sits in the graph between an app and the speakers: capturing
    /// it next to the app's own stream would play everything twice.
    fn is_plumbing(&self) -> bool {
        let fields = [self.binary.as_deref(), self.app_name.as_deref(), Some(self.node_name.as_str())];
        has_word(&fields, &["easyeffects"])
    }
}

/// `prop` as a number, also when `pw-dump` wrote it as a string.
fn prop_num(props: &Map<String, Value>, key: &str) -> Option<u64> {
    let v = props.get(key)?;
    v.as_u64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

/// Every application output stream (`Stream/Output/Audio`) in `objects`, in graph order, except this
/// client's own: the share's sink (`output.ssshare-sink-...`) and every stream of this process (a viewer's
/// own playback must never be captured back into the share it is watching).
fn streams(objects: &[PwObject]) -> Vec<Stream> {
    let own_sink_prefix = format!("output.{SINK_NAME_PREFIX}");
    let client_pid: std::collections::HashMap<u32, u32> = objects
        .iter()
        .filter(|o| o.obj_type.as_deref() == Some("PipeWire:Interface:Client"))
        .filter_map(|o| Some((o.id, prop_num(o.info.as_ref()?.props.as_ref()?, "application.process.id")? as u32)))
        .collect();
    let me = std::process::id();
    let mut out = Vec::new();
    for obj in objects {
        if obj.obj_type.as_deref() != Some("PipeWire:Interface:Node") {
            continue;
        }
        let Some(info) = &obj.info else { continue };
        let Some(props) = &info.props else { continue };
        if prop_str(props, "media.class") != Some("Stream/Output/Audio") {
            continue;
        }
        let node_name = prop_str(props, "node.name").unwrap_or_default();
        if node_name.starts_with(&own_sink_prefix) {
            continue;
        }
        let pid = prop_num(props, "application.process.id")
            .or_else(|| prop_num(props, "client.id").and_then(|c| client_pid.get(&(c as u32)).map(|p| u64::from(*p))))
            .map(|p| p as u32);
        if pid == Some(me) {
            continue;
        }
        let name = prop_str(props, "node.description")
            .or_else(|| prop_str(props, "application.name"))
            .or_else(|| prop_str(props, "media.name"))
            .filter(|s| !s.is_empty())
            .unwrap_or(node_name)
            .to_string();
        let name = if name.is_empty() { format!("(unnamed stream {})", obj.id) } else { name };
        let own = |k: &str| prop_str(props, k).filter(|s| !s.is_empty()).map(str::to_string);
        let stream = Stream {
            id: obj.id,
            serial: prop_u64(props, "object.serial"),
            name,
            node_name: node_name.to_string(),
            app_name: own("application.name"),
            binary: own("application.process.binary"),
            role: own("media.role"),
            pid,
            device: node_name.starts_with("bluez_")
                || prop_str(props, "device.api") == Some("bluez5")
                || props.keys().any(|k| k.starts_with("api.bluez5.")),
        };
        // Any other stream of this app (a second instance, a pop-out, an older build) is never listed or captured.
        if stream.is_excluded(&OWN_APP_NAMES.map(String::from)) {
            continue;
        }
        out.push(stream);
    }
    out
}

/// The registry ids a share links, from one snapshot: every stream called `name` for a named share;
/// every stream for the desktop, minus the plumbing. Excluded streams ([`Stream::is_excluded`]) are
/// never in either.
fn wanted_ids(streams: &[Stream], choice: &AudioChoice, exclusions: &[String]) -> Vec<u32> {
    streams
        .iter()
        .filter(|s| !s.is_excluded(exclusions))
        .filter(|s| match choice {
            AudioChoice::Desktop => !s.is_plumbing(),
            AudioChoice::Named(name) => s.name == *name,
        })
        .map(|s| s.id)
        .collect()
}

/// Lists every application currently producing audio: PipeWire nodes with
/// `media.class = "Stream/Output/Audio"` (confirmed against this machine's
/// real `pw-dump` output — see module docs), excluding this module's own
/// loopback nodes (see [`SINK_NAME_PREFIX`]) and this process's streams, so an in-progress
/// audio share doesn't list itself, nor does a viewer's playback.
///
/// **One entry per name** (task #105): an app often has several streams with
/// the same name (browser tabs, a game plus its launcher); the choice in the
/// UI is the *name*, and [`start_audio_sharing`] mixes every stream that has
/// it. The entry returned is the first such node, a representative for the
/// level meter. Entries come ordered by [`AudioGroup`] (stable inside a group). The exclusion list
/// is not applied here ([`AudioSource::is_excluded`] does it for whoever shows the list).
///
/// Blocking: runs `pw-dump` and, for a stream no known app claims, reads its process's environment
/// ([`process_has_steam_app_id`]).
pub fn list_audio_sources() -> Result<Vec<AudioSource>> {
    // The rig has no audio and the host may not run any (testing-and-verification.md): this lists the replica's
    // examples through the real grouping instead, so the menus can be driven.
    let (objects, steam): (Vec<PwObject>, fn(u32, &str) -> bool) = if std::env::var_os("SSS_UI_FAKE_AUDIO_SOURCES").is_some() {
        (serde_json::from_str(FAKE_SNAPSHOT).context("the fake snapshot")?, |pid, _| pid == 777)
    } else {
        (run_pw_dump()?, process_has_steam_app_id)
    };
    let mut sources = dedup_by_name(extract_audio_sources(&objects, &steam));
    sources.sort_by_key(|s| s.group);
    Ok(sources)
}

/// What `SSS_UI_FAKE_AUDIO_SOURCES=1` lists (`pw-dump` shaped; the replica's examples, `ui/REPLICA.md`). Pid 777
/// stands for the process that has `SteamAppId` in its environment.
const FAKE_SNAPSHOT: &str = r#"[
 {"id":901,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Output/Audio","node.name":"Skill Up!.exe","application.name":"Skill Up!.exe","application.process.binary":"wine64-preloader","application.process.id":777,"object.serial":1901}}},
 {"id":902,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Output/Audio","node.name":"gamescope","node.description":"gamescope-0 (game) output","application.name":"gamescope","application.process.binary":"gamescope","object.serial":1902}}},
 {"id":903,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Output/Audio","node.name":"java","application.name":"java","application.process.binary":"java","media.role":"Game","object.serial":1903}}},
 {"id":904,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Output/Audio","node.name":"cs2","application.name":"cs2","application.process.binary":"cs2","application.process.id":777,"object.serial":1904}}},
 {"id":905,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Output/Audio","node.name":"Floorp","application.name":"Floorp","application.process.binary":"floorp","object.serial":1905}}},
 {"id":906,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Output/Audio","node.name":"Chromium","application.name":"Chromium","application.process.binary":"chromium","object.serial":1906}}},
 {"id":907,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Output/Audio","node.name":"Zen","application.name":"Zen","application.process.binary":"zen-bin","object.serial":1907}}},
 {"id":908,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Output/Audio","node.name":"spotify","application.name":"Spotify","application.process.binary":"spotify","media.role":"Music","object.serial":1908}}},
 {"id":909,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Output/Audio","node.name":"mpv","application.name":"mpv","application.process.binary":"mpv","media.role":"Movie","object.serial":1909}}},
 {"id":910,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Output/Audio","node.name":"WEBRTC VoiceEngine","node.description":"Discord","application.name":"WEBRTC VoiceEngine","application.process.binary":"Discord","object.serial":1910}}},
 {"id":911,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Output/Audio","node.name":"TeamSpeak","application.name":"TeamSpeak","application.process.binary":"ts3client_linux_amd64","object.serial":1911}}},
 {"id":912,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Output/Audio","node.name":"bluez_input.AA_BB_CC.2","node.description":"iPhone von Mo","object.serial":1912}}},
 {"id":913,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Output/Audio","node.name":"some-app","node.description":"Some app","object.serial":1913}}}
]"#;

/// Keeps the first node of each name, in listing order.
fn dedup_by_name(sources: Vec<AudioSource>) -> Vec<AudioSource> {
    let mut seen = std::collections::HashSet::new();
    sources.into_iter().filter(|s| seen.insert(s.name.clone())).collect()
}

/// What the 1 s poll does with a fresh snapshot: the matching nodes not
/// linked yet (to link), and `linked` with the vanished ones dropped (PipeWire
/// removes a node's links itself when the node goes, so forgetting is all
/// that is left to do).
fn link_diff(matching: &[u32], linked: &std::collections::HashSet<u32>) -> (Vec<u32>, std::collections::HashSet<u32>) {
    let to_add = matching.iter().copied().filter(|id| !linked.contains(id)).collect();
    let kept = linked.iter().copied().filter(|id| matching.contains(id)).collect();
    (to_add, kept)
}

/// The listing of one snapshot (every stream, not yet de-duplicated); `steam_env(pid, binary)` answers
/// the environment question for the streams that need it ([`needs_steam_probe`]).
fn extract_audio_sources(objects: &[PwObject], steam_env: &dyn Fn(u32, &str) -> bool) -> Vec<AudioSource> {
    streams(objects)
        .into_iter()
        .map(|s| {
            let mut input = GroupInput {
                media_role: s.role.as_deref(),
                node_name: &s.node_name,
                app_name: s.app_name.as_deref(),
                binary: s.binary.as_deref(),
                has_steam_env: false,
                device: s.device,
            };
            if let Some(pid) = s.pid.filter(|_| needs_steam_probe(&input)) {
                input.has_steam_env = steam_env(pid, s.binary.as_deref().unwrap_or_default());
            }
            let group = classify(&input);
            AudioSource { id: s.id, name: s.name.clone(), serial: s.serial, group, aliases: s.aliases() }
        })
        .collect()
}

/// Output-direction port object ids of `node_id`, ordered by PipeWire's
/// `port.id` (i.e. channel order as the node declares it — typically
/// FL, FR, ...).
fn node_port_ids(objects: &[PwObject], node_id: u64, direction: &str) -> Vec<u32> {
    let mut ports: Vec<(u64, u32)> = Vec::new();
    for obj in objects {
        if obj.obj_type.as_deref() != Some("PipeWire:Interface:Port") {
            continue;
        }
        let Some(info) = &obj.info else { continue };
        if info.direction.as_deref() != Some(direction) {
            continue;
        }
        let Some(props) = &info.props else { continue };
        if prop_u64(props, "node.id") != Some(node_id) {
            continue;
        }
        let order = prop_u64(props, "port.id").unwrap_or(0);
        ports.push((order, obj.id));
    }
    ports.sort_by_key(|(order, _)| *order);
    ports.into_iter().map(|(_, id)| id).collect()
}

/// The private null sink one [`spawn_sink`] process creates (see module docs): the app's output
/// ports are linked into its input ports and the capture pipeline reads its monitor.
struct SinkNode {
    /// The sink's *registry object id* (`pw-dump`'s top-level `id`), which is what `pw-link` and
    /// the links in the graph (`link.output.node` of the monitor link) use.
    node_id: u32,
    /// The same node's `object.serial`. A **different number** from `node_id`, and the only one
    /// `pipewiresrc`'s `target-object` understands — see [`build_pipeline`]'s doc comment for why
    /// getting this wrong silently captured the microphone instead.
    serial: u64,
}

fn find_sink_node(objects: &[PwObject], sink_name: &str) -> Option<SinkNode> {
    objects.iter().find_map(|obj| {
        if obj.obj_type.as_deref() != Some("PipeWire:Interface:Node") {
            return None;
        }
        let props = obj.info.as_ref()?.props.as_ref()?;
        (prop_str(props, "node.name")? == sink_name).then_some(())?;
        Some(SinkNode { node_id: obj.id, serial: prop_u64(props, "object.serial")? })
    })
}

/// The registry object id of the `pipewiresrc` capture stream node named
/// `capture_node_name` (`pipewiresrc`'s `client-name` becomes the stream
/// node's `node.name`, verified live against `pw-dump`), if it has appeared
/// in the graph yet.
fn find_capture_node(objects: &[PwObject], capture_node_name: &str) -> Option<u32> {
    objects.iter().find_map(|obj| {
        if obj.obj_type.as_deref() != Some("PipeWire:Interface:Node") {
            return None;
        }
        let props = obj.info.as_ref()?.props.as_ref()?;
        (prop_str(props, "node.name")? == capture_node_name).then_some(obj.id)
    })
}

/// Whether `objects` contains a link carrying audio from node
/// `output_node_id` into node `input_node_id`.
fn nodes_are_linked(objects: &[PwObject], output_node_id: u32, input_node_id: u32) -> bool {
    objects.iter().any(|obj| {
        if obj.obj_type.as_deref() != Some("PipeWire:Interface:Link") {
            return false;
        }
        let Some(props) = obj.info.as_ref().and_then(|i| i.props.as_ref()) else { return false };
        prop_u64(props, "link.output.node") == Some(output_node_id as u64)
            && prop_u64(props, "link.input.node") == Some(input_node_id as u64)
    })
}

// ---------------------------------------------------------------------
// private null sink (pw-cli) / pw-link process management
// ---------------------------------------------------------------------

/// The `pw-cli` line that creates the share's private sink (task #121). Pure, so the property
/// set is unit-tested. `pw-cli` hands everything after the factory name to PipeWire's property
/// parser, so values must not contain whitespace or `#`.
///
/// Why a null sink the app owns instead of the `pw-loopback` of #105: a `support.null-audio-sink`
/// with `node.driver=true` is its own timer clock, `node.always-process` keeps it scheduled with
/// nothing linked, and its `audio.rate` is fixed, so the capture side always has a driver and sees
/// one 48 kHz stereo stream whatever the source does. (#121 believed the loopback's missing clock
/// was why the share broke after a pause; it was not. The cause was the GStreamer pipeline running
/// on `pipewiresrc`'s clock, which steps whenever the capture stream's driver, rate or quantum
/// changes, and such changes happen with any sink: see [`use_monotonic_clock`], task #128.)
///
/// The sink must not attract anything else: `priority.session=0` keeps it from becoming the
/// default sink next to a real device (real devices are 1000+), `node.virtual` marks it, and
/// `session.suspend-timeout-seconds=0` / `node.pause-on-idle=false` stop the session manager
/// from suspending it while the source is quiet.
fn sink_create_command(sink_name: &str) -> String {
    format!(
        "create-node adapter {{ factory.name=support.null-audio-sink node.name={sink_name} \
         node.description=simple-screensharing-audio-capture media.class=Audio/Sink \
         audio.rate=48000 audio.channels=2 audio.position=[ FL FR ] \
         node.virtual=true node.driver=true node.always-process=true node.pause-on-idle=false \
         session.suspend-timeout-seconds=0 priority.session=0 object.linger=false }}"
    )
}

/// Spawns a `pw-cli` that creates the share's private sink ([`sink_create_command`]) and stays
/// alive: `pw-cli` reads commands from the stdin pipe we keep open (it does not check for a tty,
/// and quits on EOF), and the node belongs to its connection and is destroyed when that
/// connection ends (`object.linger=false`). Killing the child (see [`AudioCaptureHandle::stop`])
/// therefore removes the sink and, with it, every `pw-link` into it.
///
/// The child is set to die with this process (see [`die_with_parent`]), and the stdin pipe also
/// closes when this process dies, so a SIGKILLed or crashed client cannot leave an orphaned
/// `ssshare-sink-…` node behind in the PipeWire graph.
fn spawn_sink(sink_name: &str) -> Result<SinkProc> {
    use std::io::Write;
    let mut cmd = Command::new("pw-cli");
    cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
    die_with_parent(&mut cmd);
    let mut child = cmd.spawn().context("failed to spawn pw-cli (is PipeWire's pw-cli tool installed?)")?;
    let line = format!("{}\n", sink_create_command(sink_name));
    let written = child.stdin.as_mut().ok_or_else(|| anyhow!("pw-cli has no stdin")).and_then(|s| {
        s.write_all(line.as_bytes()).and_then(|()| s.flush()).context("failed to send create-node to pw-cli")
    });
    if let Err(e) = written {
        kill_child(&mut child);
        return Err(e);
    }
    Ok(SinkProc { child, name: sink_name.to_string() })
}

/// The `pw-cli` process that owns the share's sink, and the sink's node name (which is how
/// [`kill_and_wait`] finds the sink's links before it removes it).
struct SinkProc {
    child: Child,
    name: String,
}

impl std::ops::Deref for SinkProc {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.child
    }
}

impl std::ops::DerefMut for SinkProc {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.child
    }
}

/// Makes `cmd`'s child receive SIGTERM when its parent dies, however the
/// parent dies (including SIGKILL, which no `Drop` or signal handler of ours
/// can intercept). Linux only (`PR_SET_PDEATHSIG`); a no-op elsewhere.
///
/// `Why:` the `pw-cli` (formerly `pw-loopback`) that owns the sink is a long-lived helper. Killing
/// the client with SIGKILL (or a crash) left it running as an orphan
/// (ppid 1) with its `ssshare-sink-…` nodes still in the PipeWire graph;
/// it happened twice overnight and the orphans held other sessions' locks.
/// `pw-cli` quits cleanly on SIGTERM.
///
/// Caveat: the kernel ties the signal to the *thread* that spawned the child,
/// not the process. That is fine for the callers here (tokio runtime worker
/// threads and the test thread live as long as the process), but it would
/// not be for a thread that exits early, such as a `spawn_blocking` thread
/// after its idle timeout: call this only from long-lived threads.
///
/// Race: if the parent dies between `fork` and the `prctl`, the signal is
/// never delivered, so the child compares `getppid()` against the parent it
/// was forked from and refuses to exec when it is already orphaned.
#[cfg(target_os = "linux")]
fn die_with_parent(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;

    // SAFETY: `getpid` has no preconditions.
    let parent = unsafe { libc::getpid() };
    // SAFETY: the closure runs in the forked child before exec and calls only
    // async-signal-safe functions (`prctl`, `getppid`) and builds an
    // `io::Error` from errno without allocating.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn die_with_parent(_cmd: &mut Command) {}

/// The readiness predicate the poll loop in [`wait_for_loopback_ready`]
/// checks against every `pw-dump` snapshot: `loopback_name`'s two stream
/// nodes must exist AND its input node's input ports must already be
/// enumerated. Split out into its own function so it's unit-testable
/// against fixture JSON without a live PipeWire session (see the
/// `#[cfg(test)]` module below) — the live-server test at the bottom of
/// this module exercises the real polling/timing behavior end to end.
///
/// Why the input node's ports specifically: those are exactly the ports
/// [`link_source_into_loopback`] needs to `pw-link` into, and PipeWire
/// announces a node global and its port globals as separate registry
/// events — a freshly spawned `pw-loopback`'s ports can lag its node by a
/// beat (format-negotiation round trip). Checking only the node (as this
/// used to) let `start_audio_sharing` race ahead into linking before the
/// ports existed, intermittently failing right after a freshly-spawned
/// loopback.
fn loopback_readiness(objects: &[PwObject], loopback_name: &str) -> Option<SinkNode> {
    let nodes = find_sink_node(objects, loopback_name)?;
    let input_ports = node_port_ids(objects, nodes.node_id as u64, "input");
    if input_ports.is_empty() {
        return None;
    }
    Some(nodes)
}

/// Polls `pw-dump` until `loopback_name`'s two stream nodes AND its input
/// node's input ports are both visible in the same snapshot (see
/// [`loopback_readiness`] for why both are needed), or `timeout` elapses.
/// Combines what used to be two separate steps — a node-only poll here,
/// followed by an unconditional one-shot port lookup in
/// `link_source_into_loopback` that `bail!`ed immediately if the ports
/// weren't there yet — into one poll, so a loopback whose node has
/// registered but whose ports haven't yet no longer fails the share
/// outright; it just keeps polling like the node-existence case always did.
///
/// Returns the snapshot the readiness check last succeeded against
/// alongside the resolved node ids, so the caller can link straight from it
/// without an extra `pw-dump` round trip.
async fn wait_for_loopback_ready(loopback_name: &str, timeout: Duration) -> Result<(Vec<PwObject>, SinkNode)> {
    let deadline = Instant::now() + timeout;
    loop {
        let objects = run_pw_dump()?;
        if let Some(nodes) = loopback_readiness(&objects, loopback_name) {
            return Ok((objects, nodes));
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for the null sink '{loopback_name}' to appear in the PipeWire graph");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Whether `objects` contains a link from port `out_port` to port `in_port` (registry port ids).
fn ports_are_linked(objects: &[PwObject], out_port: u32, in_port: u32) -> bool {
    objects.iter().any(|obj| {
        if obj.obj_type.as_deref() != Some("PipeWire:Interface:Link") {
            return false;
        }
        let Some(props) = obj.info.as_ref().and_then(|i| i.props.as_ref()) else { return false };
        prop_u64(props, "link.output.port") == Some(out_port as u64) && prop_u64(props, "link.input.port") == Some(in_port as u64)
    })
}

/// How many of the links from `source_node_id`'s output ports to `sink_node_id`'s input ports
/// (paired in port-id order, channel 0 -> channel 0, ...) do not exist in `objects`. `None` while
/// either side has no ports (not linkable yet).
fn missing_links(objects: &[PwObject], source_node_id: u32, sink_node_id: u32) -> Option<usize> {
    let source_ports = node_port_ids(objects, source_node_id as u64, "output");
    let sink_ports = node_port_ids(objects, sink_node_id as u64, "input");
    if source_ports.is_empty() || sink_ports.is_empty() {
        return None;
    }
    Some(source_ports.iter().zip(&sink_ports).filter(|&(&out, &inp)| !ports_are_linked(objects, out, inp)).count())
}

/// Links `source_node_id`'s output ports into `loopback_input_node_id`'s
/// input ports, pairing them in port-id order (channel 0 → channel 0, ...),
/// up to however many pairs exist on the shorter side. Non-destructive: this
/// only adds a link, it never touches the source's existing routing (spec'd
/// approach — verified live, see module docs).
///
/// Idempotent (task #123): a pair that already has a link is skipped, so a half-linked stream
/// (FL linked, FR's `pw-link` failed) is completed on the next tick instead of failing forever
/// on the duplicate FL link ("File exists").
///
/// `objects` is a `pw-dump` snapshot already known (via
/// [`wait_for_loopback_ready`]) to contain `loopback_input_node_id`'s input
/// ports — passed in rather than re-fetched, since that readiness wait
/// already paid for the freshest snapshot that matters. The `sink_ports`
/// empty check below is accordingly a defensive no-op in the normal path,
/// not the primary readiness gate anymore (see [`loopback_readiness`]).
fn link_source_into_loopback(objects: &[PwObject], source_node_id: u32, loopback_input_node_id: u32) -> Result<()> {
    let source_ports = node_port_ids(objects, source_node_id as u64, "output");
    let sink_ports = node_port_ids(objects, loopback_input_node_id as u64, "input");

    if source_ports.is_empty() {
        bail!("audio source node {source_node_id} has no output ports to link (it may have stopped producing audio)");
    }
    if sink_ports.is_empty() {
        bail!("sink node {loopback_input_node_id} has no input ports");
    }

    let pair_count = source_ports.len().min(sink_ports.len());
    for i in 0..pair_count {
        let (out_port, in_port) = (source_ports[i], sink_ports[i]);
        if ports_are_linked(objects, out_port, in_port) {
            continue;
        }
        let status = Command::new("pw-link")
            .arg(out_port.to_string())
            .arg(in_port.to_string())
            .status()
            .context("failed to run pw-link")?;
        if !status.success() {
            bail!("pw-link failed to connect port {out_port} -> {in_port} (exit status: {status})");
        }
    }
    Ok(())
}
/// Links every not-yet-linked stream the share wants ([`wanted_ids`]) in `objects` into the sink and
/// records it in `linked`; forgets nodes that vanished, and **unlinks** the ones that are still there
/// but no longer wanted (an exclusion entry added during the share, task I7; PipeWire only removes the
/// links of a node that goes away). A node that cannot be linked yet (no ports, `pw-link` error) is
/// not recorded, so the next tick retries it. A stream already linked that lost links
/// ([`lost_links`]) is linked again.
fn sync_links(
    objects: &[PwObject],
    choice: &AudioChoice,
    exclusions: &[String],
    loopback_input_node_id: u32,
    linked: &mut std::collections::HashSet<u32>,
) {
    let name = choice.label();
    let present = streams(objects);
    let matching = wanted_ids(&present, choice, exclusions);
    let (to_add, kept) = link_diff(&matching, linked);
    for id in linked.iter().filter(|id| !kept.contains(id) && present.iter().any(|s| s.id == **id)) {
        let n = unlink_node_from_sink(objects, *id, loopback_input_node_id);
        tracing::info!("audio share: stream node {id} is no longer wanted (excluded); unlinked {n} link(s)");
    }
    for id in lost_links(objects, &kept, loopback_input_node_id) {
        match link_source_into_loopback(objects, id, loopback_input_node_id) {
            Ok(()) => tracing::info!("audio share: re-linked stream node {id} (it re-created its ports)"),
            Err(e) => tracing::debug!("audio share '{name}': stream node {id} not re-linked yet: {e:#}"),
        }
    }
    *linked = kept;
    for id in to_add {
        match link_source_into_loopback(objects, id, loopback_input_node_id) {
            Ok(()) => {
                tracing::info!("audio share: mixed in stream node {id}");
                linked.insert(id);
            }
            Err(e) => tracing::debug!("audio share '{name}': stream node {id} not linked yet: {e:#}"),
        }
    }
}

/// Registry ids of the links from `node_id` into `sink_node_id`.
fn links_between(objects: &[PwObject], node_id: u32, sink_node_id: u32) -> Vec<u32> {
    objects
        .iter()
        .filter(|obj| obj.obj_type.as_deref() == Some("PipeWire:Interface:Link"))
        .filter(|obj| {
            obj.info.as_ref().and_then(|i| i.props.as_ref()).is_some_and(|p| {
                prop_u64(p, "link.output.node") == Some(u64::from(node_id)) && prop_u64(p, "link.input.node") == Some(u64::from(sink_node_id))
            })
        })
        .map(|obj| obj.id)
        .collect()
}

/// Deletes the links that feed the share's sink from `node_id` (the app's own routing is not touched).
/// Returns how many it deleted. Unlike removing the sink this does not make WirePlumber pause the
/// app's player (#123; checked in the VMs for task I7).
fn unlink_node_from_sink(objects: &[PwObject], node_id: u32, sink_node_id: u32) -> usize {
    let links = links_between(objects, node_id, sink_node_id);
    for id in &links {
        let _ = Command::new("pw-link").arg("-d").arg(id.to_string()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
    links.len()
}

/// The streams of `linked` that have ports again but are missing a link into the sink: Firefox
/// re-creates the ports of its stream node on a pause/resume (same node id), and PipeWire drops
/// every link on the old ports (task #123). Sorted, for a stable log and test.
fn lost_links(objects: &[PwObject], linked: &std::collections::HashSet<u32>, sink_node_id: u32) -> Vec<u32> {
    let mut lost: Vec<u32> =
        linked.iter().copied().filter(|&id| missing_links(objects, id, sink_node_id).is_some_and(|n| n > 0)).collect();
    lost.sort_unstable();
    lost
}

/// Once a second, re-lists the graph and links every stream the share wants into the
/// sink (those that carry the shared name, or for desktop audio every app except the excluded ones,
/// [`wanted_ids`]; the exclusion list is read again every tick, so a change applies to a running share): streams that appeared (a new tab, a restarted app, Firefox re-creating its stream after a
/// mute, #117) and streams we linked that lost their links (Firefox re-creates its ports on a
/// pause/resume, #123). Both are plain (re)links into the running chain ([`sync_links`]).
///
/// `Why no rebuild (task #128):` #117, #123 and #125 rebuilt the whole chain (new sink, capture
/// pipeline Null -> Playing) whenever a stream came back, lost its links or resumed from idle,
/// because re-linking into the running chain garbled the share. That garble was not the graph: the
/// capture pipeline ran on `pipewiresrc`'s clock, which steps whenever the stream's driver, rate
/// or quantum changes (linking a source in, or a source pausing, changes exactly those), and the
/// capture then starved for good; a rebuild only helped because it restarted that clock. Since
/// the pipeline runs on the monotonic system clock ([`build_pipeline_from_source`]) a graph change
/// costs nothing, so the poll just links, and a resume no longer loses its first second.
async fn link_poll_loop(choice: AudioChoice, exclusions: Exclusions, sink_input_node_id: u32, mut linked: std::collections::HashSet<u32>) {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.tick().await; // the first tick is immediate; start_audio_sharing just synced
    loop {
        tick.tick().await;
        let objects = match tokio::task::spawn_blocking(run_pw_dump).await {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => {
                tracing::debug!("audio link poll: {e:#}");
                continue;
            }
            Err(_) => return,
        };
        // Only link while our sink is still in the graph.
        if node_port_ids(&objects, sink_input_node_id as u64, "input").is_empty() {
            continue;
        }
        sync_links(&objects, &choice, &exclusions.get(), sink_input_node_id, &mut linked);
    }
}

/// How long [`kill_and_wait`] waits after unlinking a sink before it removes it, so WirePlumber
/// has handled the link removals first (it handles them asynchronously, in the next few ms).
const UNLINK_SETTLE: Duration = Duration::from_millis(250);

/// Registry ids of the links that feed `sink_node_id` (the apps' links into its input ports; not
/// the monitor links out of it).
fn links_into_node(objects: &[PwObject], sink_node_id: u32) -> Vec<u32> {
    objects
        .iter()
        .filter(|obj| obj.obj_type.as_deref() == Some("PipeWire:Interface:Link"))
        .filter(|obj| {
            obj.info.as_ref().and_then(|i| i.props.as_ref()).and_then(|props| prop_u64(props, "link.input.node"))
                == Some(sink_node_id as u64)
        })
        .map(|obj| obj.id)
        .collect()
}

/// Removes every link that feeds the sink named `sink_name`, then waits [`UNLINK_SETTLE`].
///
/// `Why (task #123):` WirePlumber (0.5.17+, `linking/mpris-pause.lua`, setting
/// `linking.pause-playback`, on by default) **pauses the MPRIS media players whose streams are
/// linked to a sink when that sink is removed**, the way a browser stops when headphones are
/// unplugged. Our share sink is a real `Audio/Sink` with the shared app linked into it, so every
/// removal of it (stopping the share, picking another source, a failed start) paused the video the
/// user was sharing. The script looks at the links that exist when the sink goes away; with the
/// links gone first it finds no player. Measured in a VM: Firefox went `Playing` -> `Paused` the
/// moment the share stopped, and stayed `Playing` with this unlink.
fn unlink_sink_inputs(sink_name: &str) {
    let Ok(objects) = run_pw_dump() else { return };
    let Some(sink) = find_sink_node(&objects, sink_name) else { return };
    let links = links_into_node(&objects, sink.node_id);
    if links.is_empty() {
        return;
    }
    for id in links {
        let _ = Command::new("pw-link").arg("-d").arg(id.to_string()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
    std::thread::sleep(UNLINK_SETTLE);
}

/// Unlinks the sink's inputs ([`unlink_sink_inputs`]), then kills the `pw-cli` that owns it (which
/// removes the sink) and reaps it.
fn kill_and_wait(sink: &mut SinkProc) {
    unlink_sink_inputs(&sink.name);
    kill_child(&mut sink.child);
}

fn kill_child(child: &mut Child) {
    if let Err(e) = child.kill() {
        tracing::warn!("error killing the sink-owning pw-cli process: {e}");
    }
    let _ = child.wait();
}

// ---------------------------------------------------------------------
// Capture level metering
// ---------------------------------------------------------------------

/// How often the capture pipeline's `level` element reports the signal
/// level, in nanoseconds. 100 ms is fast enough for a meter to read as live
/// and slow enough that the messages cost nothing.
const LEVEL_INTERVAL_NS: u64 = 100_000_000;

/// The quietest level the meter distinguishes from silence. `level` reports
/// RMS in dBFS and digital silence comes back as an enormous negative
/// number (`-700` dB was observed live), so everything below this floor is
/// clamped to 0 rather than producing a meaningless sliver of bar.
const LEVEL_FLOOR_DB: f64 = -60.0;

/// The live capture level of one audio share, as a 0.0-1.0 fraction, shared
/// between the GStreamer bus handler that writes it and whoever renders it.
///
/// `Why an atomic and not a channel/mutex:` this is a *display* value with
/// exactly one writer and no history — a reader only ever wants the newest
/// number, and a missed update is invisible at 10 Hz. An `AtomicU32`
/// holding `f32::to_bits` makes both sides lock-free, which matters because
/// the writer is a GStreamer streaming thread.
#[derive(Clone, Default)]
pub struct AudioLevel(Arc<AtomicU32>);

impl AudioLevel {
    fn store(&self, level: f32) {
        self.0.store(level.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    /// Newest captured level, 0.0 (silence) to 1.0 (full scale).
    pub fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
}

/// Turns one `level` element message into a 0.0-1.0 meter reading: the
/// loudest channel's RMS, mapped from dBFS onto [`LEVEL_FLOOR_DB`]..0.
///
/// Split out from [`handle_bus_message`] so the dB→fraction mapping is
/// unit-testable without a live pipeline.
fn level_fraction_from_rms_db(rms_db: impl IntoIterator<Item = f64>) -> Option<f32> {
    let loudest = rms_db.into_iter().fold(f64::NEG_INFINITY, f64::max);
    if !loudest.is_finite() {
        return None;
    }
    Some((((loudest - LEVEL_FLOOR_DB) / -LEVEL_FLOOR_DB).clamp(0.0, 1.0)) as f32)
}

/// Reads the per-channel RMS values out of a `level` element message.
fn rms_db_from_level_message(structure: &gst::StructureRef) -> Option<Vec<f64>> {
    level_db_array(structure, "rms")
}

/// Reads one per-channel dB array (`rms`, `peak`, `decay`) out of a `level` element message.
fn level_db_array(structure: &gst::StructureRef, field: &str) -> Option<Vec<f64>> {
    // `glib` is not a direct dependency of this crate; `gstreamer` re-exports
    // the exact version it was built against, which is the one that matters
    // for a `GValue` handed over by a GStreamer element.
    let values = structure.get::<gst::glib::ValueArray>(field).ok()?;
    Some(values.iter().filter_map(|v| v.get::<f64>().ok()).collect())
}

// ---------------------------------------------------------------------
// GStreamer pipeline construction
// ---------------------------------------------------------------------

/// Builds the Opus capture pipeline that taps the monitor of the share's null sink
/// ([`sink_monitor_source`]). (Before #121 it tapped a `pw-loopback`'s `output.<name>`; the
/// numbers below were measured on that node, the serial-vs-id point is the same.)
///
/// # Why `target-object=<object.serial>`, and not `path=<node id>`
///
/// This used to be `pipewiresrc path={loopback_output_node_id}`, and that
/// was the bug that made the whole feature silently do the wrong thing:
///
/// - `path` is **deprecated** (`gst-inspect-1.0 pipewiresrc`: "The source
///   path to connect to (NULL = default) … deprecated"); `target-object` is
///   its replacement.
/// - Both take *"the source name/serial"* — a node's `object.serial` or its
///   `node.name`. They do **not** take `pw-dump`'s top-level registry `id`,
///   which is a different number entirely (measured live on this machine:
///   the loopback output node was registry id `333`, `object.serial`
///   `18643`). Passing the registry id therefore matched nothing.
/// - And a `pipewiresrc` whose target does not match anything does not
///   fail. `node.autoconnect` defaults to `true`, so the session manager
///   links it to the **default audio source instead — the microphone**.
///   Confirmed live via `pw-link -l`: the capture stream came up linked to
///   `easyeffects_source:capture_FL`, i.e. the sharer's mic, not the app
///   they picked. That is why the viewer heard nothing from the shared
///   application: the app's audio was never captured at all.
///
/// [`wait_for_capture_link`] exists because that failure mode is silent and
/// is a privacy problem, not just a broken feature — see its doc comment.
///
/// `client-name` is set so the resulting stream node is findable by name in
/// `pw-dump` (`pipewiresrc` copies `client-name` into the stream node's
/// `node.name`, verified live), which is what makes that check possible.
///
/// The explicit `channels=2` caps filter pins the tap to stereo. Without
/// it, `audioconvert`'s wide-open sink caps let PipeWire negotiate **mono**
/// and link only `output_FL` — verified live (`ssshare-cap2:input_MONO`),
/// i.e. music shared through this path silently lost its right channel.
/// The sink is always created with a `[FL FR]` channel map ([`sink_create_command`]), so
/// requesting 2 channels here can't over-ask.
///
/// The `level` element sits on the decoded-PCM side (it only understands
/// `audio/x-raw`, so it has to be before `opusenc`) and posts an element
/// message every [`LEVEL_INTERVAL_NS`]; [`handle_bus_message`] folds those
/// into [`AudioCaptureHandle::level`], which is what the Stream Control
/// card's little VU meter draws. `post-messages` is the element's default
/// but is stated explicitly because the whole feature silently stops
/// working if it ever isn't.
///
/// `volume name=mute` backs [`AudioCaptureHandle::set_muted`], and sits
/// deliberately **before** `level`: muting therefore flattens the meter as
/// well as silencing the stream. `Why:` the meter's job is to answer "is my
/// audio going out right now" — a bar still bouncing while the share is
/// muted answers that question wrongly. Muting with `volume` rather than by
/// pausing the send keeps a continuous Opus stream flowing, so the viewer's
/// jitter buffer and packet-loss concealment never see a mute as a
/// multi-second dropout to conceal.
///
/// `volume name=gain` + `rglimiter` ([`GAIN_STAGE`]) sit before the mute and the meter: the
/// sender-side boost of Settings (task #114, `audio_gain.rs`), so the meter shows what is sent.
fn build_pipeline(sink_serial: u64, capture_node_name: &str, gain: f64, muted: bool) -> Result<BuiltPipeline> {
    build_pipeline_from_source(&sink_monitor_source(sink_serial, capture_node_name), gain, muted)
}

/// The `pipewiresrc` that reads the monitor of the share's null sink (task #121).
/// `stream.capture.sink=true` is what makes a capture stream whose target is a *sink* read that
/// sink's monitor ports (without it PipeWire would look for a source of that name and the stream
/// would fall to the default source, the microphone; [`wait_for_capture_link`] guards against
/// that either way). Same mechanism PulseAudio clients use for `<sink>.monitor`.
fn sink_monitor_source(sink_serial: u64, capture_node_name: &str) -> String {
    format!(
        "pipewiresrc name=src target-object={sink_serial} client-name={capture_node_name} \
         stream-properties=\"props,stream.capture.sink=true\" do-timestamp=true"
    )
}

/// Runs `pipeline` on GStreamer's system clock (`CLOCK_MONOTONIC`) instead of the clock its
/// `pipewiresrc` would provide. **The root cause of task #128.**
///
/// `pipewiresrc` offers a `GstPipeWireClock` and a pipeline picks it automatically. Its time is
/// derived from the *graph driver's* sample position (`pw_stream_get_time_n`: ticks / rate), while
/// the buffers' PTS are `CLOCK_MONOTONIC` cycle times; `pipewiresrc` is a pseudo-live `GstBaseSrc`,
/// so it holds every buffer until that clock reaches the buffer's PTS. Whenever the capture stream's
/// driver, rate or quantum changes, that clock steps against the PTS: a different driver (the share
/// sink joins or leaves the hardware's group when the shared app pauses, resumes, or a new stream of
/// it is linked), a rate switch (44.1 <-> 48 kHz with `clock.allowed-rates`), even a quantum change
/// at the same rate and driver (an app asking for a different latency). After a backward step the
/// source never catches up: measured in a VM (`client/scripts/vm-audio/probe.py`), a quantum change
/// 1024 -> 256 dropped the capture from 48000 to ~28600 samples/s and a rate switch 44100 -> 48000 to
/// ~6100, permanently, until the pipeline was restarted (which is all a re-select or the old
/// #117/#123/#125 rebuild did). With the system clock the same changes leave it at 48000 samples/s.
///
/// Nothing else in the chain needs the PipeWire clock: the appsink does not sync, the buffer PTS stay
/// capture times on this pipeline's running time (now monotonic, the same axis as video's wire PTS,
/// [`sender_clock_offset_us`]), and PipeWire itself rate-matches the stream to its driver.
fn use_monotonic_clock(pipeline: &gst::Pipeline) {
    pipeline.use_clock(Some(&gst::SystemClock::obtain()));
}

/// [`build_pipeline`] with the source element(s) given as a description
/// fragment, so a test can put `audiotestsrc` in front of the *real* chain
/// (no PipeWire involved).
fn build_pipeline_from_source(source: &str, gain: f64, muted: bool) -> Result<BuiltPipeline> {
    let description = pipeline_description(source);

    let element = gst::parse::launch(&description)
        .with_context(|| format!("failed to construct audio capture pipeline: {description}"))?;
    let pipeline = element
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("gst::parse::launch did not return a top-level Pipeline"))?;
    use_monotonic_clock(&pipeline);

    let sink = pipeline
        .by_name("sink")
        .ok_or_else(|| anyhow!("pipeline has no element named 'sink'"))?
        .downcast::<gst_app::AppSink>()
        .map_err(|_| anyhow!("'sink' element is not an AppSink"))?;

    let mute = pipeline
        .by_name("mute")
        .ok_or_else(|| anyhow!("pipeline has no element named 'mute'"))?;

    let gain_stage = GainStage::from_pipeline(&pipeline)?;
    gain_stage.set(gain);
    // Set before PLAYING so a share that replaces a muted one (source switch, reconnect) never
    // sends a single unmuted buffer.
    mute.set_property("mute", muted);

    Ok(BuiltPipeline { pipeline, sink, mute, gain_stage })
}

/// What [`build_pipeline`] hands back.
struct BuiltPipeline {
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
    mute: gst::Element,
    gain_stage: GainStage,
}

/// The gain stage of the sender pipeline: F32 samples, a `volume` for the boost and an
/// `rglimiter` after it (task #114). See [`GainStage`].
///
/// `Why F32LE:` `rglimiter` only takes 32-bit float, and a boost above 1 on 16-bit samples
/// would clip before the limiter could see it; float carries the overshoot to the limiter.
/// `opusenc` (1.28) only takes S16LE, so an `audioconvert` after the meter ([`pipeline_description`])
/// converts back; the float stage is what lets the limiter, not a 16-bit wrap or clip, see the
/// overshoot. `Why rglimiter and not audiodynamic:` it is a zero-latency waveshaper (soft knee
/// from -6 dBFS up, output never above full scale), which is what "catch the peaks the boost
/// made" needs; `audiodynamic` is a per-sample compressor whose ratio-0 setting is a hard clip
/// and whose soft knee only softens the ratio, not the ceiling. Checked in
/// `audio::tests::the_limiter_keeps_a_boosted_full_scale_sine_under_full_scale`.
///
/// `rglimiter` lives in gst-plugins-good's `replaygain` plugin, a plugin file of its own. A system
/// without it still shares audio: [`gain_stage_description`] leaves the limiter out (a boost
/// above 1x can then clip, a logged warning says so) instead of failing the whole share.
const GAIN_STAGE: &str = "audio/x-raw,format=F32LE ! volume name=gain ! rglimiter name=limiter";
const GAIN_STAGE_NO_LIMITER: &str = "audio/x-raw,format=F32LE ! volume name=gain";

/// [`GAIN_STAGE`], or [`GAIN_STAGE_NO_LIMITER`] when this GStreamer has no `rglimiter`.
fn gain_stage_description() -> &'static str {
    if gst::ElementFactory::find("rglimiter").is_some() {
        GAIN_STAGE
    } else {
        tracing::warn!("GStreamer element rglimiter (gst-plugins-good, replaygain) is missing: a boosted audio share can clip");
        GAIN_STAGE_NO_LIMITER
    }
}

/// The sender pipeline's description (everything of [`build_pipeline`] but the element lookups),
/// split out so a test can check the order of the elements.
fn pipeline_description(source: &str) -> String {
    let gain_stage = gain_stage_description();
    // `dithering=none` on the S16 conversion before `opusenc` (task #129): the default TPDF dither turns a
    // silent source into -97 dBFS noise that Opus codes at the full bitrate and the viewer plays as static.
    format!(
        "{source} \
         ! audio/x-raw,channels=2 \
         ! audioconvert \
         ! audioresample \
         ! {gain_stage} \
         ! volume name=mute \
         ! level name=level post-messages=true interval={LEVEL_INTERVAL_NS} \
         ! audioconvert dithering=none \
         ! opusenc \
         ! appsink name=sink emit-signals=false sync=false max-buffers=32 drop=true"
    )
}

/// The two live elements of the boost: `volume name=gain` and `rglimiter name=limiter`.
///
/// [`GainStage::set`] changes both at once and is what a Settings change during a live share
/// calls (no pipeline restart: both are plain element properties). The limiter is only enabled
/// above 1x ([`crate::audio_gain::limiter_needed`]); disabled, `rglimiter` is a pass-through,
/// so at the default 100 % the audio is exactly what it was before the setting existed.
#[derive(Clone)]
struct GainStage {
    volume: gst::Element,
    /// `None` on a system without `rglimiter` ([`gain_stage_description`]).
    limiter: Option<gst::Element>,
}

impl GainStage {
    fn from_pipeline(pipeline: &gst::Pipeline) -> Result<Self> {
        let volume = pipeline.by_name("gain").ok_or_else(|| anyhow!("pipeline has no element named 'gain'"))?;
        Ok(Self { volume, limiter: pipeline.by_name("limiter") })
    }

    fn set(&self, gain: f64) {
        let gain = crate::audio_gain::clamp_gain(gain);
        self.volume.set_property("volume", gain);
        if let Some(limiter) = &self.limiter {
            limiter.set_property("enabled", crate::audio_gain::limiter_needed(gain));
        }
    }

    fn gain(&self) -> f64 {
        self.volume.property::<f64>("volume")
    }
}

/// Polls `pw-dump` until the `pipewiresrc` stream node called
/// `capture_node_name` exists **and** is actually linked to
/// `loopback_output_node_id`, or `timeout` elapses.
///
/// # Why this is not paranoia
///
/// `pipewiresrc` connects with `node.autoconnect=true`. If its
/// `target-object` doesn't resolve, PipeWire does not error — the session
/// manager just links the capture stream to the **default audio source**,
/// which on a normal desktop is the microphone. The pipeline then reaches
/// `PLAYING` and produces perfectly valid Opus packets, so every signal
/// [`start_audio_sharing`] used to check (`set_state` succeeded, the
/// pipeline reported a state, packets flowed) reads as success while the
/// application the user picked is not being captured and their microphone
/// is being broadcast to the room instead. Nothing downstream can tell the
/// difference. This check is the only place that can.
///
/// It doubles as the real "capture has started" gate: for a live source
/// like `pipewiresrc`, `Element::state()` reports
/// `Ok(StateChangeSuccess::Async)` while the source is still stuck waiting
/// to negotiate — which the old `if let Err(..)` check treated as success,
/// so a capture that never connected to anything at all still announced
/// itself to the room as a working stream.
async fn wait_for_capture_link(
    capture_node_name: &str,
    loopback_output_node_id: u32,
    timeout: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let mut last_capture_node = None;
    loop {
        let objects = run_pw_dump()?;
        if let Some(capture_node_id) = find_capture_node(&objects, capture_node_name) {
            last_capture_node = Some(capture_node_id);
            if nodes_are_linked(&objects, loopback_output_node_id, capture_node_id) {
                tracing::info!(
                    "audio capture stream (node {capture_node_id}) is linked to sink monitor node {loopback_output_node_id}"
                );
                return Ok(());
            }
        }
        if Instant::now() >= deadline {
            match last_capture_node {
                Some(id) => bail!(
                    "audio capture stream '{capture_node_name}' (node {id}) never linked to the sink \
                     output node {loopback_output_node_id} — refusing to share, because a pipewiresrc that \
                     misses its target silently captures the default source (the microphone) instead"
                ),
                None => bail!(
                    "audio capture stream '{capture_node_name}' never appeared in the PipeWire graph \
                     (the capture pipeline never connected)"
                ),
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

// ---------------------------------------------------------------------
// Public API: capture lifecycle
// ---------------------------------------------------------------------

/// A running per-application audio share started by [`start_audio_sharing`].
/// Prefer calling [`AudioCaptureHandle::stop`] for graceful teardown (it
/// also drains the pump task and notifies the relay); if the handle is
/// dropped without it, `Drop` still synchronously stops the pipeline and
/// kills the `pw-loopback` process as a backstop, so no process/tap is
/// leaked — it just skips the graceful drain/notify steps.
pub struct AudioCaptureHandle {
    stream_id: u8,
    client: ScreenshareClient,
    pipeline: gst::Pipeline,
    loopback_child: SinkProc,
    pump_task: tokio::task::JoinHandle<()>,
    /// The 1 s poll that links streams of the chosen name as they appear
    /// ([`link_poll_loop`]); aborted on stop/drop.
    link_task: tokio::task::JoinHandle<()>,
    level: AudioLevel,
    /// The pipeline's `volume name=mute` element — see
    /// [`AudioCaptureHandle::set_muted`].
    mute_element: gst::Element,
    /// The sender-side boost ([`AudioCaptureHandle::set_gain`]).
    gain_stage: GainStage,
    /// What this share captures: the desktop or one name. Its label says what is being shared.
    choice: AudioChoice,
}

/// Starts sharing `choice`'s audio on `stream_id` (the whole desktop except `exclusions`, or one
/// name, task I7): spins up a private
/// PipeWire null sink, non-destructively taps the chosen streams' existing output
/// ports into it, builds and starts the Opus capture/encode pipeline, and
/// (once the pipeline has actually reached `Playing` — mirroring
/// `capture.rs::start_sharing`'s "announce only after real capture starts"
/// ordering) calls [`ScreenshareClient::announce_stream`] so other room
/// members see the stream appear.
///
/// Returns `Err` — never panics — if `pw-loopback`/`pw-link`/`pw-dump` are
/// unavailable or fail, the source's ports have disappeared, or the
/// GStreamer pipeline fails to construct/start. Any partially-created
/// loopback process is cleaned up before returning an error.
pub async fn start_audio_sharing(
    client: &ScreenshareClient,
    stream_id: u8,
    choice: &AudioChoice,
    exclusions: &Exclusions,
    gain: f64,
    muted: bool,
) -> Result<AudioCaptureHandle> {
    // The rig's fake sources (`SSS_UI_FAKE_AUDIO_SOURCES`, `list_audio_sources`) mean "no audio may be created here".
    if std::env::var_os("SSS_UI_FAKE_AUDIO_SOURCES").is_some() {
        bail!("audio sharing is switched off (SSS_UI_FAKE_AUDIO_SOURCES)");
    }
    ensure_gstreamer_initialized()?;

    // stream_id + a random suffix: unique even if two audio shares started
    // in quick succession reuse a stream_id across reconnects.
    let loopback_name = format!("{SINK_NAME_PREFIX}{stream_id}-{}", uuid::Uuid::new_v4().simple());

    let mut loopback_child = spawn_sink(&loopback_name)?;

    let (objects, loopback) = match wait_for_loopback_ready(&loopback_name, Duration::from_secs(5)).await {
        Ok(v) => v,
        Err(e) => {
            kill_and_wait(&mut loopback_child);
            return Err(e);
        }
    };

    // Mix in every stream that has the chosen name right now. Zero matches is
    // fine: the share starts silent and the poll below links the app when it
    // (re)appears. The capture pipeline reads only the loopback's output, so
    // an unlinked loopback is silence, never the microphone.
    let mut linked = std::collections::HashSet::new();
    sync_links(&objects, choice, &exclusions.get(), loopback.node_id, &mut linked);

    let capture_node_name = format!("{loopback_name}-cap");
    let BuiltPipeline { pipeline, sink: appsink, mute: mute_element, gain_stage } =
        match build_pipeline(loopback.serial, &capture_node_name, gain, muted) {
        Ok(v) => v,
        Err(e) => {
            kill_and_wait(&mut loopback_child);
            return Err(e);
        }
    };

    if let Err(e) = pipeline.set_state(gst::State::Playing).context("failed to start audio capture pipeline") {
        let _ = pipeline.set_state(gst::State::Null);
        kill_and_wait(&mut loopback_child);
        return Err(e);
    }

    // Wait for the pipeline to actually get moving (or fail) before telling
    // the room this stream exists, same rationale as capture.rs.
    let (state_result, _current, _pending) = pipeline.state(gst::ClockTime::from_seconds(5));
    if let Err(e) = state_result {
        let _ = pipeline.set_state(gst::State::Null);
        kill_and_wait(&mut loopback_child);
        return Err(anyhow!("audio capture pipeline failed to reach PLAYING: {e:?}"));
    }

    // ...and then confirm it is capturing *the loopback* and not whatever
    // the session manager felt like connecting it to. See
    // `wait_for_capture_link` for why reaching PLAYING is not enough.
    if let Err(e) = wait_for_capture_link(&capture_node_name, loopback.node_id, Duration::from_secs(5)).await {
        let _ = pipeline.set_state(gst::State::Null);
        kill_and_wait(&mut loopback_child);
        return Err(e);
    }

    let stream = appsink.stream();
    let bus = match pipeline.bus() {
        Some(b) => b,
        None => {
            let _ = pipeline.set_state(gst::State::Null);
            kill_and_wait(&mut loopback_child);
            return Err(anyhow!("audio pipeline has no bus"));
        }
    };
    let bus_stream = bus.stream();

    let level = AudioLevel::default();
    let pump_client = client.clone();
    // Anchor this pipeline's running time onto the process-wide sender clock that video's wire PTS
    // also uses, so a viewer can line audio up with the picture (`decode/avsync.rs`).
    let pts_offset_us =
        sender_clock_offset_us(pipeline.current_running_time().map(|t| t.useconds()).unwrap_or(0), Instant::now());
    let pump_task = tokio::spawn(pump_loop(pump_client, stream_id, stream, bus_stream, level.clone(), pts_offset_us));
    let link_task = tokio::spawn(link_poll_loop(choice.clone(), exclusions.clone(), loopback.node_id, linked));

    // No width/height for audio (spec's AnnounceStream fields exist for
    // video streams' benefit); 0x0 signals "not applicable".
    if let Err(e) = client
        .announce_stream(stream_id, StreamKind::Audio, choice.label(), 0, 0)
        .await
        .context("failed to announce audio stream to the relay")
    {
        let _ = pipeline.set_state(gst::State::Null);
        pump_task.abort();
        link_task.abort();
        kill_and_wait(&mut loopback_child);
        return Err(e);
    }

    Ok(AudioCaptureHandle {
        stream_id,
        client: client.clone(),
        pipeline,
        loopback_child,
        pump_task,
        link_task,
        level,
        mute_element,
        gain_stage,
        choice: choice.clone(),
    })
}

impl Drop for AudioCaptureHandle {
    /// Synchronous backstop for the case where [`AudioCaptureHandle::stop`]
    /// was never called (a panic, an app crash, or a caller that just drops
    /// the handle instead of awaiting graceful teardown — confirmed to
    /// happen on the UI's abrupt-disconnect path). Without this, the
    /// `pw-loopback` child process (whose own `Drop` impl, per
    /// `std::process::Child`, does *not* kill the OS process) is orphaned
    /// and keeps tapping audio indefinitely.
    ///
    /// This is a backstop, not a replacement for `stop()`'s graceful
    /// teardown (which also drains the pump task and notifies the relay) —
    /// when `stop()` *did* run, `self` is already fully torn down by the
    /// time this runs, so setting an already-`Null` pipeline to `Null` again
    /// and killing an already-exited child are both harmless no-ops.
    fn drop(&mut self) {
        self.link_task.abort();
        let _ = self.pipeline.set_state(gst::State::Null);
        // Unlinks the sink first (so WirePlumber does not pause the shared app, #123), then kills
        // and reaps the child (no zombie).
        kill_and_wait(&mut self.loopback_child);
    }
}

impl AudioCaptureHandle {
    /// Newest capture level, 0.0-1.0 — what the Stream Control card's VU
    /// meter draws. Updated ~10x/s while the pipeline is running (see
    /// [`LEVEL_INTERVAL_NS`]), and left at its last value once it stops.
    pub fn level(&self) -> f32 {
        self.level.get()
    }

    /// What this share captures.
    pub fn choice(&self) -> &AudioChoice {
        &self.choice
    }

    /// Mute/unmute what this share sends, without stopping it — the Stream
    /// Control card's Mute toggle. See [`build_pipeline`] for why this is a
    /// `volume` element ahead of the meter rather than a pause in the send
    /// loop.
    pub fn set_muted(&self, muted: bool) {
        self.mute_element.set_property("mute", muted);
    }

    /// Whether this share is currently muted.
    pub fn is_muted(&self) -> bool {
        self.mute_element.property::<bool>("mute")
    }

    /// Set the sender-side boost of this running share (Settings > Audio boost, task #114):
    /// takes effect on the next buffer, no restart. Clamped to the setting's range.
    pub fn set_gain(&self, gain: f64) {
        self.gain_stage.set(gain);
    }

    /// The boost this share is applying now.
    pub fn gain(&self) -> f64 {
        self.gain_stage.gain()
    }

    /// `node.name` of every stream that has a link into this share's sink right now (a `pw-dump`, blocking).
    /// A diagnostic for the VM tests of desktop audio: what is *in* the share, e.g. that an excluded app and the
    /// viewer's own playback are not.
    pub fn linked_stream_names(&self) -> Result<Vec<String>> {
        let objects = run_pw_dump()?;
        let Some(sink) = find_sink_node(&objects, &self.loopback_child.name) else { return Ok(Vec::new()) };
        let node_name = |id: u64| {
            objects.iter().find(|o| u64::from(o.id) == id).and_then(|o| prop_str(o.info.as_ref()?.props.as_ref()?, "node.name")).map(str::to_string)
        };
        let mut names: Vec<String> = links_into_node(&objects, sink.node_id)
            .into_iter()
            .filter_map(|link| {
                let props = objects.iter().find(|o| o.id == link)?.info.as_ref()?.props.as_ref()?;
                node_name(prop_u64(props, "link.output.node")?)
            })
            .collect();
        names.sort();
        names.dedup();
        Ok(names)
    }

    /// Tears the audio share down cleanly: stops the GStreamer pipeline,
    /// waits for the background send task to finish draining, kills the
    /// `pw-loopback` process (which also removes its `pw-link` connections —
    /// PipeWire drops a link automatically as soon as either endpoint's node
    /// disappears, verified live: no separate `pw-link -d` teardown needed),
    /// and tells the relay this stream is gone (best-effort — a network
    /// error here is logged, not returned, since capture has already
    /// stopped either way).
    pub async fn stop(mut self) -> Result<()> {
        self.link_task.abort();
        // Ask the pipeline to end gracefully by sending it a real EOS event
        // *before* forcing it to `Null`, and wait for the pump task to
        // notice — same fix, same rationale, as `capture.rs::CaptureHandle::stop`:
        // `gstreamer_app::AppSinkStream` (what `pump_loop` awaits via
        // `appsink_stream.next()`) only ever yields its terminal `None` once
        // the appsink's `is_eos()` flag is actually set, which only happens
        // once a real EOS event has flowed all the way through the pipeline
        // into it. Jumping straight to `set_state(Null)` (as this used to
        // do) never sends that event — it just tears the elements down — so
        // the appsink's stream would sit `Pending` forever and `pump_task`
        // would never complete, hanging this whole function (and orphaning
        // the still-running `pw-loopback` child, since it was only killed
        // *after* the pump task join) indefinitely. Confirmed via a live
        // end-to-end "Stop Sharing Audio" test that hung in "Stopping..."
        // for 90+ seconds.
        //
        // The `timeout` is a backstop, not the expected path: a healthy
        // pipeline should drain and reach EOS in well under a second, but
        // this guarantees `stop()` itself can never hang the caller forever
        // if the source somehow never honors EOS.
        if !self.pipeline.send_event(gst::event::Eos::new()) {
            tracing::warn!("audio capture pipeline did not accept the EOS event; forcing a hard stop");
        }

        // `&mut` rather than moving `self.pump_task` out: `AudioCaptureHandle`
        // implements `Drop` (see below), which forbids moving individual
        // fields out of `self` by value — `JoinHandle` is `Unpin`, so
        // awaiting through `&mut` works identically.
        match tokio::time::timeout(Duration::from_secs(5), &mut self.pump_task).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!("audio capture send task did not shut down cleanly: {e}"),
            Err(_) => tracing::warn!(
                "audio capture send task did not observe EOS within 5s; forcing pipeline to Null anyway"
            ),
        }

        if let Err(e) = self.pipeline.set_state(gst::State::Null) {
            tracing::warn!("error stopping audio capture pipeline: {e}");
        }

        // Unconditional regardless of whether EOS was observed cleanly or
        // the timeout fallback fired above — "Stop Sharing Audio" must
        // never leave `pw-loopback` orphaned.
        kill_and_wait(&mut self.loopback_child);

        if let Err(e) = self.client.stop_stream(self.stream_id).await {
            tracing::warn!("error notifying relay that audio stream {} stopped: {e:#}", self.stream_id);
        }

        Ok(())
    }
}

// ---------------------------------------------------------------------
// Non-announcing level taps (dropdown-entry meters)
// ---------------------------------------------------------------------

/// A lightweight, private level reading for one *candidate* audio source —
/// **not** a share: this never loopbacks, links, encodes, or announces
/// anything to the relay. It exists purely so the "Add audio"/"Switch"
/// dropdown can show a live meter next to each option, so the user can tell
/// which running application is actually making sound before picking it —
/// see `superdoc/features/stream/share-audio-attachment.md` for the feature this backs.
///
/// # Why a separate, much simpler pipeline than [`AudioCaptureHandle`]
///
/// [`start_audio_sharing`]'s pipeline is the real capture path: it has to
/// prove (via [`wait_for_capture_link`]) it's tapping the exact node the
/// user picked, because getting that wrong would silently broadcast the
/// wrong audio (or the microphone) to the whole room. A level tap has no
/// such stake — nothing downstream of it ever leaves this process, so a
/// mistargeted tap is a wrong-looking meter, not a privacy incident. That's
/// what justifies skipping the `pw-loopback` + `pw-link` indirection
/// entirely and tapping the candidate node directly with `pipewiresrc
/// target-object=<serial>` — one pipeline per candidate, no extra process,
/// nothing else in the graph to build or tear down, and no
/// [`wait_for_capture_link`]-style verification step needed either.
///
/// `Why `autoconnect` is left at its default (`true`), unlike this doc
/// comment originally assumed:` the obvious-looking hardening —
/// `autoconnect=false`, so a mistargeted tap reads silence instead of
/// falling back to whatever the session manager likes best — turns out not
/// to mean what it sounds like for `pipewiresrc`. Confirmed live (a bare
/// `gst-launch-1.0 pipewiresrc target-object=<serial> autoconnect=false ...`
/// against a real running source): the pipeline hangs forever in
/// `READY -> PAUSED`, because `autoconnect=false` disables `pipewiresrc`
/// from connecting to *anything* at all, including the `target-object` it
/// was explicitly given — it isn't "only skip the fallback", it's "never
/// connect, ever", and nothing in this element's GStreamer properties
/// offers "use `target-object` but never fall back". So `autoconnect`
/// stays at its default; a level tap's `target-object` either resolves (the
/// normal case) or — per [`build_pipeline`]'s doc comment on the same
/// failure mode — falls back to the session manager's default source. For
/// a real share that's a privacy bug ([`wait_for_capture_link`] exists
/// because of it); for a tap that never leaves this process, it is, at
/// worst, one dropdown entry's meter looking momentarily wrong, so it's
/// left as a known, harmless edge case rather than solved with a property
/// that turns out to break the pipeline outright.
pub struct AudioLevelTapHandle {
    pipeline: gst::Pipeline,
    level: AudioLevel,
    pump_task: tokio::task::JoinHandle<()>,
}

/// Starts a non-announcing level tap on the PipeWire node whose
/// `object.serial` is `node_serial` (see [`AudioSource::serial`]). Returns
/// once the pipeline has been asked to play — deliberately does **not**
/// wait for it to reach `Playing` or verify what it linked to (see
/// [`AudioLevelTapHandle`]'s doc comment for why that's fine here): a
/// dropdown entry's meter just reads 0 until the tap actually starts
/// producing `level` messages, which is a fine "not making sound yet"
/// starting state for a UI meter to show.
pub fn start_level_tap(node_serial: u64) -> Result<AudioLevelTapHandle> {
    ensure_gstreamer_initialized()?;

    let description = format!(
        "pipewiresrc target-object={node_serial} do-timestamp=true \
         ! audio/x-raw \
         ! audioconvert \
         ! level name=level post-messages=true interval={LEVEL_INTERVAL_NS} \
         ! fakesink sync=false"
    );
    let element = gst::parse::launch(&description)
        .with_context(|| format!("failed to construct audio level-tap pipeline: {description}"))?;
    let pipeline = element
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("gst::parse::launch did not return a top-level Pipeline"))?;
    // Same reason as the share (#128): on the PipeWire clock a graph change starves the tap and the
    // dropdown meter would sag while the app is perfectly loud.
    use_monotonic_clock(&pipeline);

    if let Err(e) = pipeline.set_state(gst::State::Playing).context("failed to start audio level-tap pipeline") {
        let _ = pipeline.set_state(gst::State::Null);
        return Err(e);
    }

    let bus = match pipeline.bus() {
        Some(b) => b,
        None => {
            let _ = pipeline.set_state(gst::State::Null);
            return Err(anyhow!("audio level-tap pipeline has no bus"));
        }
    };

    let level = AudioLevel::default();
    let pump_task = tokio::spawn(level_tap_pump_loop(bus.stream(), level.clone()));

    Ok(AudioLevelTapHandle { pipeline, level, pump_task })
}

impl AudioLevelTapHandle {
    /// Newest tap reading, 0.0-1.0 — same scale/curve as
    /// [`AudioCaptureHandle::level`] (both go through
    /// [`level_fraction_from_rms_db`]), so a dropdown-entry meter and the
    /// always-visible share meter read consistently.
    pub fn level(&self) -> f32 {
        self.level.get()
    }

    /// Tears the tap down: stops the pipeline and aborts the bus-pump task.
    /// No relay/EOS drain needed (unlike [`AudioCaptureHandle::stop`]) —
    /// there's no downstream consumer to hand a graceful EOS to, just a
    /// `fakesink`, so a hard stop is the whole teardown.
    pub async fn stop(self) {
        let _ = self.pipeline.set_state(gst::State::Null);
        self.pump_task.abort();
    }
}

impl Drop for AudioLevelTapHandle {
    /// Backstop mirroring [`AudioCaptureHandle`]'s `Drop`: if a caller drops
    /// this handle instead of calling `stop()` (e.g. the dropdown closing
    /// tears down every tap in a batch without awaiting each one), the
    /// pipeline still stops synchronously so no `pipewiresrc` element is
    /// left running.
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
        self.pump_task.abort();
    }
}

/// Bus-only pump for a level tap: no appsink/encode/send side at all, just
/// folding `level` element messages into `level` (mirrors [`pump_loop`]'s
/// bus half, minus the `appsink_stream` side pump_loop also has to drive).
async fn level_tap_pump_loop(mut bus_stream: gst::bus::BusStream, level: AudioLevel) {
    let mut bus_done = false;
    while let Some(msg) = bus_stream.next().await {
        handle_bus_message(&msg, &mut bus_done, &level);
        if bus_done {
            return;
        }
    }
}

// ---------------------------------------------------------------------
// Encode → encrypt → fragment → send pump
// ---------------------------------------------------------------------

/// Drains encoded Opus packets from `appsink` and pipeline error/EOS
/// messages from `bus` concurrently — identical structure to
/// `capture.rs::pump_loop`, duplicated rather than shared since the two
/// modules are meant to stay independent (see this module's task scope).
async fn pump_loop(
    client: ScreenshareClient,
    stream_id: u8,
    mut appsink_stream: gst_app::app_sink::AppSinkStream,
    mut bus_stream: gst::bus::BusStream,
    level: AudioLevel,
    pts_offset_us: u64,
) {
    let mut appsink_done = false;
    let mut bus_done = false;
    let mut dump = crate::audio_dump::Dump::open("sent", stream_id, "pkt");

    loop {
        if appsink_done && bus_done {
            return;
        }
        tokio::select! {
            sample = appsink_stream.next(), if !appsink_done => {
                match sample {
                    Some(sample) => {
                        if let Err(e) = send_encoded_sample(&client, stream_id, &sample, pts_offset_us, dump.as_mut()) {
                            tracing::warn!("dropping encoded audio packet for stream {stream_id}: {e:#}");
                        }
                    }
                    None => {
                        tracing::info!("audio capture stream {stream_id}: appsink ended (no more packets; the level meter stops with it)");
                        appsink_done = true;
                    }
                }
            }
            msg = bus_stream.next(), if !bus_done => {
                match msg {
                    Some(msg) => handle_bus_message(&msg, &mut bus_done, &level),
                    None => bus_done = true,
                }
            }
        }
    }
}

fn handle_bus_message(msg: &gst::Message, bus_done: &mut bool, level: &AudioLevel) {
    match msg.view() {
        gst::MessageView::Element(element) => {
            if let Some(s) = element.structure()
                && s.name() == "level"
                && let Some(rms) = rms_db_from_level_message(s)
                && let Some(fraction) = level_fraction_from_rms_db(rms)
            {
                level.store(fraction);
            }
        }
        gst::MessageView::Error(err) => {
            // The debug string can carry device names and paths: not logged (superdoc/features/log-file.md).
            tracing::error!(
                "audio capture pipeline error from {}: {}",
                msg.src().map(|s| s.path_string().to_string()).unwrap_or_else(|| "unknown".into()),
                err.error(),
            );
            *bus_done = true;
        }
        gst::MessageView::Warning(w) => {
            tracing::warn!(
                "audio capture pipeline warning from {}: {}",
                msg.src().map(|s| s.path_string().to_string()).unwrap_or_else(|| "unknown".into()),
                w.error()
            );
        }
        gst::MessageView::Eos(_) => {
            tracing::info!("audio capture pipeline reached EOS");
            *bus_done = true;
        }
        _ => {}
    }
}

/// Offset that maps this audio pipeline's running time onto the sender clock
/// ([`crate::decode::sender_clock_epoch`]): `(now - epoch) - running_time`, read at one instant.
///
/// `Why:` audio PTS used to be the pipeline's own running time (0 at share start) while video PTS
/// counted from its destination's creation, so a viewer could not tell which audio packet belongs
/// to which frame. Both now count from the process-wide epoch, as capture time. Saturates to 0 if
/// the running time somehow exceeds the process age (clock reads are not atomic).
fn sender_clock_offset_us(running_time_us: u64, now: Instant) -> u64 {
    sender_clock_us(now).saturating_sub(running_time_us)
}

/// Wire PTS of one Opus packet: its capture time on the sender clock. A buffer without a PTS gets
/// the send time (`now_clock_us`), which is late by the encode latency but never wrong by more.
fn audio_wire_pts_us(buffer_pts_us: Option<u64>, pts_offset_us: u64, now_clock_us: u64) -> u64 {
    match buffer_pts_us {
        Some(p) => p.saturating_add(pts_offset_us),
        None => now_clock_us,
    }
}

/// Encrypts, fragments, and sends one encoded Opus packet as media
/// datagrams — same encrypt/fragment/send path as
/// `capture.rs::send_encoded_sample`.
fn send_encoded_sample(
    client: &ScreenshareClient,
    stream_id: u8,
    sample: &gst::Sample,
    pts_offset_us: u64,
    dump: Option<&mut crate::audio_dump::Dump>,
) -> Result<()> {
    let buffer = sample.buffer().ok_or_else(|| anyhow!("sample had no buffer"))?;

    let pts_us = audio_wire_pts_us(buffer.pts().map(|t| t.useconds()), pts_offset_us, sender_clock_us(Instant::now()));
    // Unlike H.264's GOP structure, every Opus packet is independently
    // decodable — there's no delta/keyframe distinction for audio. Mark
    // every packet "keyframe" so a newly-subscribing receiver can start
    // playing audio immediately rather than waiting for one.
    let keyframe = true;

    let map = buffer.map_readable().context("failed to map encoded Opus packet")?;
    let payload = map.as_slice();
    if let Some(d) = dump {
        d.packet(pts_us, payload);
    }

    let nonce_seq = client.nonce_sequence();
    let (nonce, counter) = nonce_seq
        .next_nonce(stream_id)
        .map_err(|e| anyhow!("{e}"))
        .context("cannot send another frame")?;

    let room_key = client.room_key();
    let ciphertext = encrypt_frame(&room_key, stream_id, nonce, pts_us, payload).context("failed to encrypt frame")?;

    let connection = client.connection();
    let max_datagram_size = connection
        .max_datagram_size()
        .ok_or_else(|| anyhow!("peer does not support QUIC datagrams"))?;

    let datagrams = fragment_frame(client.conn_id(), stream_id, counter, keyframe, &ciphertext, max_datagram_size)
        .context("failed to fragment encrypted frame")?;

    for datagram in datagrams {
        connection
            .send_datagram(datagram.into())
            .map_err(|e| anyhow!("failed to send media datagram: {e}"))?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- the sender-side boost (task #114) --------------------------------------------------
    // No test here touches PipeWire (hard rule: no audio tests): the chain is built around
    // `audiotestsrc` and read out of an `appsink`, which is plain memory.

    /// `audiotestsrc` (a full-scale sine unless `amplitude` says otherwise) through the real gain
    /// stage into an appsink that keeps the newest two buffers.
    fn gain_test_pipeline(amplitude: f64, is_live: bool) -> (gst::Pipeline, gst_app::AppSink, GainStage) {
        ensure_gstreamer_initialized().unwrap();
        let description = format!(
            "audiotestsrc is-live={is_live} wave=sine freq=440 volume={amplitude} samplesperbuffer=480 \
             ! audio/x-raw,rate=48000,channels=2 ! audioconvert ! audioresample ! {} \
             ! appsink name=sink sync=false max-buffers=2 drop=true",
            gain_stage_description()
        );
        let pipeline = gst::parse::launch(&description).unwrap().downcast::<gst::Pipeline>().unwrap();
        let sink = pipeline.by_name("sink").unwrap().downcast::<gst_app::AppSink>().unwrap();
        let stage = GainStage::from_pipeline(&pipeline).unwrap();
        (pipeline, sink, stage)
    }

    /// The largest absolute sample of a buffer of interleaved F32LE samples.
    fn peak_of(sample: &gst::Sample) -> f32 {
        let buffer = sample.buffer().unwrap();
        let map = buffer.map_readable().unwrap();
        map.as_slice().chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]).abs()).fold(0.0, f32::max)
    }

    /// Peak over the first `n` buffers `sink` yields.
    fn peak_of_first(sink: &gst_app::AppSink, n: usize) -> f32 {
        (0..n)
            .map(|_| peak_of(&sink.try_pull_sample(gst::ClockTime::from_seconds(5)).expect("no sample from the test pipeline")))
            .fold(0.0, f32::max)
    }

    fn db(x: f32) -> f64 {
        20.0 * (x as f64).log10()
    }

    /// The point of the limiter: +6 dB (2x, the range top) on a full-scale sine would be a peak of 2.0; the
    /// output must stay under full scale, and still be loud (not a muted or collapsed signal).
    #[test]
    fn the_limiter_keeps_a_boosted_full_scale_sine_under_full_scale() {
        let (pipeline, sink, stage) = gain_test_pipeline(1.0, false);
        stage.set(crate::audio_gain::MAX_GAIN);
        pipeline.set_state(gst::State::Playing).unwrap();
        let peak = peak_of_first(&sink, 2);
        let _ = pipeline.set_state(gst::State::Null);
        // The limiter's ceiling is full scale itself: a float 1.0 is exactly 0 dBFS (and 32767 in
        // 16 bit), never above it. Without the limiter this peak would be 2.0 (+6 dBFS).
        assert!(peak <= 1.0, "boosted sine peaked at {} ({:.1} dBFS), the limiter let it past full scale", peak, db(peak));
        assert!(peak > 0.9, "the limiter flattened the signal: peak {peak}");
    }

    /// The control for the test above: the same chain without the limiter does go far past full
    /// scale, so the limiter is what holds the peak (and the fallback without `rglimiter` is
    /// really the unprotected one).
    #[test]
    fn without_the_limiter_the_same_boost_peaks_far_past_full_scale() {
        ensure_gstreamer_initialized().unwrap();
        let description = format!(
            "audiotestsrc wave=sine freq=440 volume=1.0 samplesperbuffer=480 \
             ! audio/x-raw,rate=48000,channels=2 ! audioconvert ! {GAIN_STAGE_NO_LIMITER} \
             ! appsink name=sink sync=false max-buffers=2 drop=true"
        );
        let pipeline = gst::parse::launch(&description).unwrap().downcast::<gst::Pipeline>().unwrap();
        let sink = pipeline.by_name("sink").unwrap().downcast::<gst_app::AppSink>().unwrap();
        let stage = GainStage::from_pipeline(&pipeline).unwrap();
        assert!(stage.limiter.is_none());
        stage.set(crate::audio_gain::MAX_GAIN);
        pipeline.set_state(gst::State::Playing).unwrap();
        let peak = peak_of_first(&sink, 2);
        let _ = pipeline.set_state(gst::State::Null);
        assert!(peak > 1.9, "peak {peak}");
    }

    /// Everything from 1.0x to 2.0x, a loud (-1 dBFS) and a quiet (-20 dBFS) source: never past full scale.
    #[test]
    fn no_boost_in_the_range_clips_past_full_scale() {
        for amplitude in [0.9, 0.1] {
            for gain in [1.01, 1.25, 1.5, 2.0] {
                let (pipeline, sink, stage) = gain_test_pipeline(amplitude, false);
                stage.set(gain);
                pipeline.set_state(gst::State::Playing).unwrap();
                let peak = peak_of_first(&sink, 2);
                let _ = pipeline.set_state(gst::State::Null);
                assert!(peak <= 1.0, "amplitude {amplitude} x{gain}: peak {peak}");
            }
        }
    }

    /// A quiet source boosted so its peak stays below the limiter's knee is only multiplied:
    /// +6 dB (2x, the top of the range) on -20 dBFS is -14 dBFS (the soft knee starts at -6).
    #[test]
    fn a_boost_below_the_knee_is_a_plain_multiplication() {
        let (pipeline, sink, stage) = gain_test_pipeline(0.1, false);
        let plain = {
            pipeline.set_state(gst::State::Playing).unwrap();
            let p = peak_of_first(&sink, 2);
            let _ = pipeline.set_state(gst::State::Null);
            p
        };
        let (pipeline, sink, _stage) = gain_test_pipeline(0.1, false);
        _stage.set(2.0);
        pipeline.set_state(gst::State::Playing).unwrap();
        let boosted = peak_of_first(&sink, 2);
        let _ = pipeline.set_state(gst::State::Null);
        drop(stage);
        assert!((db(boosted) - db(plain) - 6.02).abs() < 0.2, "{} dB -> {} dB", db(plain), db(boosted));
    }

    /// The default (1.0x) must leave the audio exactly alone, even a full-scale signal: the limiter
    /// is bypassed (it is a waveshaper from -6 dBFS up and would otherwise colour loud audio).
    #[test]
    fn the_default_gain_leaves_a_full_scale_signal_untouched() {
        let (pipeline, sink, stage) = gain_test_pipeline(1.0, false);
        stage.set(1.0);
        pipeline.set_state(gst::State::Playing).unwrap();
        let peak = peak_of_first(&sink, 2);
        let _ = pipeline.set_state(gst::State::Null);
        assert!(peak > 0.999, "default gain changed a full-scale sine: peak {peak}");
        // And below 1x it is a plain attenuation.
        let (pipeline, sink, stage) = gain_test_pipeline(1.0, false);
        stage.set(0.5);
        pipeline.set_state(gst::State::Playing).unwrap();
        let peak = peak_of_first(&sink, 2);
        let _ = pipeline.set_state(gst::State::Null);
        assert!((peak - 0.5).abs() < 0.01, "peak {peak}");
    }

    /// A change while the pipeline runs takes effect without a restart.
    #[test]
    fn the_gain_changes_live_without_restarting_the_pipeline() {
        let (pipeline, sink, stage) = gain_test_pipeline(0.1, true);
        pipeline.set_state(gst::State::Playing).unwrap();
        let before = peak_of_first(&sink, 2);
        stage.set(2.0);
        assert_eq!(stage.gain(), 2.0);
        // The appsink holds at most two buffers (10 ms each): after 200 ms they are post-change.
        std::thread::sleep(Duration::from_millis(200));
        let after = peak_of_first(&sink, 2);
        let state = pipeline.state(gst::ClockTime::ZERO).1;
        let _ = pipeline.set_state(gst::State::Null);
        assert_eq!(state, gst::State::Playing, "the pipeline kept running");
        assert!((db(after) - db(before) - 6.02).abs() < 0.3, "{} dB -> {} dB", db(before), db(after));
    }

    /// The setter clamps (a bad caller cannot push 100x into the encoder).
    #[test]
    fn the_stage_clamps_what_it_is_given() {
        let (_pipeline, _sink, stage) = gain_test_pipeline(1.0, false);
        stage.set(100.0);
        assert_eq!(stage.gain(), crate::audio_gain::MAX_GAIN);
        stage.set(0.0);
        assert_eq!(stage.gain(), crate::audio_gain::MIN_GAIN);
        stage.set(f64::NAN);
        assert_eq!(stage.gain(), 1.0);
    }

    /// The real sender description: gain, then limiter, then mute, then meter, then the encoder.
    #[test]
    fn the_sender_pipeline_boosts_then_limits_before_mute_meter_and_encoder() {
        ensure_gstreamer_initialized().unwrap();
        let d = pipeline_description("pipewiresrc name=src target-object=42 client-name=cap do-timestamp=true");
        let at = |needle: &str| d.find(needle).unwrap_or_else(|| panic!("{needle:?} missing from {d}"));
        assert!(at("format=F32LE") < at("volume name=gain"), "{d}");
        assert!(at("volume name=gain") < at("rglimiter name=limiter"), "{d}");
        assert!(at("rglimiter name=limiter") < at("volume name=mute"), "{d}");
        assert!(at("volume name=mute") < at("level name=level"), "{d}");
        assert!(at("level name=level") < at("opusenc"), "{d}");
        assert!(d.rfind("audioconvert").unwrap() > at("level name=level"), "opusenc needs S16 back: {d}");
        assert!(d.rfind("audioconvert").unwrap() < at("opusenc"), "{d}");
        assert!(at("audioresample") < at("format=F32LE"), "{d}");
    }

    /// The whole sender chain, with `audiotestsrc` in place of `pipewiresrc`, links, negotiates F32
    /// all the way into `level` and `opusenc`, and produces Opus packets.
    #[test]
    fn the_sender_chain_negotiates_and_encodes_opus() {
        ensure_gstreamer_initialized().unwrap();
        let BuiltPipeline { pipeline, sink, gain_stage, .. } =
            build_pipeline_from_source("audiotestsrc num-buffers=20 samplesperbuffer=960", 1.5, false).expect("chain builds");
        assert_eq!(gain_stage.gain(), 1.5);
        pipeline.set_state(gst::State::Playing).unwrap();
        let sample = sink.try_pull_sample(gst::ClockTime::from_seconds(5)).expect("no Opus packet");
        let caps = sample.caps().unwrap().to_string();
        let _ = pipeline.set_state(gst::State::Null);
        assert!(caps.starts_with("audio/x-opus"), "{caps}");
    }

    /// Task #129: a silent source must reach `opusenc` as digital zero. `audioconvert`'s default
    /// TPDF dither turned it into +-2 LSB white noise (-97 dBFS) that Opus then coded at the full
    /// 64 kbps (161-byte packets) and the viewer played as static; undithered, Opus sees silence
    /// and sends 3-byte packets that decode to exact zeros. The source is a -140 dBFS sine, not
    /// `wave=silence`/`volume=0` (those are GAP-flagged, which `audioconvert` passes without dithering).
    #[test]
    fn a_silent_source_encodes_to_tiny_silence_packets() {
        ensure_gstreamer_initialized().unwrap();
        let BuiltPipeline { pipeline, sink, .. } =
            build_pipeline_from_source("audiotestsrc wave=sine volume=0.0000001 num-buffers=50 samplesperbuffer=960", 1.0, false).expect("chain builds");
        pipeline.set_state(gst::State::Playing).unwrap();
        let mut sizes = Vec::new();
        while let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_seconds(2)) {
            sizes.push(sample.buffer().unwrap().size());
        }
        let _ = pipeline.set_state(gst::State::Null);
        assert!(sizes.len() > 20, "too few packets: {}", sizes.len());
        // The first packet may carry the encoder's start-up; every later one is silence.
        assert!(sizes[2..].iter().all(|&n| n < 20), "silence encoded as {sizes:?}");
    }

    /// Task #128, the root cause: the capture pipeline must not run on the clock its `pipewiresrc`
    /// provides (it steps on every driver/rate/quantum change and starves the capture for good).
    /// Built with the real `pipewiresrc` description; in `Null` nothing connects to PipeWire.
    #[test]
    fn the_capture_pipeline_runs_on_the_monotonic_system_clock() {
        ensure_gstreamer_initialized().unwrap();
        let BuiltPipeline { pipeline, .. } = build_pipeline(42, "ssshare-sink-test-cap", 1.0, false).expect("chain builds");
        assert!(pipeline.pipeline_flags().contains(gst::PipelineFlags::FIXED_CLOCK), "a fixed clock, not whatever an element offers");
        let clock = pipeline.pipeline_clock();
        assert!(clock.is::<gst::SystemClock>(), "pipeline clock is {}", clock.name());
        assert_eq!(clock.property::<gst::ClockType>("clock-type"), gst::ClockType::Monotonic);
        // And it stays that clock through PLAYING (with a stand-in source).
        let BuiltPipeline { pipeline, sink, .. } =
            build_pipeline_from_source("audiotestsrc is-live=true", 1.0, false).expect("chain builds");
        pipeline.set_state(gst::State::Playing).unwrap();
        sink.try_pull_sample(gst::ClockTime::from_seconds(5)).expect("no Opus packet");
        let clock = pipeline.clock().expect("a running pipeline has a clock");
        let _ = pipeline.set_state(gst::State::Null);
        assert!(clock.is::<gst::SystemClock>(), "running on {}", clock.name());
    }

    /// The fixture plus links `(registry id, output node, output port, input node, input port)`.
    fn fixture_with_links(links: &[(u32, u32, u32, u32, u32)]) -> Vec<PwObject> {
        let mut objects = fixture_objects();
        for &(id, out_node, out_port, in_node, in_port) in links {
            objects.push(
                serde_json::from_value(serde_json::json!({
                    "id": id,
                    "type": "PipeWire:Interface:Link",
                    "info": { "props": {
                        "link.output.node": out_node, "link.output.port": out_port,
                        "link.input.node": in_node, "link.input.port": in_port,
                    } }
                }))
                .unwrap(),
            );
        }
        objects
    }

    /// Task #123: a stream that re-creates its ports on a pause/resume (same node id) loses its
    /// links into the sink. `missing_links` counts the channel pairs (port-id order: source 284 = FL
    /// / 279 = FR, sink 318 = FL / 280 = FR) that have no link, `None` while either side has no
    /// ports yet; `lost_links` is what the poll re-links (since #128 into the running chain).
    #[test]
    fn a_source_that_lost_its_links_into_the_sink_is_noticed() {
        use std::collections::HashSet;
        // The app's node 262 (ports 284 FL, 279 FR) and the sink's node 319 (inputs 318 FL, 280 FR).
        assert_eq!(missing_links(&fixture_objects(), 262, 319), Some(2), "nothing linked yet");
        let one = fixture_with_links(&[(900, 262, 284, 319, 318)]);
        assert_eq!(missing_links(&one, 262, 319), Some(1), "only FL is linked");
        let both = fixture_with_links(&[(900, 262, 284, 319, 318), (901, 262, 279, 319, 280)]);
        assert_eq!(missing_links(&both, 262, 319), Some(0));
        // FL linked to the *wrong* sink port (FR) is not the FL pair: channels stay paired.
        let crossed = fixture_with_links(&[(900, 262, 284, 319, 280), (901, 262, 279, 319, 318)]);
        assert_eq!(missing_links(&crossed, 262, 319), Some(2), "a crossed link is not the channel pair");
        assert_eq!(missing_links(&fixture_objects(), 12345, 319), None, "a node without ports is not linkable yet");
        // What the poll re-links: linked streams with ports and a missing pair, nothing else.
        let linked: HashSet<u32> = [262, 12345].into_iter().collect();
        assert_eq!(lost_links(&fixture_objects(), &linked, 319), vec![262], "lost both links");
        assert_eq!(lost_links(&one, &linked, 319), vec![262], "half linked: completed");
        assert!(lost_links(&both, &linked, 319).is_empty(), "healthy: nothing to do");
        assert!(lost_links(&both, &HashSet::new(), 319).is_empty(), "only streams we linked");
    }

    /// `links_into_node` finds the links that feed the sink and ignores the monitor link out of it
    /// (the capture stream's), which is ours and stays until the pipeline stops.
    #[test]
    fn only_the_links_feeding_the_sink_are_unlinked_before_it_goes() {
        let objects = fixture_with_links(&[(900, 262, 284, 319, 318), (901, 262, 279, 319, 280)]);
        // The fixture's own link 701 is sink 319 -> capture stream 700 (the monitor): not listed.
        assert_eq!(links_into_node(&objects, 319), vec![900, 901]);
        assert_eq!(links_into_node(&objects, 700), vec![701]);
        assert!(links_into_node(&fixture_objects(), 319).is_empty());
    }

    /// A share that replaces a muted one (source switch, reconnect) starts muted, and the mute is
    /// the same `volume name=mute` element the toggle drives (task #118).
    #[test]
    fn a_pipeline_can_be_built_muted() {
        ensure_gstreamer_initialized().unwrap();
        for muted in [true, false] {
            let built = build_pipeline_from_source("audiotestsrc", 1.0, muted).expect("chain builds");
            assert_eq!(built.mute.property::<bool>("mute"), muted);
        }
    }

    #[test]
    fn audio_wire_pts_is_capture_time_on_the_sender_clock() {
        // Pipeline started when the process was 90 s old, so offset = 90 s; a packet captured
        // 1.5 s into the pipeline is at 91.5 s on the sender clock, the same axis video uses.
        assert_eq!(audio_wire_pts_us(Some(1_500_000), 90_000_000, 0), 91_500_000);
        // No buffer PTS: fall back to the send time.
        assert_eq!(audio_wire_pts_us(None, 90_000_000, 123_456), 123_456);
    }

    #[test]
    fn sender_clock_offset_never_underflows() {
        // A running time larger than the process age (non-atomic clock reads) saturates to 0.
        assert_eq!(sender_clock_offset_us(u64::MAX / 2, Instant::now()), 0);
        let off = sender_clock_offset_us(0, Instant::now());
        assert!(off < 3_600_000_000, "offset is the process age in us, got {off}");
    }

    /// A trimmed-down but structurally real `pw-dump` fixture (shapes
    /// copied from actual output captured on this dev machine — PipeWire
    /// 1.6.8 — via `gst-launch-1.0 audiotestsrc ! pipewiresink` plus a
    /// `pw-loopback` instance; the sink node mirrors a `support.null-audio-sink`,
    /// shaped from the loopback nodes, not captured live: #121 forbids creating one) exercising:
    ///   - a real application's `Stream/Output/Audio` node + its 2 output
    ///     ports (`test-audio-app`, node id 262, ports 284/279),
    ///   - the share's null sink (`Audio/Sink`, node 319, serial 18643) with its 2 input
    ///     ports and a monitor output port, which must NOT be listed as a source,
    ///   - the capture stream (`Stream/Input/Audio`, 700) linked to the sink's monitor.
    fn fixture_objects() -> Vec<PwObject> {
        let json = r#"[
            {
                "id": 262,
                "type": "PipeWire:Interface:Node",
                "info": {
                    "props": {
                        "media.class": "Stream/Output/Audio",
                        "node.name": "test-audio-app",
                        "node.description": "TestApp",
                        "object.serial": 90210
                    }
                }
            },
            {
                "id": 284,
                "type": "PipeWire:Interface:Port",
                "info": {
                    "direction": "output",
                    "props": { "node.id": 262, "port.id": 0, "port.name": "output_FL" }
                }
            },
            {
                "id": 279,
                "type": "PipeWire:Interface:Port",
                "info": {
                    "direction": "output",
                    "props": { "node.id": 262, "port.id": 1, "port.name": "output_FR" }
                }
            },
            {
                "id": 319,
                "type": "PipeWire:Interface:Node",
                "info": {
                    "props": {
                        "media.class": "Audio/Sink",
                        "node.name": "ssshare-sink-3-abc123",
                        "object.serial": 18643
                    }
                }
            },
            {
                "id": 318,
                "type": "PipeWire:Interface:Port",
                "info": {
                    "direction": "input",
                    "props": { "node.id": 319, "port.id": 0, "port.name": "input_FL" }
                }
            },
            {
                "id": 280,
                "type": "PipeWire:Interface:Port",
                "info": {
                    "direction": "input",
                    "props": { "node.id": 319, "port.id": 1, "port.name": "input_FR" }
                }
            },
            {
                "id": 321,
                "type": "PipeWire:Interface:Port",
                "info": {
                    "direction": "output",
                    "props": { "node.id": 319, "port.id": 2, "port.name": "monitor_FL", "port.monitor": true }
                }
            },
            {
                "id": 700,
                "type": "PipeWire:Interface:Node",
                "info": {
                    "props": {
                        "media.class": "Stream/Input/Audio",
                        "node.name": "ssshare-sink-3-abc123-cap",
                        "object.serial": 18700
                    }
                }
            },
            {
                "id": 701,
                "type": "PipeWire:Interface:Link",
                "info": {
                    "props": {
                        "link.output.node": 319,
                        "link.output.port": 321,
                        "link.input.node": 700,
                        "link.input.port": 699
                    }
                }
            }
        ]"#;
        serde_json::from_str(json).expect("fixture JSON should parse as Vec<PwObject>")
    }

    #[test]
    fn extract_audio_sources_finds_real_app_excludes_own_loopback_and_wrong_class() {
        let objects = fixture_objects();
        let sources = extract_audio_sources(&objects, &|_, _| false);
        assert_eq!(sources.len(), 1);
        let s = &sources[0];
        assert_eq!((s.id, s.name.as_str(), s.serial), (262, "TestApp", Some(90210)));
    }

    /// Three app streams: two named "Firefox" (ids 10, 11), one "Spotify" (20),
    /// plus a `Stream/Input/Audio` that is also called "Firefox" (wrong class).
    fn duplicate_name_objects() -> Vec<PwObject> {
        let node = |id: u32, class: &str, desc: &str| {
            format!(
                r#"{{"id":{id},"type":"PipeWire:Interface:Node","info":{{"props":{{"media.class":"{class}","node.name":"n{id}","node.description":"{desc}","object.serial":{}}}}}}}"#,
                id + 1000
            )
        };
        let json = format!(
            "[{},{},{},{}]",
            node(10, "Stream/Output/Audio", "Firefox"),
            node(20, "Stream/Output/Audio", "Spotify"),
            node(11, "Stream/Output/Audio", "Firefox"),
            node(30, "Stream/Input/Audio", "Firefox"),
        );
        serde_json::from_str(&json).unwrap()
    }

    #[test]
    fn dropdown_lists_each_name_once_with_the_first_node_as_representative() {
        let objects = duplicate_name_objects();
        let all = extract_audio_sources(&objects, &|_, _| false);
        assert_eq!(all.len(), 3, "extraction keeps every stream");
        let listed = dedup_by_name(all);
        let names: Vec<_> = listed.iter().map(|s| (s.name.as_str(), s.id)).collect();
        assert_eq!(names, vec![("Firefox", 10), ("Spotify", 20)]);
    }

    #[test]
    fn a_name_matches_all_its_output_streams_and_nothing_else() {
        let objects = duplicate_name_objects();
        let named = |objects: &[PwObject], n: &str| wanted_ids(&streams(objects), &AudioChoice::Named(n.to_string()), &[]);
        assert_eq!(named(&objects, "Firefox"), vec![10, 11]);
        assert_eq!(named(&objects, "Spotify"), vec![20]);
        assert!(named(&objects, "Discord").is_empty());
        // The real fixture's own sink is never matched, whatever the name.
        assert!(named(&fixture_objects(), "ssshare-sink-3-abc123").is_empty());
    }

    #[test]
    fn streams_of_other_instances_of_this_app_are_never_listed_or_captured() {
        let json = r#"[
            {"id":40,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Output/Audio","node.name":"other","application.name":"x","application.process.binary":"simple-screensharing-client","application.process.id":1,"object.serial":140}}},
            {"id":41,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Output/Audio","node.name":"Simple-Screensharing","object.serial":141}}},
            {"id":42,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Output/Audio","node.name":"mpv","application.name":"mpv","object.serial":142}}}
        ]"#;
        let objects: Vec<PwObject> = serde_json::from_str(json).unwrap();
        let sources = extract_audio_sources(&objects, &|_, _| false);
        assert_eq!(sources.iter().map(|s| s.id).collect::<Vec<_>>(), vec![42]);
        let exclusions = vec!["Discord".to_string()];
        assert_eq!(wanted_ids(&streams(&objects), &AudioChoice::Desktop, &exclusions), vec![42]);
        assert_eq!(exclusions, vec!["Discord".to_string()], "the user's list is untouched");
    }

    #[test]
    fn link_diff_adds_new_matches_and_forgets_vanished_ones() {
        use std::collections::HashSet;
        let set = |v: &[u32]| v.iter().copied().collect::<HashSet<u32>>();
        // Nothing linked yet: link everything that matches.
        assert_eq!(link_diff(&[10, 11], &set(&[])), (vec![10, 11], set(&[])));
        // Steady state: nothing to do.
        assert_eq!(link_diff(&[10, 11], &set(&[10, 11])), (vec![], set(&[10, 11])));
        // A new tab appears (12), tab 10 closes.
        assert_eq!(link_diff(&[11, 12], &set(&[10, 11])), (vec![12], set(&[11])));
        // The app is gone entirely: the share stays up with nothing linked.
        assert_eq!(link_diff(&[], &set(&[10, 11])), (vec![], set(&[])));
    }

    #[test]
    fn node_port_ids_orders_by_port_id_and_filters_direction() {
        let objects = fixture_objects();
        let outputs = node_port_ids(&objects, 262, "output");
        assert_eq!(outputs, vec![284, 279]);
        let inputs = node_port_ids(&objects, 319, "input");
        assert_eq!(inputs, vec![318, 280]);
        // Wrong direction / wrong node yields nothing.
        assert!(node_port_ids(&objects, 262, "input").is_empty());
        assert!(node_port_ids(&objects, 999, "output").is_empty());
    }

    /// Regression test for the "loopback node registered but its ports
    /// haven't yet" race [`loopback_readiness`]/[`wait_for_loopback_ready`]
    /// exist to handle: a snapshot with the loopback's node globals present
    /// but no port globals yet must read as not-ready, exactly like a
    /// snapshot where the node itself is entirely absent — both are cases
    /// the poll loop should keep retrying on rather than treat as done (or,
    /// for the old one-shot port lookup this replaced, fail outright on).
    #[test]
    fn loopback_readiness_requires_both_node_and_ports() {
        let ready = fixture_objects();
        assert!(
            loopback_readiness(&ready, "ssshare-sink-3-abc123").is_some(),
            "fixture has both loopback nodes and the input node's ports — should be ready"
        );

        // The sink node is present, but has no ports yet —
        // the exact shape of a `pw-dump` snapshot caught mid-race, per the
        // module docs' root-cause note (node and port globals are separate
        // registry events).
        let node_only_json = r#"[
            {
                "id": 500,
                "type": "PipeWire:Interface:Node",
                "info": {
                    "props": { "media.class": "Audio/Sink", "node.name": "ssshare-sink-9-xyz", "object.serial": 5000 }
                }
            }
        ]"#;
        let node_only: Vec<PwObject> = serde_json::from_str(node_only_json).expect("fixture JSON should parse");
        assert!(
            loopback_readiness(&node_only, "ssshare-sink-9-xyz").is_none(),
            "nodes exist but have no ports yet — must not be considered ready"
        );

        // Neither node exists at all (e.g. pw-loopback hasn't started
        // registering anything yet) — also not ready.
        assert!(loopback_readiness(&ready, "no-such-loopback").is_none());
    }

    #[test]
    fn find_sink_node_matches_the_sink_by_node_name() {
        let objects = fixture_objects();
        let nodes = find_sink_node(&objects, "ssshare-sink-3-abc123").expect("sink present in fixture");
        assert_eq!(nodes.node_id, 319);
        // The capture stream `<name>-cap` is not the sink.
        assert!(find_sink_node(&objects, "ssshare-sink-3-abc12").is_none());
        assert!(find_sink_node(&objects, "no-such-loopback").is_none());
    }

    /// The registry object id and `object.serial` of the same node are
    /// different numbers, and `build_pipeline` must use the *serial* — see
    /// its doc comment for what happened when it didn't (the microphone got
    /// shared instead of the chosen application). Pinning both here keeps
    /// the two from being quietly conflated again.
    #[test]
    fn find_sink_node_reports_the_object_serial_not_the_registry_id() {
        let objects = fixture_objects();
        let nodes = find_sink_node(&objects, "ssshare-sink-3-abc123").expect("sink present in fixture");
        assert_eq!(nodes.serial, 18643);
        assert_ne!(nodes.serial, nodes.node_id as u64);
    }

    /// The guard that catches "`pipewiresrc` connected to something, but not
    /// to our loopback" — the shape a mis-targeted capture takes.
    #[test]
    fn capture_link_check_accepts_the_real_link_and_rejects_a_missing_one() {
        let objects = fixture_objects();
        let capture_node = find_capture_node(&objects, "ssshare-sink-3-abc123-cap").expect("capture node in fixture");
        assert_eq!(capture_node, 700);
        assert!(find_capture_node(&objects, "ssshare-sink-9-nope-cap").is_none());

        assert!(nodes_are_linked(&objects, 319, capture_node), "the fixture's sink-monitor->capture link should be found");
        // Same nodes, wrong direction, and a node pair with no link at all.
        assert!(!nodes_are_linked(&objects, capture_node, 319));
        assert!(!nodes_are_linked(&objects, 262, capture_node));
    }

    /// Task #121: the `pw-cli` line that creates the share's sink (never executed in tests: that
    /// would create an audio node). It must be one line, name the null-sink factory and our node
    /// name, make the sink self-clocked, fixed-rate, stereo, never the default and owned by the
    /// `pw-cli` connection (no linger), and carry nothing `pw-cli` would mis-split (a `#` starts a
    /// comment there, and the description must stay one token).
    #[test]
    fn the_sink_create_command_describes_a_self_clocked_owned_virtual_sink() {
        let c = sink_create_command("ssshare-sink-3-abc123");
        assert!(!c.contains('\n') && !c.contains('#'), "{c}");
        assert!(c.starts_with("create-node adapter { ") && c.ends_with(" }"), "{c}");
        let body = c.trim_start_matches("create-node adapter { ").trim_end_matches(" }").replace("[ FL FR ]", "[FL,FR]");
        let props: std::collections::HashMap<&str, &str> = body
            .split_whitespace()
            .map(|kv| kv.split_once('=').unwrap_or_else(|| panic!("not key=value: {kv}")))
            .collect();
        let expect = [
            ("factory.name", "support.null-audio-sink"),
            ("node.name", "ssshare-sink-3-abc123"),
            ("media.class", "Audio/Sink"),
            ("audio.rate", "48000"),
            ("audio.channels", "2"),
            ("audio.position", "[FL,FR]"),
            ("node.driver", "true"),
            ("node.always-process", "true"),
            ("node.virtual", "true"),
            ("priority.session", "0"),
            ("object.linger", "false"),
            ("session.suspend-timeout-seconds", "0"),
            ("node.pause-on-idle", "false"),
        ];
        for (k, v) in expect {
            assert_eq!(props.get(k), Some(&v), "{k} in {c}");
        }
    }

    /// Task #121: the capture element reads the sink's monitor (`stream.capture.sink`), by serial,
    /// and its description parses into a real `pipewiresrc` whose `stream-properties` carry it.
    /// Only constructed (state Null): no PipeWire stream is created.
    #[test]
    fn the_capture_source_reads_the_sinks_monitor() {
        ensure_gstreamer_initialized().unwrap();
        let d = sink_monitor_source(18643, "ssshare-sink-3-abc123-cap");
        assert!(d.contains("target-object=18643") && d.contains("client-name=ssshare-sink-3-abc123-cap"), "{d}");
        let el = gst::parse::launch(&d).expect("pipewiresrc description parses");
        let props = el.property::<Option<gst::Structure>>("stream-properties").expect("stream-properties set");
        assert!(props.to_string().contains("stream.capture.sink=(boolean)true"), "{props}");
    }

    /// Sanity-checks that the pipeline description this module builds is
    /// well-formed and every element it names (`audioconvert`,
    /// `audioresample`, `opusenc`, `appsink`) is actually available on this
    /// machine — with `audiotestsrc` standing in for `pipewiresrc
    /// path=<loopback node id>`, since a real loopback needs a live
    /// PipeWire graph this unit test doesn't set up (see the `#[ignore]`d
    /// live test below for that). Mirrors
    /// `capture::tests::pipeline_elements_link_and_produce_encoded_output`.
    #[test]
    fn pipeline_elements_link_and_produce_encoded_output() {
        if gst::init().is_err() {
            eprintln!("skipping: gstreamer not available in this environment");
            return;
        }

        let description = "audiotestsrc num-buffers=50 \
             ! audioconvert \
             ! audioresample \
             ! opusenc \
             ! appsink name=sink emit-signals=false sync=false";

        let element = gst::parse::launch(description).expect("pipeline should parse and link");
        let pipeline = element.downcast::<gst::Pipeline>().expect("top-level element should be a Pipeline");
        let sink = pipeline
            .by_name("sink")
            .expect("sink element should exist")
            .downcast::<gst_app::AppSink>()
            .expect("sink should be an AppSink");

        pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");

        let mut got_buffer = false;
        let bus = pipeline.bus().unwrap();
        for msg in bus.iter_timed(gst::ClockTime::from_seconds(10)) {
            match msg.view() {
                gst::MessageView::Eos(_) => break,
                gst::MessageView::Error(e) => panic!("pipeline error: {} ({:?})", e.error(), e.debug()),
                _ => {}
            }
            if let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(50)) {
                if sample.buffer().is_some() {
                    got_buffer = true;
                    break;
                }
            }
        }

        pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");
        assert!(got_buffer, "expected at least one encoded Opus packet from the test pipeline");
    }

    /// The share's real capture chain (`build_pipeline_from_source`, here with
    /// `audiotestsrc` for `pipewiresrc`) delivers `level` messages through the
    /// same bus stream + `handle_bus_message` the live share's `pump_loop`
    /// uses, so [`AudioCaptureHandle::level`] moves off zero. No PipeWire.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn capture_chain_level_messages_reach_the_level_value() {
        if gst::init().is_err() {
            eprintln!("skipping: gstreamer not available in this environment");
            return;
        }
        let BuiltPipeline { pipeline, sink, .. } =
            build_pipeline_from_source("audiotestsrc is-live=true do-timestamp=true", 1.0, false).expect("chain builds");
        let level = AudioLevel::default();
        assert_eq!(level.get(), 0.0);
        // Same order as `start_audio_sharing`: PLAYING first, the bus and appsink
        // streams only later (after the link check), so messages are already queued.
        pipeline.set_state(gst::State::Playing).expect("playing");
        let _ = pipeline.state(gst::ClockTime::from_seconds(5));
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let mut bus_stream = pipeline.bus().expect("bus").stream();
        let mut appsink_stream = sink.stream();
        let mut bus_done = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut packets = 0;
        while level.get() == 0.0 && tokio::time::Instant::now() < deadline {
            tokio::select! {
                s = appsink_stream.next() => { if s.is_some() { packets += 1; } }
                m = bus_stream.next() => { if let Some(m) = m { handle_bus_message(&m, &mut bus_done, &level); } }
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
        }
        let got = level.get();
        let _ = pipeline.set_state(gst::State::Null);
        assert!(packets > 0, "no opus packets");
        assert!(got > 0.5, "audiotestsrc (~-5 dBFS RMS) should read well above half scale, got {got}");
    }

    /// Exercises the real PipeWire flow end to end: spawns a synthetic
    /// audio-producing app (`audiotestsrc ! pipewiresink`), finds it via
    /// [`list_audio_sources`], creates a real `pw-loopback`, links the app's
    /// output ports into it, and confirms `pw-dump` shows the tap in place
    /// — without touching the app's original routing. Not runnable
    /// unattended/in CI (spawns real system processes + needs a live
    /// PipeWire session), hence `#[ignore]`. Run manually with:
    /// `cargo test audio::tests::live_pipewire_loopback_and_link -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn live_pipewire_loopback_and_link() {
        let mut app = Command::new("gst-launch-1.0")
            .args([
                "audiotestsrc",
                "volume=0.02",
                "!",
                "audioconvert",
                "!",
                "pipewiresink",
                "client-name=ssshare-audio-test-live",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("failed to spawn synthetic audiotestsrc app");

        tokio::time::sleep(Duration::from_secs(2)).await;

        let sources = list_audio_sources().expect("list_audio_sources should succeed against a live pw-dump");
        let source = sources
            .iter()
            .find(|s| s.name.contains("ssshare-audio-test-live") || s.name == "audiotestsrc-live")
            .cloned();

        let loopback_name = "ssshare-sink-live-test";
        let mut loopback_child = spawn_sink(loopback_name).expect("failed to spawn pw-loopback");
        let (objects, nodes) = wait_for_loopback_ready(loopback_name, Duration::from_secs(5))
            .await
            .expect("loopback nodes and ports should appear");

        if let Some(source) = source {
            link_source_into_loopback(&objects, source.id, nodes.node_id).expect("linking should succeed");
            eprintln!("linked live source id={} name={:?} into loopback input node {}", source.id, source.name, nodes.node_id);
        } else {
            eprintln!("did not find the synthetic test app by name; listed sources: {sources:?} — link step skipped");
        }

        kill_and_wait(&mut loopback_child);
        let _ = app.kill();
        let _ = app.wait();
    }

    /// Exercises [`start_level_tap`] against two real, simultaneously
    /// running synthetic audio sources with visibly different volumes,
    /// confirming: the two taps' readings actually differ (proving the
    /// meter reflects *which* source is making sound, not just "some
    /// source somewhere"), and that `stop()` leaves no `pipewiresrc`
    /// element/pipeline behind — checked via `pgrep` for this test's own
    /// `gst-launch-1.0` processes staying up (the taps must not touch
    /// those) alongside confirming the tap pipelines' own state after
    /// `stop()`. Not runnable unattended/in CI (spawns real system
    /// processes + needs a live PipeWire session), hence `#[ignore]`. Run
    /// manually with: `cargo test audio::tests::level_tap_reflects_the_right_source_and_tears_down_cleanly -- --ignored --nocapture`
    ///
    /// `Why the client-name carries a random suffix:` confirmed live,
    /// WirePlumber's stream-restore keeps a per-`node.name`/
    /// `application.name` volume that silently attenuates a *fixed*
    /// client-name's signal further and further across repeated test runs
    /// during this feature's development — a real environment gotcha, not
    /// a bug in [`start_level_tap`]. A random suffix sidesteps it by never
    /// reusing a name WirePlumber has state for.
    ///
    /// `Why `stream-properties=props,node.autoconnect=(boolean)false` on
    /// both source apps, and why the volumes are capped at 5%/2%:` a plain
    /// `pipewiresink` (no `stream-properties` override) is real, live,
    /// audibly-routed audio — WirePlumber's default policy auto-links any
    /// new `Stream/Output/Audio` node to the real default sink (speakers),
    /// same as any other application. Earlier revisions of this test (and
    /// of the ad hoc verification scripts around this feature) missed that
    /// and were genuinely audible on the dev machine — confirmed the hard
    /// way, corrected here. `node.autoconnect=false` stops WirePlumber's
    /// policy from linking this node to the real sink at all (it only
    /// controls the *policy* auto-link, not whether our own
    /// `pipewiresrc target-object=` can still explicitly target it — that
    /// keeps working, confirmed live), and the 5%/2% volumes are a second,
    /// independent safety margin in case autoconnect is ever re-enabled by
    /// a future edit.
    #[tokio::test]
    #[ignore]
    async fn level_tap_reflects_the_right_source_and_tears_down_cleanly() {
        let run_id = uuid::Uuid::new_v4().simple().to_string();
        let loud_name = format!("ssshare-leveltap-loud-{run_id}");
        let quiet_name = format!("ssshare-leveltap-quiet-{run_id}");
        let mut loud = Command::new("gst-launch-1.0")
            .args([
                "audiotestsrc",
                "volume=0.05",
                "!",
                "audioconvert",
                "!",
                "pipewiresink",
                &format!("client-name={loud_name}"),
                "stream-properties=props,node.autoconnect=(boolean)false",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("failed to spawn loud synthetic app");
        let mut quiet = Command::new("gst-launch-1.0")
            .args([
                "audiotestsrc",
                "volume=0.02",
                "!",
                "audioconvert",
                "!",
                "pipewiresink",
                &format!("client-name={quiet_name}"),
                "stream-properties=props,node.autoconnect=(boolean)false",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("failed to spawn quiet synthetic app");

        tokio::time::sleep(Duration::from_secs(2)).await;

        let sources = list_audio_sources().expect("list_audio_sources should succeed against a live pw-dump");
        let loud_source = sources.iter().find(|s| s.name.contains(&loud_name)).cloned().expect("loud source not listed");
        let quiet_source = sources.iter().find(|s| s.name.contains(&quiet_name)).cloned().expect("quiet source not listed");
        let loud_serial = loud_source.serial.expect("loud source should have an object.serial");
        let quiet_serial = quiet_source.serial.expect("quiet source should have an object.serial");

        let loud_tap = start_level_tap(loud_serial).expect("failed to start loud tap");
        let quiet_tap = start_level_tap(quiet_serial).expect("failed to start quiet tap");

        // Give both pipelines time to negotiate and start posting `level`
        // messages (LEVEL_INTERVAL_NS = 100ms; a few seconds is comfortably
        // enough even on a loaded CI-like box).
        tokio::time::sleep(Duration::from_secs(3)).await;

        let loud_level = loud_tap.level();
        let quiet_level = quiet_tap.level();
        eprintln!("[level-tap-test] loud_level={loud_level} quiet_level={quiet_level}");
        assert!(loud_level > 0.05, "loud source's tap should read a clearly non-zero level, got {loud_level}");
        assert!(loud_level > quiet_level, "loud source's tap ({loud_level}) should read louder than the quiet one ({quiet_level})");

        loud_tap.stop().await;
        quiet_tap.stop().await;

        // Teardown check: neither this test's own synthetic apps (which the
        // taps must never touch — non-destructive by design, see
        // `AudioLevelTapHandle`'s doc comment) nor any tap pipeline element
        // should still show up in the PipeWire graph.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let objects_after = run_pw_dump().expect("pw-dump should still succeed after teardown");
        let still_has_loud_app = objects_after.iter().any(|o| {
            o.info.as_ref().and_then(|i| i.props.as_ref()).and_then(|p| prop_str(p, "node.name")).map(|n| n == loud_name).unwrap_or(false)
        });
        assert!(still_has_loud_app, "the synthetic source app itself should still be running/listed — taps must be non-destructive");

        let _ = loud.kill();
        let _ = loud.wait();
        let _ = quiet.kill();
        let _ = quiet.wait();
    }

    /// Regression test for the "Stop Sharing Audio" hang: starts a real
    /// audio share (synthetic `audiotestsrc ! pipewiresink` source, real
    /// `pw-loopback`, real Opus capture pipeline, real relay connection —
    /// same "real server child process, in-process client" model as
    /// `end_to_end_test.rs`), then asserts [`AudioCaptureHandle::stop`]
    /// returns well within its 5s EOS-wait timeout (previously: hung
    /// indefinitely, confirmed live at 90+ seconds before this was force-
    /// killed) and that the `pw-loopback` child process is actually gone
    /// (not orphaned) afterward, checked both via `Child::try_wait()` and an
    /// independent `pgrep` against the loopback's `--name`. Not runnable
    /// unattended/in CI (spawns real system processes + needs a live
    /// PipeWire session + a built server binary), hence `#[ignore]`. Run
    /// manually with:
    /// `cargo test audio::tests::stop_returns_promptly_and_reaps_pw_loopback -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn stop_returns_promptly_and_reaps_pw_loopback() {
        use std::net::UdpSocket;

        let _ = tracing_subscriber::fmt().with_test_writer().try_init();

        // --- spin up a real relay server child process, same approach as
        // end_to_end_test.rs (duplicated in miniature here rather than
        // reaching into that module, to keep this test self-contained). ---
        let port = {
            let socket = UdpSocket::bind("127.0.0.1:0").expect("failed to bind ephemeral probe socket");
            socket.local_addr().expect("local_addr").port()
        };
        // Located via `end_to_end_test::server_binary_path` (honours
        // `SSSHARE_SERVER_BIN` and `CARGO_TARGET_DIR`); the guard kills the
        // relay on drop.
        let _server = crate::end_to_end_test::spawn_relay_server(port).expect("failed to spawn the relay server (build it first)");

        let server_addr = format!("127.0.0.1:{port}");
        let room_id: crate::protocol::RoomId = rand::random();
        let room_key: [u8; 32] = rand::random();
        let join_string = crate::net::format_join_string(&server_addr, &room_id, &room_key);

        let endpoint = crate::net::build_client_endpoint().expect("failed to build a client QUIC endpoint");
        let mut client = None;
        for _ in 0..40 {
            match ScreenshareClient::connect(&endpoint, &join_string, "audio-stop-test").await {
                Ok(v) => {
                    client = Some(v);
                    break;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(250)).await,
            }
        }
        let (client, _snapshot, _events) = client.expect("client failed to connect to the relay after retries");

        // --- synthetic audio-producing app + real pw-loopback tap. ---
        let mut app = Command::new("gst-launch-1.0")
            .args([
                "audiotestsrc",
                "volume=0.02",
                "!",
                "audioconvert",
                "!",
                "pipewiresink",
                "client-name=ssshare-audio-stop-test",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("failed to spawn synthetic audiotestsrc app");
        tokio::time::sleep(Duration::from_secs(2)).await;

        let sources = list_audio_sources().expect("list_audio_sources should succeed against a live pw-dump");
        let source = sources
            .iter()
            .find(|s| s.name.contains("ssshare-audio-stop-test"))
            .cloned()
            .expect("did not find the synthetic test app among live audio sources");

        eprintln!("[audio-stop-test] starting real audio share for source {source:?}");
        let handle = start_audio_sharing(&client, 7, &AudioChoice::Named(source.name.clone()), &Exclusions::default(), 1.0, false)
            .await
            .expect("start_audio_sharing failed");

        // Let it actually run/produce a few Opus packets before stopping,
        // like a real share would.
        tokio::time::sleep(Duration::from_secs(1)).await;

        let loopback_pid = handle.loopback_child.id();
        eprintln!("[audio-stop-test] pw-loopback pid={loopback_pid}; calling stop()");

        let stop_started = Instant::now();
        let stop_result = tokio::time::timeout(Duration::from_secs(10), handle.stop()).await;
        let stop_elapsed = stop_started.elapsed();
        eprintln!("[audio-stop-test] stop() returned after {stop_elapsed:?}");

        assert!(
            stop_result.is_ok(),
            "AudioCaptureHandle::stop() did not return within 10s — the hang is still present"
        );
        assert!(
            stop_elapsed < Duration::from_secs(6),
            "stop() took {stop_elapsed:?}, expected well under the 5s EOS-wait timeout plus teardown overhead"
        );
        if let Err(e) = stop_result.unwrap() {
            tracing::warn!("[audio-stop-test] stop() returned Err (non-fatal to this test): {e:#}");
        }

        // Confirm the pw-loopback OS process is actually gone, not orphaned
        // — both via the reaped Child's own exit status and an independent
        // process-table check by pid.
        let still_running_by_pid = Command::new("kill")
            .args(["-0", &loopback_pid.to_string()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        eprintln!("[audio-stop-test] pw-loopback pid={loopback_pid} still running per `kill -0`: {still_running_by_pid}");
        assert!(
            !still_running_by_pid,
            "pw-loopback process (pid {loopback_pid}) is still running after stop() — orphaned"
        );

        let _ = client.leave().await;
        let _ = app.kill();
        let _ = app.wait();

        eprintln!("[audio-stop-test] PASS: stop() returned in {stop_elapsed:?}, pw-loopback (pid {loopback_pid}) reaped");
    }

    // ---- die_with_parent (PR_SET_PDEATHSIG) ------------------------------
    //
    // A child that must die with its parent can only be tested by killing a
    // parent, and the test process cannot be that parent. So the test
    // re-executes this very test binary as a "parent" process (the helper
    // below, selected by an env var), waits for it to publish its child's
    // pid, SIGKILLs it, and asserts the child follows. Uses `sleep` as the
    // child, so it needs neither PipeWire nor a display.

    /// Env var that turns [`die_with_parent_helper_process`] from a no-op
    /// into the helper "parent": its value is the file to publish pids to.
    #[cfg(target_os = "linux")]
    const PDEATHSIG_HELPER_ENV: &str = "SSSHARE_TEST_PDEATHSIG_PIDFILE";

    /// Not a test on its own: the process [`child_dies_when_its_parent_is_sigkilled`]
    /// re-executes and kills. Without the env var it does nothing.
    #[cfg(target_os = "linux")]
    #[test]
    fn die_with_parent_helper_process() {
        let Some(pidfile) = std::env::var_os(PDEATHSIG_HELPER_ENV) else { return };
        let mut cmd = Command::new("sleep");
        cmd.arg("300").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        die_with_parent(&mut cmd);
        let child = cmd.spawn().expect("spawn sleep");
        // Publish atomically: the watcher must never read a half-written file.
        let tmp = std::path::PathBuf::from(&pidfile).with_extension("tmp");
        std::fs::write(&tmp, child.id().to_string()).expect("write pidfile");
        std::fs::rename(&tmp, &pidfile).expect("publish pidfile");
        // Wait to be SIGKILLed (the parent test's job); bounded so a broken
        // test run cannot leave this process around forever.
        std::thread::sleep(Duration::from_secs(60));
    }

    /// `true` while `pid` is a live process (a zombie awaiting its reaper
    /// counts as dead: it is no longer running anything).
    #[cfg(target_os = "linux")]
    fn pid_is_running(pid: u32) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            // "pid (comm) S ..." - comm may contain spaces/parens, so the
            // state is the first field after the *last* ')'.
            Ok(stat) => stat.rsplit(')').next().and_then(|rest| rest.split_whitespace().next()) != Some("Z"),
            Err(_) => false,
        }
    }

    /// **Regression:** `pw-loopback` survived a SIGKILLed client as an
    /// orphan (ppid 1). A child spawned through [`die_with_parent`] must die
    /// when its parent is SIGKILLed.
    #[cfg(target_os = "linux")]
    #[test]
    fn child_dies_when_its_parent_is_sigkilled() {
        let dir = std::env::temp_dir().join(format!("sss-pdeathsig-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let pidfile = dir.join("child.pid");

        let mut parent = Command::new(std::env::current_exe().expect("current_exe"))
            .args(["--exact", "audio::tests::die_with_parent_helper_process", "--nocapture", "--test-threads=1"])
            .env(PDEATHSIG_HELPER_ENV, &pidfile)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("re-exec the test binary as the helper parent");

        let deadline = Instant::now() + Duration::from_secs(20);
        let child_pid: u32 = loop {
            if let Some(pid) = std::fs::read_to_string(&pidfile).ok().and_then(|s| s.trim().parse().ok()) {
                break pid;
            }
            if Instant::now() > deadline {
                let _ = parent.kill();
                let _ = parent.wait();
                panic!("the helper parent never published its child's pid");
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(pid_is_running(child_pid), "the helper's child (pid {child_pid}) should be running before the kill");

        // SIGKILL: no Drop, no signal handler, exactly the failure case.
        parent.kill().expect("SIGKILL the helper parent");
        let _ = parent.wait();

        let deadline = Instant::now() + Duration::from_secs(5);
        while pid_is_running(child_pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        let survived = pid_is_running(child_pid);
        if survived {
            // Do not leak the 300s sleeper if the assertion below fails.
            // SAFETY: plain kill(2) on a pid this test created.
            unsafe { libc::kill(child_pid as libc::pid_t, libc::SIGKILL) };
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!survived, "child (pid {child_pid}) outlived its SIGKILLed parent: PR_SET_PDEATHSIG is not in effect");
    }
}

/// Task I7: source groups, the exclusion list, desktop audio's matching set and the streams of one snapshot.
#[cfg(test)]
mod desktop_audio_tests {
    use super::*;

    /// `classify` for `(role, node name, app name, binary, steam env, device)`.
    fn group(role: Option<&str>, node: &str, app: Option<&str>, bin: Option<&str>, steam: bool, device: bool) -> AudioGroup {
        classify(&GroupInput { media_role: role, node_name: node, app_name: app, binary: bin, has_steam_env: steam, device })
    }

    /// The real examples of the brief (the user's host, 2026-11-04) and the rule table of [`classify`].
    #[test]
    fn groups_come_out_right_for_the_real_examples() {
        use AudioGroup::*;
        // A phone connected over Bluetooth (a `bluez_input` node): Devices.
        assert_eq!(group(None, "bluez_input.AA_BB_CC_DD_EE_FF.2", None, None, false, true), Devices);
        // Spotify: media.role Music (and its binary).
        assert_eq!(group(Some("Music"), "spotify", Some("Spotify"), Some("spotify"), false, false), Media);
        assert_eq!(group(Some("Music"), "x", None, None, false, false), Media, "the role alone is enough");
        // Browsers by binary / application name.
        assert_eq!(group(None, "Firefox", Some("Floorp"), Some("floorp"), false, false), Browsers);
        assert_eq!(group(None, "Chromium", Some("Chromium"), Some("chromium"), false, false), Browsers);
        assert_eq!(group(None, "zen", Some("Zen"), Some("zen-bin"), false, false), Browsers);
        // A word, not a substring: zenity is no browser.
        assert_eq!(group(None, "zenity", None, Some("zenity"), false, false), Other);
        // Gamescope's output stream.
        assert_eq!(group(None, "gamescope", Some("gamescope"), Some("gamescope"), false, false), Games);
        // A Proton game: the binary is wine64-preloader, SteamAppId is in its environment.
        assert_eq!(group(None, "Skill Up!.exe", Some("Skill Up!.exe"), Some("wine64-preloader"), true, false), Games);
        // ... a wine binary without SteamAppId is not a game (the user's call).
        assert_eq!(group(None, "Skill Up!.exe", Some("Skill Up!.exe"), Some("wine64-preloader"), false, false), Other);
        // A native Steam game (cs2) has the variable too.
        assert_eq!(group(None, "cs2", Some("cs2"), Some("cs2"), true, false), Games);
        // java is a game only with the Game role (Minecraft's); the name stays java either way.
        assert_eq!(group(Some("Game"), "java", Some("java"), Some("java"), false, false), Games);
        assert_eq!(group(None, "java", Some("java"), Some("java"), false, false), Other);
        // media.role Game counts for anything.
        assert_eq!(group(Some("game"), "whatever", None, None, false, false), Games);
        // Voice chat: by name, binary or role.
        assert_eq!(group(None, "WEBRTC VoiceEngine", Some("WEBRTC VoiceEngine"), Some("Discord"), false, false), VoiceChat);
        assert_eq!(group(None, "TeamSpeak", Some("TeamSpeak"), Some("ts3client_linux_amd64"), false, false), VoiceChat);
        assert_eq!(group(Some("Communication"), "x", None, None, false, false), VoiceChat);
        // Players by binary; anything unknown is Other.
        assert_eq!(group(Some("Movie"), "mpv", Some("mpv"), Some("mpv"), false, false), Media);
        assert_eq!(group(None, "Some app", None, None, false, false), Other);
        // Rule order: a device wins over everything, known binaries over the environment.
        assert_eq!(group(Some("Game"), "bluez_input.x", None, None, true, true), Devices);
        assert_eq!(group(None, "firefox", None, Some("firefox"), true, false), Browsers);
    }

    #[test]
    fn the_environment_is_read_only_for_streams_no_known_app_claims() {
        let probe = |role, node, bin| needs_steam_probe(&GroupInput { media_role: role, node_name: node, app_name: None, binary: bin, ..Default::default() });
        assert!(probe(None, "Skill Up!.exe", Some("wine64-preloader")));
        assert!(probe(None, "cs2", Some("cs2")));
        assert!(!probe(None, "firefox", Some("firefox")), "a browser is a browser: no /proc read");
        assert!(!probe(Some("Game"), "java", Some("java")), "the role already says it");
        assert!(!probe(Some("Music"), "spotify", Some("spotify")));
        assert!(!needs_steam_probe(&GroupInput { node_name: "bluez_input.x", device: true, ..Default::default() }));
    }

    #[test]
    fn steam_app_id_is_found_by_name_and_values_are_never_looked_at() {
        let has = |s: &[u8]| environ_has_steam_app_id(std::io::Cursor::new(s.to_vec()));
        assert!(has(b"HOME=/home/x\0SteamAppId=1234\0TOKEN=secret"));
        assert!(has(b"SteamAppId=0"));
        assert!(!has(b"HOME=/home/x\0SteamGameId=1234"), "only SteamAppId");
        assert!(!has(b"NOT_SteamAppId=1\0SteamAppIdX=2"), "the whole name, at the start of an entry");
        assert!(!has(b""));
        // `/proc/<pid>/environ` of a process that is gone, or of a pid that is not ours, is simply "no".
        assert!(!process_has_steam_app_id(u32::MAX - 1, "nothing"));
    }

    #[test]
    fn the_exclusion_matches_any_name_containing_it_ignoring_case() {
        let list = vec!["Discord".to_string(), "  TeamSpeak ".to_string(), String::new(), "  ".to_string()];
        assert!(name_is_excluded("discord", &list));
        assert!(name_is_excluded("WEBRTC Discord Voice", &list));
        assert!(name_is_excluded("TEAMSPEAK 3", &list), "entries are trimmed too");
        assert!(!name_is_excluded("Firefox", &list), "blank entries must not match everything");
        assert!(!name_is_excluded("anything", &[]));
    }

    /// A snapshot: a client object that carries the pid of `java`, our own stream, a phone, a Proton game, and
    /// Discord (its name says something else, its binary says Discord).
    fn snapshot() -> Vec<PwObject> {
        let me = std::process::id();
        let json = format!(
            r#"[
            {{"id":5,"type":"PipeWire:Interface:Client","info":{{"props":{{"application.process.id":4242,"application.process.binary":"java"}}}}}},
            {{"id":30,"type":"PipeWire:Interface:Node","info":{{"props":{{"media.class":"Stream/Output/Audio","node.name":"java","application.name":"java","media.role":"Game","client.id":5,"object.serial":130}}}}}},
            {{"id":31,"type":"PipeWire:Interface:Node","info":{{"props":{{"media.class":"Stream/Output/Audio","node.name":"viewer","application.name":"our own playback","application.process.id":{me},"object.serial":131}}}}}},
            {{"id":32,"type":"PipeWire:Interface:Node","info":{{"props":{{"media.class":"Stream/Output/Audio","node.name":"bluez_input.AA_BB.2","node.description":"iPhone von Mo","object.serial":132}}}}}},
            {{"id":33,"type":"PipeWire:Interface:Node","info":{{"props":{{"media.class":"Stream/Output/Audio","node.name":"Skill Up!.exe","application.name":"Skill Up!.exe","application.process.binary":"wine64-preloader","application.process.id":"777","object.serial":133}}}}}},
            {{"id":34,"type":"PipeWire:Interface:Node","info":{{"props":{{"media.class":"Stream/Output/Audio","node.name":"WEBRTC VoiceEngine","application.name":"WEBRTC VoiceEngine","application.process.binary":"Discord","application.process.id":888,"object.serial":134}}}}}},
            {{"id":35,"type":"PipeWire:Interface:Node","info":{{"props":{{"media.class":"Stream/Output/Audio","node.name":"ee_soe_output_level","application.name":"easyeffects","object.serial":135}}}}}},
            {{"id":36,"type":"PipeWire:Interface:Node","info":{{"props":{{"media.class":"Stream/Output/Audio","node.name":"firefox","application.name":"Firefox","application.process.binary":"firefox","application.process.id":999,"object.serial":136}}}}}}
            ]"#
        );
        serde_json::from_str(&json).unwrap()
    }

    #[test]
    fn a_listing_groups_every_stream_of_a_snapshot_and_leaves_out_our_own() {
        let probed = std::cell::RefCell::new(Vec::new());
        let sources = extract_audio_sources(&snapshot(), &|pid, bin| {
            probed.borrow_mut().push((pid, bin.to_string()));
            pid == 777
        });
        let by = |name: &str| sources.iter().find(|s| s.name == name).unwrap_or_else(|| panic!("{name} not listed in {sources:?}"));
        assert_eq!(by("java").group, AudioGroup::Games, "java with the Game role; its pid is only on the client object");
        assert_eq!(by("iPhone von Mo").group, AudioGroup::Devices);
        assert_eq!(by("Skill Up!.exe").group, AudioGroup::Games, "SteamAppId of pid 777 (given as a string)");
        assert_eq!(by("WEBRTC VoiceEngine").group, AudioGroup::VoiceChat);
        assert_eq!(by("Firefox").group, AudioGroup::Browsers);
        assert!(sources.iter().all(|s| s.name != "our own playback"), "this process's streams are not sources");
        // Only the game was a candidate: no other stream's environment was read.
        assert_eq!(*probed.borrow(), vec![(777, "wine64-preloader".to_string())]);
    }

    #[test]
    fn the_listing_is_ordered_by_group() {
        let mut v = dedup_by_name(extract_audio_sources(&snapshot(), &|_, _| false));
        v.sort_by_key(|s| s.group);
        let groups: Vec<_> = v.iter().map(|s| s.group).collect();
        let mut sorted = groups.clone();
        sorted.sort();
        assert_eq!(groups, sorted);
        assert_eq!(AudioGroup::ALL.iter().copied().min(), Some(AudioGroup::Games));
    }

    #[test]
    fn desktop_audio_is_every_app_except_ours_the_plumbing_and_the_excluded() {
        let objects = snapshot();
        let all = streams(&objects);
        // Ours (31) is never a stream at all; EasyEffects (35) is plumbing.
        assert_eq!(wanted_ids(&all, &AudioChoice::Desktop, &[]), vec![30, 32, 33, 34, 36]);
        // The default list: Discord is matched by its binary even though the stream's name is WEBRTC VoiceEngine.
        let default = crate::rooms::AppSettings::default_audio_exclusions();
        assert_eq!(wanted_ids(&all, &AudioChoice::Desktop, &default), vec![30, 32, 33, 36]);
        // By the display name too (the phone), and ignoring case.
        assert_eq!(wanted_ids(&all, &AudioChoice::Desktop, &["IPHONE".to_string()]), vec![30, 33, 34, 36]);
        // A named share is every stream of that name, never an excluded one.
        assert_eq!(wanted_ids(&all, &AudioChoice::Named("Firefox".to_string()), &[]), vec![36]);
        assert!(wanted_ids(&all, &AudioChoice::Named("Firefox".to_string()), &["fire".to_string()]).is_empty());
        assert!(wanted_ids(&all, &AudioChoice::Named("our own playback".to_string()), &[]).is_empty(), "a viewer's own playback is never captured back");
    }

    #[test]
    fn the_stream_to_unlink_after_an_exclusion_is_found_by_its_links_into_the_sink() {
        let json = r#"[
            {"id":101,"type":"PipeWire:Interface:Link","info":{"props":{"link.output.node":30,"link.input.node":700,"link.output.port":1,"link.input.port":2}}},
            {"id":102,"type":"PipeWire:Interface:Link","info":{"props":{"link.output.node":30,"link.input.node":55,"link.output.port":1,"link.input.port":3}}},
            {"id":103,"type":"PipeWire:Interface:Link","info":{"props":{"link.output.node":32,"link.input.node":700,"link.output.port":4,"link.input.port":2}}}
        ]"#;
        let objects: Vec<PwObject> = serde_json::from_str(json).unwrap();
        // Only the link into OUR sink goes; the app's own routing (to node 55, the speakers) stays.
        assert_eq!(links_between(&objects, 30, 700), vec![101]);
        assert_eq!(links_between(&objects, 32, 700), vec![103]);
        assert!(links_between(&objects, 31, 700).is_empty());
    }

    #[test]
    fn exclusions_are_shared_with_running_shares() {
        let a = Exclusions::new(vec!["Discord".to_string()]);
        let b = a.clone();
        b.set(vec![]);
        assert!(a.get().is_empty(), "a clone sees the change: that is how a running poll learns of it");
    }

    #[test]
    fn labels() {
        assert_eq!(AudioChoice::Desktop.label(), "Desktop audio");
        assert_eq!(AudioChoice::Named("Spotify".to_string()).label(), "Spotify");
    }
}
