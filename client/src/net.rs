//! QUIC networking layer: connect, join a room, send/receive control
//! messages, and encrypt/decrypt/fragment/reassemble media per
//! `superdoc/architecture/protocol-spec.md`.
//!
//! # Join-string format and key encoding
//!
//! This project's link format is `server|room-id|key` with an optional fourth
//! field, `server|room-id|key|certhash` (both forms are accepted everywhere):
//!
//! - `server` — `host:port` of the relay, e.g. `relay.example.com:4433`.
//! - `room-id` — the spec's 16-byte `RoomId`, encoded as **32 lowercase hex
//!   characters** (chosen over base64 for the room id specifically because
//!   it's the field most likely to get manually compared/grepped/logged).
//! - `key` — the 32-byte AES-256 room key, encoded as **base64url, no
//!   padding** (`base64::engine::general_purpose::URL_SAFE_NO_PAD`). Chosen
//!   over hex because it's ~33% shorter (43 chars vs 64), which matters more
//!   for a value users paste around. Nothing upstream (spec, server) fixed
//!   this encoding yet — this is the client's decision, documented here so
//!   the server/link-generation side can match it.
//!
//! - `certhash` (optional) — SHA-256 of the relay's leaf TLS certificate (DER),
//!   **base64url, no padding** (43 chars), same encoding as `key`. A browser
//!   needs it to pin the relay's self-signed, auto-rotating cert via
//!   `WebTransport`'s `serverCertificateHashes`; a relay with a real CA cert
//!   needs no hash and links omit it. The native client does not need it (see
//!   "Certificate verification") but carries it along so links it generates
//!   work in a browser: [`ScreenshareClient::current_cert_hash`].
//!
//! Examples:
//! - `127.0.0.1:4433|00112233445566778899aabbccddeeff|Zm9vYmFyYmF6cXV1eDEyMzQ1Njc4OTAxMjM0NTY`
//! - `127.0.0.1:4433|00112233445566778899aabbccddeeff|Zm9vYmFyYmF6cXV1eDEyMzQ1Njc4OTAxMjM0NTY|<43 chars>`
//!
//! # Public API shape
//!
//! [`ScreenshareClient::connect`] does the whole handshake (QUIC connect +
//! send `Join` + await `PresenceSnapshot`/`JoinRejected`, retrying once on
//! `ConnIdCollision` per spec §3.1) and returns three things:
//!
//! 1. The connected `ScreenshareClient` handle, used for outgoing calls
//!    (`announce_stream`, `subscribe`, `unsubscribe`, `stop_stream`, `leave`).
//! 2. A [`PresenceSnapshotState`] with the initial roster/stream list — the
//!    caller (`ui.rs`) seeds its UI state from this synchronously rather than
//!    waiting for the first channel event.
//! 3. A `tokio::sync::mpsc::UnboundedReceiver<ClientEvent>` that the caller
//!    polls (e.g. `try_recv()` from the egui update loop, since eframe's UI
//!    closure can't `.await`) for everything that happens afterward:
//!    presence deltas, subscriber-count/keyframe-request signals (for a
//!    future sender), decrypted incoming media frames, decrypted incoming
//!    previews, and a final "control connection closed" notice.
//!
//! # One endpoint, N connections
//!
//! [`build_client_endpoint`] builds the local QUIC endpoint (a bound UDP
//! socket plus this client's TLS/transport config); [`ScreenshareClient::connect`]
//! takes one by reference rather than building its own.
//!
//! `Why:` a `quinn::Endpoint` is a *local socket*, not a peer — one endpoint
//! can hold any number of outgoing connections to any number of relays, and
//! multiplexes them on a single UDP socket with a single I/O driver task.
//! Building one per connection (which is what this module used to do) burned
//! a socket + driver task per room and made every room's connection
//! independently configurable by accident. The caller (`ui.rs`'s `App`)
//! builds exactly one at construction and hands it to every `connect()`
//! call, which is what makes multi-room joins cheap.
//!
//! `capture.rs` (sending) will use `ScreenshareClient::connection()` +
//! `nonce_sequence()` + `room_key()` together with `encrypt_frame` and
//! `fragment::fragment_frame` to actually transmit; `decode.rs` (receiving)
//! will consume `ClientEvent::MediaFrame`/`ClientEvent::Preview` off the
//! event channel. Neither is wired up here — that's out of scope for this
//! task — but the surface is shaped for them.
//!
//! # Certificate verification
//!
//! Unchanged from the native-only phase: this client skips TLS certificate
//! verification (see `SkipServerVerification` below) — the QUIC transport is
//! still encrypted against passive eavesdroppers, but is not authenticated
//! against an active MITM. That is deliberately *separate* from the
//! AES-256-GCM room-key encryption (§5), which already protects the actual
//! audio/video/preview payloads end to end regardless of the transport's cert
//! trust.
//!
//! `Why the cert hash in a link is not enforced here:` the relay rotates its
//! self-signed cert every ~11 days (browsers cap pinned certs at 14 days), so a
//! hash saved in an old link goes stale while the room itself is still fine. A
//! native client that refused to connect on a mismatch would turn every
//! rotation into a "can't join" bug for saved lounges. It only logs the
//! mismatch. What it does do is *record* the hash of the cert the relay actually
//! presented, so links it hands out later carry a hash that works in a browser.
//!
//! **Staleness caveat:** [`ScreenshareClient::current_cert_hash`] is the cert
//! seen when this connection was established. A connection that outlives a
//! relay rotation keeps reporting the old hash; a fresh connect (e.g. on
//! reconnect) refreshes it.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aes_gcm::{
    aead::{Aead, Payload},
    aes::cipher::consts::U12,
    Aes256Gcm, KeyInit, Nonce,
};
use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use bytes::Bytes;
use tokio::sync::{mpsc, Mutex};

use crate::fragment::Reassembler;
use crate::motion::{MotionFrame, MotionNet, MotionStreamInfo, MotionSupport};
use crate::nack::{hello_loop, SendRing};
use crate::protocol::{
    cert_hash_of_der, decode_cert_hash, decode_control_payload, encode_cert_hash, encode_control_frame, encode_control_frame_with_trailer, ClientInfo, ClientToRelay, ConnId, CertHash, MediaHeader, Member,
    PresenceEvent, PreviewHeader, RejectReason, RelayToClient, RoomId, StreamId, StreamInfo,
    StreamKind, is_nack_datagram, CAP_MOTION, MOTION_TAG_ACK, MOTION_TAG_HELLO, unpack_avatars, unpack_viewers, NackRange, pack_avatar_set, AVATAR_TAG_ACK, AVATAR_TAG_HELLO, AVATAR_TAG_LIST, DIAG_TAG_ACK, VIEWERS_TAG_ACK, VIEWERS_TAG_HELLO, VIEWERS_TAG_LIST, MAX_CONTROL_FRAME_LEN, NACK_TAG_HELLO_ACK, NACK_TAG_MISS, NACK_TAG_REQUEST,
    PROTOCOL_VERSION, STREAM_TYPE_PREVIEW,
};

/// ALPN protocol identifier for this project's native QUIC transport.
/// RFC 9001 §8.1 requires ALPN in the QUIC/TLS handshake. Matches the
/// server's `ALPN_PROTOCOL` constant in `simple-screensharing-server/src/relay.rs`
/// (`b"ssshare/1"`) — checked directly against that repo's source rather
/// than guessed, since a mismatch here fails the handshake outright.
pub const ALPN: &[u8] = b"ssshare/1";

// ---------------------------------------------------------------------
// Close codes and why a connection ended
// ---------------------------------------------------------------------

/// Application close code the relay uses when the first control frame was not
/// a valid `Join` (it sent `JoinRejected{Malformed}` first). Mirrors
/// `server/src/relay.rs::CLOSE_MALFORMED`.
pub const CLOSE_MALFORMED: u64 = 0x101;
/// Application close code: the room is full (`JoinRejected{RoomFull}` first).
/// Mirrors `server/src/relay.rs::CLOSE_ROOM_FULL`.
pub const CLOSE_ROOM_FULL: u64 = 0x102;
/// Application close code: the relay is shutting down; reconnect at once (to
/// this or a restarted relay). Mirrors `server/src/relay.rs::CLOSE_SHUTDOWN`.
pub const CLOSE_SHUTDOWN: u64 = 0x200;
/// Application close code this client uses when it leaves on purpose (user
/// Leave, Forget, app exit, SIGTERM). Client to relay, so it lives in its own
/// range; the relay does not inspect it, any close is an implicit `Leave`
/// (spec section 4.1).
pub const CLOSE_CLIENT_LEAVE: u32 = 0x300;

/// Why a connection (or a connect attempt) ended, as far as the retry policy
/// cares. Built from the QUIC application close code the relay sent.
///
/// `Why a closed enum and not the raw code:` the policy (`session::retry_delay`)
/// differs per kind, and an unknown code or a transport error (timeout, reset,
/// unreachable) must fall into the same "just retry" bucket rather than being
/// matched on numbers all over the place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseCause {
    /// `0x200`: the relay is restarting. Retry immediately.
    RelayShutdown,
    /// `0x102`: the room is full. Keep retrying slowly.
    RoomFull,
    /// `0x101`: the relay did not accept our `Join`. Retrying cannot help.
    Malformed,
    /// Anything else: idle timeout, stateless reset, unreachable relay, an
    /// unknown close code. Retry with backoff.
    Other,
}

impl CloseCause {
    /// Map a QUIC application close code to its cause.
    pub fn from_code(code: u64) -> Self {
        match code {
            CLOSE_SHUTDOWN => Self::RelayShutdown,
            CLOSE_ROOM_FULL => Self::RoomFull,
            CLOSE_MALFORMED => Self::Malformed,
            _ => Self::Other,
        }
    }

    /// The cause of a finished QUIC connection: the application close code if
    /// the relay closed it, [`Self::Other`] for every transport-level end.
    pub fn from_connection_error(err: &quinn::ConnectionError) -> Self {
        match err {
            quinn::ConnectionError::ApplicationClosed(close) => Self::from_code(close.error_code.into_inner()),
            _ => Self::Other,
        }
    }

    /// The cause an error from [`ScreenshareClient::connect`] carries: a typed
    /// [`JoinRejectedError`] first, otherwise the first `quinn::ConnectionError`
    /// anywhere in the error chain, otherwise [`Self::Other`].
    pub fn from_error(err: &anyhow::Error) -> Self {
        if let Some(rejected) = err.downcast_ref::<JoinRejectedError>() {
            return match rejected.0 {
                RejectReason::RoomFull => Self::RoomFull,
                RejectReason::Malformed => Self::Malformed,
                RejectReason::ConnIdCollision => Self::Other,
            };
        }
        err.chain()
            .find_map(|cause| cause.downcast_ref::<quinn::ConnectionError>())
            .map(Self::from_connection_error)
            .unwrap_or(Self::Other)
    }
}

/// The relay answered our `Join` with `JoinRejected{reason}`. A typed error
/// (rather than a bare `bail!`) so the reconnect policy can tell a full room
/// from a malformed join without parsing text; the `Display` text is what the
/// UI shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JoinRejectedError(pub RejectReason);

impl std::fmt::Display for JoinRejectedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "join rejected: {:?}", self.0)
    }
}

impl std::error::Error for JoinRejectedError {}

// ---------------------------------------------------------------------
// Join-string parsing
// ---------------------------------------------------------------------

/// Longest room name (in chars) a link's 5th field may carry; longer names
/// are cut. The UI has no cap of its own for typed names, so this is the one
/// limit and it only exists to keep a hostile link from filling the field.
pub const MAX_LINK_ROOM_NAME_CHARS: usize = 64;

/// A parsed `server|room-id|key[|certhash[|name]]` join string. See module
/// docs for the encoding of each field and `protocol-spec.md` §11.4.
#[derive(Debug, Clone)]
pub struct ParsedJoinString {
    pub server: String,
    pub room_id: RoomId,
    pub room_key: [u8; 32],
    /// The relay certificate's SHA-256, if the link carried one (4th field).
    pub cert_hash: Option<CertHash>,
    /// The room's display name, if the link carried one (5th field,
    /// percent-encoded UTF-8). Only a suggestion for the add-room dialog: it
    /// is not part of the room's identity. A name that does not decode is
    /// `None`, never an error.
    pub name: Option<String>,
}

pub fn parse_join_string(s: &str) -> Result<ParsedJoinString> {
    const EXPECTED: &str = "expected server|room-id|key or server|room-id|key|certhash";
    let s = s.trim();
    let mut parts = s.splitn(5, '|');
    let server = parts
        .next()
        .filter(|p| !p.is_empty())
        .ok_or_else(|| anyhow!("join string missing server address ({EXPECTED})"))?;
    let room_id_str = parts
        .next()
        .ok_or_else(|| anyhow!("join string missing room id ({EXPECTED})"))?;
    let key_str = parts
        .next()
        .ok_or_else(|| anyhow!("join string missing key ({EXPECTED})"))?;
    // A trailing `|` with nothing after it is treated as "no hash".
    let cert_hash = match parts.next().map(str::trim).filter(|h| !h.is_empty()) {
        Some(h) => Some(decode_cert_hash(h).context("join string has an invalid cert hash")?),
        None => None,
    };
    let name = parts.next().and_then(decode_link_name);

    let room_id = parse_room_id_hex(room_id_str)?;
    let room_key = parse_room_key_base64(key_str)?;

    Ok(ParsedJoinString {
        server: server.to_string(),
        room_id,
        room_key,
        cert_hash,
        name,
    })
}

/// Build a 3-field join string (no cert hash) from its parts, using this
/// client's chosen encoding. Useful for `rooms.rs` (saved lounges) and for
/// generating new room links to relays with a CA-issued certificate. Prefer
/// [`format_join_string_with_hash`] when the relay's hash is known.
pub fn format_join_string(server: &str, room_id: &RoomId, room_key: &[u8; 32]) -> String {
    format_join_string_with_hash(server, room_id, room_key, None)
}

/// [`format_join_string`] with the optional 4th field: the relay certificate's
/// SHA-256 (see [`ScreenshareClient::current_cert_hash`]). `None` yields the
/// plain 3-field form.
pub fn format_join_string_with_hash(
    server: &str,
    room_id: &RoomId,
    room_key: &[u8; 32],
    cert_hash: Option<&CertHash>,
) -> String {
    format_join_string_full(server, room_id, room_key, cert_hash, None)
}

/// [`format_join_string_with_hash`] plus the optional 5th field: the room's
/// display name. A blank name yields the 3/4-field form; a name without a hash
/// leaves the 4th field empty (`server|id|key||name`).
pub fn format_join_string_full(
    server: &str,
    room_id: &RoomId,
    room_key: &[u8; 32],
    cert_hash: Option<&CertHash>,
    name: Option<&str>,
) -> String {
    let mut out = format!(
        "{server}|{}|{}",
        encode_room_id_hex(room_id),
        URL_SAFE_NO_PAD.encode(room_key)
    );
    let name = name.map(str::trim).filter(|n| !n.is_empty());
    if cert_hash.is_some() || name.is_some() {
        out.push('|');
        if let Some(hash) = cert_hash {
            out.push_str(&encode_cert_hash(hash));
        }
    }
    if let Some(name) = name {
        out.push('|');
        out.push_str(&encode_link_name(name));
    }
    out
}

/// Percent-encode `name` as UTF-8: RFC 3986 unreserved characters
/// (`A-Za-z0-9-._~`) stay, every other byte (including `|` and `%`) becomes
/// `%XX`. A browser decodes this with `decodeURIComponent`.
fn encode_link_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Inverse of [`encode_link_name`], lenient: `None` for a malformed `%`
/// sequence, invalid UTF-8, or a name that is empty after trimming. Control
/// characters are dropped and the result is capped at
/// [`MAX_LINK_ROOM_NAME_CHARS`] chars.
fn decode_link_name(field: &str) -> Option<String> {
    let bytes = field.trim().as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes.get(i + 1..i + 3)?;
            let hex = std::str::from_utf8(hex).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    let decoded = String::from_utf8(out).ok()?;
    let name: String = decoded.chars().filter(|c| !c.is_control()).take(MAX_LINK_ROOM_NAME_CHARS).collect();
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_string())
}

fn parse_room_id_hex(s: &str) -> Result<RoomId> {
    if s.len() != 32 {
        bail!("room id must be 32 hex characters (16 bytes), got {} characters", s.len());
    }
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16)
            .with_context(|| format!("room id has invalid hex at byte {i}"))?;
    }
    Ok(out)
}

fn encode_room_id_hex(room_id: &RoomId) -> String {
    room_id.iter().map(|b| format!("{b:02x}")).collect()
}

fn parse_room_key_base64(s: &str) -> Result<[u8; 32]> {
    let bytes = URL_SAFE_NO_PAD
        .decode(s)
        .context("room key is not valid base64url (no padding)")?;
    if bytes.len() != 32 {
        bail!(
            "room key must decode to 32 bytes for AES-256, got {} bytes",
            bytes.len()
        );
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

// ---------------------------------------------------------------------
// Nonce sequencing (spec §5.1)
// ---------------------------------------------------------------------

/// Error returned when a connection's 32-bit counter space is exhausted.
/// Per spec §5.2 the connection MUST close in this case and a fresh
/// connection (with a fresh random `ConnId`) is the only reset mechanism.
#[derive(Debug, Clone, Copy)]
pub struct NonceSpaceExhausted;

impl std::fmt::Display for NonceSpaceExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "connection's nonce counter space is exhausted; a new connection (fresh ConnId) is required"
        )
    }
}

impl std::error::Error for NonceSpaceExhausted {}

/// One shared, atomically-incrementing counter per QUIC connection, per spec
/// §5.1: every video/audio stream and every preview blob on this connection
/// draws from the *same* counter, never a per-stream one, so that
/// `(conn_id, counter)` is globally unique across every plane by
/// construction.
///
/// Internally uses a 64-bit counter (rather than a bare `AtomicU32`) purely
/// so overflow past `u32::MAX` can be *detected* via a plain comparison
/// instead of relying on wrapping-add semantics, which would otherwise
/// silently reuse a `(ConnId, counter)` pair — the exact nonce-reuse bug the
/// spec calls out as catastrophic. The wire nonce itself is always the
/// standard 8-byte `ConnId` + 4-byte counter (12 bytes total).
pub struct NonceSequence {
    conn_id: ConnId,
    next: AtomicU64,
}

impl NonceSequence {
    pub fn new(conn_id: ConnId) -> Self {
        Self {
            conn_id,
            next: AtomicU64::new(0),
        }
    }

    pub fn conn_id(&self) -> ConnId {
        self.conn_id
    }

    /// Atomically consume the next counter value and build this
    /// connection's AES-GCM nonce for it. `stream_id` is accepted (as
    /// requested) for call-site clarity/future use, but per spec §5.1 the
    /// counter is deliberately *not* domain-separated by stream — it does
    /// not influence the nonce or which counter value is drawn.
    pub fn next_nonce(&self, _stream_id: u8) -> Result<([u8; 12], u32), NonceSpaceExhausted> {
        let counter = self.next.fetch_add(1, Ordering::SeqCst);
        if counter > u32::MAX as u64 {
            return Err(NonceSpaceExhausted);
        }
        let counter = counter as u32;
        Ok((build_nonce(self.conn_id, counter), counter))
    }
}

/// `nonce = conn_id.to_be_bytes() ‖ counter.to_be_bytes()` (spec §5).
fn build_nonce(conn_id: ConnId, counter: u32) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[0..8].copy_from_slice(&conn_id.to_be_bytes());
    nonce[8..12].copy_from_slice(&counter.to_be_bytes());
    nonce
}

// ---------------------------------------------------------------------
// AEAD encryption/decryption helpers (spec §5.3, §6.4, §7.1)
// ---------------------------------------------------------------------

fn aead_encrypt(key: &[u8; 32], stream_id: StreamId, nonce: [u8; 12], plaintext: &[u8]) -> Result<Vec<u8>> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| anyhow!("invalid AES-256 key: {e}"))?;
    let nonce: Nonce<U12> = Nonce::from(nonce);
    let aad = [PROTOCOL_VERSION, stream_id];
    cipher
        .encrypt(&nonce, Payload { msg: plaintext, aad: &aad })
        .map_err(|e| anyhow!("AES-GCM encryption failed: {e}"))
}

fn aead_decrypt(key: &[u8; 32], stream_id: StreamId, nonce: [u8; 12], ciphertext: &[u8]) -> Result<Vec<u8>> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| anyhow!("invalid AES-256 key: {e}"))?;
    let nonce: Nonce<U12> = Nonce::from(nonce);
    let aad = [PROTOCOL_VERSION, stream_id];
    cipher
        .decrypt(&nonce, Payload { msg: ciphertext, aad: &aad })
        .map_err(|_| anyhow!("AES-GCM decryption failed: tampered ciphertext, wrong key, or AAD mismatch"))
}

/// Encrypt one whole media frame (spec §6.1/§6.4): prepends the 8-byte
/// big-endian PTS to `payload`, then AEAD-encrypts the result as a single
/// operation with AAD `[version, stream_id]`. The caller (a future
/// `capture.rs`) is responsible for drawing `nonce` from a
/// [`NonceSequence`] shared across everything the connection encrypts, and
/// for splitting the returned ciphertext into datagrams afterward via
/// [`crate::fragment::fragment_frame`] — never re-encrypt per fragment.
pub fn encrypt_frame(key: &[u8; 32], stream_id: StreamId, nonce: [u8; 12], pts: u64, payload: &[u8]) -> Result<Vec<u8>> {
    let mut plaintext = Vec::with_capacity(8 + payload.len());
    plaintext.extend_from_slice(&pts.to_be_bytes());
    plaintext.extend_from_slice(payload);
    aead_encrypt(key, stream_id, nonce, &plaintext)
}

/// Inverse of [`encrypt_frame`]: decrypts a fully-reassembled
/// `ciphertext_with_tag` and splits the 8-byte PTS back off the front.
pub fn decrypt_frame(key: &[u8; 32], stream_id: StreamId, nonce: [u8; 12], ciphertext: &[u8]) -> Result<(u64, Vec<u8>)> {
    let plaintext = aead_decrypt(key, stream_id, nonce, ciphertext)?;
    if plaintext.len() < 8 {
        bail!("decrypted frame shorter than the mandatory 8-byte PTS prefix");
    }
    let pts = u64::from_be_bytes(plaintext[0..8].try_into().unwrap());
    Ok((pts, plaintext[8..].to_vec()))
}

/// Encrypt a preview JPEG blob (spec §7.1). No PTS prefix — previews are
/// stills.
pub fn encrypt_preview(key: &[u8; 32], stream_id: StreamId, nonce: [u8; 12], jpeg: &[u8]) -> Result<Vec<u8>> {
    aead_encrypt(key, stream_id, nonce, jpeg)
}

/// Inverse of [`encrypt_preview`].
pub fn decrypt_preview(key: &[u8; 32], stream_id: StreamId, nonce: [u8; 12], ciphertext: &[u8]) -> Result<Vec<u8>> {
    aead_decrypt(key, stream_id, nonce, ciphertext)
}

// ---------------------------------------------------------------------
// Events delivered to the caller (ui.rs / future decode.rs)
// ---------------------------------------------------------------------

/// State captured from the `PresenceSnapshot` the relay sends immediately
/// after a successful `Join` (spec §8). Returned synchronously by
/// [`ScreenshareClient::connect`] so the caller doesn't have to race the
/// event channel for it.
#[derive(Debug, Clone)]
pub struct PresenceSnapshotState {
    pub members: Vec<Member>,
    pub streams: Vec<StreamInfo>,
}

/// A fully reassembled and decrypted incoming media frame.
#[derive(Debug, Clone)]
pub struct DecryptedMediaFrame {
    pub conn_id: ConnId,
    pub stream_id: StreamId,
    pub pts: u64,
    pub keyframe: bool,
    /// The sender flagged this frame as a stalled-capture re-send (see
    /// [`crate::protocol::MEDIA_FLAG_STALLED`]).
    ///
    /// `Why:` this comes from the media header's **cleartext, unauthenticated**
    /// `flags` byte — the AAD is only `[version, stream_id]` (see
    /// [`aead_encrypt`]), so unlike every other field on this struct it is not
    /// covered by the AEAD tag and an on-path attacker can flip it freely. It
    /// exists purely so `decode.rs` can hand `ui.rs` a "draw the waiting-for-
    /// capture placeholder" hint; nothing may branch on it that has a security
    /// or protocol consequence (no teardown, no unsubscribe, no key handling).
    pub stalled: bool,
    /// Incomplete frames of this stream the reassembler discarded since the previous frame it
    /// delivered (loss evidence for viewer recovery, `decode/recovery.rs`).
    pub loss: crate::fragment::FrameLoss,
    /// When its fragments came in (`None` in tests); for the timing report, `decode/timing.rs`.
    pub arrival: Option<crate::fragment::FrameArrival>,
    /// Raw codec bytes (one H.264 access unit, or one Opus packet).
    pub payload: Vec<u8>,
}

/// A decrypted incoming preview JPEG.
#[derive(Debug, Clone)]
pub struct DecryptedPreview {
    pub conn_id: ConnId,
    pub stream_id: StreamId,
    pub jpeg: Vec<u8>,
}

/// Everything that can arrive on a connected [`ScreenshareClient`] after the
/// initial `connect()` handshake, delivered via the `mpsc::UnboundedReceiver`
/// that `connect()` returns.
#[derive(Debug, Clone)]
pub enum ClientEvent {
    PresenceDelta(PresenceEvent),
    /// Sent only to the connection that owns `stream_id` (spec §9).
    SubscriberCount { stream_id: StreamId, count: u32 },
    /// Sent only to the connection that owns `stream_id` (spec §9).
    KeyframeRequest { stream_id: StreamId },
    /// The relay acknowledged our viewers-hello: it reports who watches our streams (spec §9.1).
    ViewersSupported,
    /// Who watches our stream `stream_id` right now (spec §9.1): the complete set, as ConnIds.
    /// Only ever arrives from a relay that understands the viewers-hello.
    Viewers { stream_id: StreamId, viewers: Vec<ConnId> },
    /// The relay acknowledged our avatar-hello: it carries emoji avatars (spec §9.2).
    AvatarsSupported,
    /// Every member's emoji in this room right now (spec §9.2), the whole set, own entry included;
    /// a member without an emoji is absent. Only ever arrives from a relay that carries avatars.
    Avatars(Vec<(ConnId, String)>),
    MediaFrame(DecryptedMediaFrame),
    Preview(DecryptedPreview),
    /// The control stream ended (relay closed it, connection dropped, or we
    /// got rejected after already being joined). Carries a human-readable
    /// reason; no more events will follow.
    ControlClosed(String),
}

// ---------------------------------------------------------------------
// ScreenshareClient
// ---------------------------------------------------------------------

/// Cheap to clone: every field is itself a clonable handle (`quinn::Connection`
/// is refcounted, `nonce_seq`/`control_send` are `Arc`s, the rest are `Copy`),
/// so a clone is just another handle to the same underlying connection/control
/// stream — not a second connection. `capture.rs` clones this to hand an
/// owned handle to its background send task and to `CaptureHandle::stop()`
/// (which needs to call `stop_stream` after the caller's original borrow may
/// have gone out of scope).
#[derive(Clone)]
pub struct ScreenshareClient {
    connection: quinn::Connection,
    conn_id: ConnId,
    room_key: [u8; 32],
    nonce_seq: Arc<NonceSequence>,
    control_send: Arc<Mutex<quinn::SendStream>>,
    room_id: RoomId,
    cert_hash: Option<CertHash>,
    /// Recently sent video datagrams, for NACK retransmits (spec §6.6).
    send_ring: Arc<SendRing>,
    /// The relay answered our NACK Hello (spec §6.6), i.e. it forwards retransmit requests to us.
    nack_acked: Arc<AtomicBool>,
    /// Our emoji avatar and whether the relay has it (spec §9.2).
    avatar: Arc<AvatarSync>,
    /// Motion data (spec §4.1.2): the relay's answer to our hello, others' Motion streams (kept out of every stream list) and the
    /// receivers of subscribed ones.
    motion: Arc<MotionNet>,
}

/// SHA-256 of the leaf certificate the relay presented on `connection`, or
/// `None` if the TLS stack didn't expose one.
fn presented_cert_hash(connection: &quinn::Connection) -> Option<CertHash> {
    let identity = connection.peer_identity()?;
    let chain = identity
        .downcast::<Vec<rustls::pki_types::CertificateDer<'static>>>()
        .ok()?;
    Some(cert_hash_of_der(chain.first()?.as_ref()))
}

impl ScreenshareClient {
    /// Connect to the relay named in `join_string`, send `Join`, and await
    /// the relay's `PresenceSnapshot`/`JoinRejected` response (retrying once
    /// per `ConnIdCollision`, per spec §3.1). On success, spawns the
    /// background tasks that keep reading the control stream, media
    /// datagrams, and preview uni-streams for the lifetime of the
    /// connection, forwarding everything through the returned channel.
    ///
    /// `endpoint` is the caller's single shared [`build_client_endpoint`]
    /// result — see the module docs' "One endpoint, N connections" section.
    /// Call this once per room; every resulting `ScreenshareClient` is an
    /// independent connection (own `ConnId`, own nonce space, own room key)
    /// riding the same local socket.
    pub async fn connect(
        endpoint: &quinn::Endpoint,
        join_string: &str,
        display_name: &str,
    ) -> Result<(Self, PresenceSnapshotState, mpsc::UnboundedReceiver<ClientEvent>)> {
        let parsed = parse_join_string(join_string)?;
        let remote_addr = resolve_server_addr(&parsed.server).await?;

        // Validated by `resolve_server_addr` just above.
        let host = parse_server_addr(&parsed.server)?.0;

        let connection = endpoint
            .connect(remote_addr, host)
            .context("failed to start QUIC connection")?
            .await
            .context("QUIC handshake failed")?;

        let cert_hash = presented_cert_hash(&connection);
        if let (Some(expected), Some(seen)) = (parsed.cert_hash, cert_hash)
            && expected != seen
        {
            // Not fatal, see the module docs: the relay rotates its cert and
            // old links go stale; media stays protected by the room key.
            tracing::info!(
                "relay certificate differs from the hash in the join link (relay rotated its certificate?); continuing"
            );
        }

        let (mut send, mut recv) = connection
            .open_bi()
            .await
            .context("failed to open control stream")?;

        let mut conn_id: ConnId = rand::random();
        let snapshot = loop {
            write_join(
                &mut send,
                &ClientToRelay::Join {
                    conn_id,
                    room_id: parsed.room_id,
                    display_name: display_name.to_string(),
                },
            )
            .await
            .context("failed to send Join")?;

            let reply = match read_control_message(&mut recv).await {
                Ok(reply) => reply,
                Err(e) => {
                    // The relay writes `JoinRejected`, then closes with a code
                    // (task #29). If the close beat the frame to us, the code
                    // still says why.
                    return Err(match connection.close_reason().map(|e| CloseCause::from_connection_error(&e)) {
                        Some(CloseCause::RoomFull) => anyhow::Error::new(JoinRejectedError(RejectReason::RoomFull)),
                        Some(CloseCause::Malformed) => anyhow::Error::new(JoinRejectedError(RejectReason::Malformed)),
                        _ => e.context("failed to read join response"),
                    });
                }
            };
            match reply {
                RelayToClient::PresenceSnapshot { members, streams } => {
                    break PresenceSnapshotState { members, streams };
                }
                RelayToClient::JoinRejected { reason: RejectReason::ConnIdCollision } => {
                    conn_id = rand::random();
                    continue;
                }
                RelayToClient::JoinRejected { reason } => {
                    return Err(anyhow::Error::new(JoinRejectedError(reason)));
                }
                other => bail!("unexpected message before join acknowledgement: {other:?}"),
            }
        };

        let nonce_seq = Arc::new(NonceSequence::new(conn_id));
        let (event_tx, event_rx) = mpsc::unbounded_channel();

        // A client with `CAP_MOTION` is told about Motion streams in the snapshot and in events; the roster, the tiles and the watch logic
        // read every non-audio stream as video, so they never see one: it is recorded in `motion` instead (see `crate::motion::wire`).
        let motion = Arc::new(MotionNet::default());
        let snapshot = PresenceSnapshotState {
            streams: snapshot.streams.into_iter().filter(|s| !motion.observe_started(s)).collect(),
            ..snapshot
        };

        tokio::spawn(control_reader_loop(recv, event_tx.clone(), motion.clone()));
        let send_ring = Arc::new(SendRing::default());
        let nack_acked = Arc::new(AtomicBool::new(false));
        let diag_acked = Arc::new(AtomicBool::new(false));
        let viewers_acked = Arc::new(AtomicBool::new(false));
        let avatar = Arc::new(AvatarSync::default());
        tokio::spawn(datagram_reader_loop(
            connection.clone(),
            parsed.room_key,
            event_tx.clone(),
            conn_id,
            send_ring.clone(),
            nack_acked.clone(),
            diag_acked.clone(),
            viewers_acked.clone(),
            avatar.clone(),
            motion.clone(),
        ));
        tokio::spawn(hello_loop(connection.clone(), nack_acked.clone()));
        tokio::spawn(viewers_hello_loop(connection.clone(), viewers_acked));
        tokio::spawn(motion_hello_loop(connection.clone(), motion.clone()));
        tokio::spawn(avatar_loop(connection.clone(), avatar.clone()));
        tokio::spawn(crate::diag_upload::upload_loop(connection.clone(), diag_acked.clone()));
        tokio::spawn(preview_uni_loop(connection.clone(), parsed.room_key, event_tx));

        let client = Self {
            connection,
            conn_id,
            room_key: parsed.room_key,
            nonce_seq,
            control_send: Arc::new(Mutex::new(send)),
            room_id: parsed.room_id,
            cert_hash,
            send_ring,
            nack_acked,
            avatar,
            motion,
        };

        Ok((client, snapshot, event_rx))
    }

    pub fn conn_id(&self) -> ConnId {
        self.conn_id
    }

    /// Our emoji avatar as set ("" = none).
    pub fn avatar(&self) -> String {
        self.avatar.want.lock().unwrap().clone()
    }

    /// Set (or, with "", clear) our emoji avatar in this room (spec §9.2). The background loop
    /// sends it to the relay until the relay's list shows it, so a lost datagram, a late relay ack
    /// and a change while connected all end the same way. An emoji too long for the wire is none.
    pub fn set_avatar(&self, emoji: &str) {
        let emoji = if pack_avatar_set(emoji).is_some() { emoji } else { "" };
        let mut want = self.avatar.want.lock().unwrap();
        if *want != emoji {
            *want = emoji.to_string();
            self.avatar.relay_has_it.store(false, Ordering::Relaxed);
        }
    }

    pub fn room_key(&self) -> [u8; 32] {
        self.room_key
    }

    /// SHA-256 of the TLS certificate the relay presented when this connection
    /// was established — what a browser must pin to join the same relay. Put
    /// it in generated invite links via [`format_join_string_with_hash`] or
    /// [`Self::invite_link`]. `None` only if the TLS stack exposed no peer
    /// certificate. Stale if the relay rotated since connecting (see the
    /// module docs); a CA-issued relay cert makes the hash irrelevant but
    /// harmless.
    pub fn current_cert_hash(&self) -> Option<CertHash> {
        self.cert_hash
    }

    /// A shareable `server|room-id|key|certhash|name` link for the room this
    /// connection is in. `server` is the relay address as the invitee should
    /// type it (`host:port`); the room id and key come from this connection.
    /// `room_name` is the saved name the invitee's add-room dialog pre-fills
    /// (`None`/blank: no 5th field).
    pub fn invite_link(&self, server: &str, room_name: Option<&str>) -> String {
        format_join_string_full(server, &self.room_id, &self.room_key, self.cert_hash.as_ref(), room_name)
    }

    /// Shared nonce sequence for this connection. A future `capture.rs`
    /// draws from this for every video/audio/preview encryption it does, per
    /// spec §5.1 — never construct a second, independent counter.
    pub fn nonce_sequence(&self) -> Arc<NonceSequence> {
        self.nonce_seq.clone()
    }

    /// The underlying QUIC connection, for a future `capture.rs` to send
    /// media datagrams / open preview uni-streams directly.
    pub fn connection(&self) -> quinn::Connection {
        self.connection.clone()
    }

    /// UDP datagrams this connection has received so far (media, acks, keep-alives). Only a
    /// dead path stops it moving; the viewer-recovery driver reads it to tell a dead
    /// connection from one silent stream (`decode::LinkWatch`).
    pub fn udp_rx_datagrams(&self) -> u64 {
        self.connection.stats().udp_rx.datagrams
    }

    /// The ring `capture.rs` records every video frame's datagrams in (spec §6.6).
    pub fn send_ring(&self) -> &SendRing {
        &self.send_ring
    }

    /// Whether the relay speaks NACK (it acked our Hello): only then are lost fragments of what we
    /// send repaired, and only then do requests reach `send_ring`.
    pub fn nack_active(&self) -> bool {
        self.nack_acked.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub async fn announce_stream(
        &self,
        stream_id: StreamId,
        kind: StreamKind,
        label: &str,
        width: u16,
        height: u16,
    ) -> Result<()> {
        self.send_control(&ClientToRelay::AnnounceStream {
            stream_id,
            kind,
            label: label.to_string(),
            width,
            height,
        })
        .await
    }

    /// Motion data of this connection (spec §4.1.2): whether the relay carries it, other people's Motion streams, receivers.
    pub fn motion(&self) -> &Arc<MotionNet> {
        &self.motion
    }

    /// Whether the relay carries Motion streams (it acked our hello): unknown while we are still asking, then yes or no.
    pub fn motion_relay_support(&self) -> MotionSupport {
        self.motion.support()
    }

    /// Sends one motion packet on our Motion stream `stream_id`: encrypted like every media payload (the wire PTS of the frame the packet is
    /// about goes in front of it inside the encryption), fragmented, sent at once. Not paced, never recorded in the retransmit ring
    /// (a lost motion packet is not worth repairing: the viewer just has no generated frame for that pair).
    pub fn send_motion_frame(&self, stream_id: StreamId, curr_wire_pts_us: u64, packet: &[u8]) -> Result<()> {
        let (nonce, counter) = self.nonce_seq.next_nonce(stream_id).map_err(|e| anyhow!("{e}")).context("cannot send another motion packet")?;
        let ciphertext = encrypt_frame(&self.room_key, stream_id, nonce, curr_wire_pts_us, packet).context("failed to encrypt motion packet")?;
        let max = self.connection.max_datagram_size().ok_or_else(|| anyhow!("peer does not support QUIC datagrams"))?;
        let datagrams = crate::fragment::fragment_frame_with_flags(self.conn_id, stream_id, counter, 0, &ciphertext, max).context("failed to fragment motion packet")?;
        for d in datagrams {
            self.connection.send_datagram(Bytes::from(d)).map_err(|e| anyhow!("failed to send motion datagram: {e}"))?;
        }
        Ok(())
    }

    /// The Motion stream that goes with `owner`'s video stream `video_stream_id` (what a viewer subscribes to for frame generation).
    pub fn motion_stream_of(&self, owner: ConnId, video_stream_id: StreamId) -> Option<MotionStreamInfo> {
        self.motion.stream_for(owner, video_stream_id)
    }

    /// Subscribes to the Motion stream of `owner`'s video stream and returns the bounded channel its decrypted frames arrive in
    /// (`MotionFrame { owner, stream_id, pts_us, payload }`; `payload` is for `protocol::motion::decode`; `pts_us` is the sender's wire PTS of
    /// the packet's `curr` frame). No keyframes, NACK, playout buffer or decoder are involved. Dropping the receiver stops the delivery; call
    /// [`Self::unsubscribe_motion`] to tell the relay too. The receiver must be drained: a full channel drops the newest frames.
    pub async fn subscribe_motion(&self, owner: ConnId, video_stream_id: StreamId) -> Result<std::sync::mpsc::Receiver<MotionFrame>> {
        let info = self.motion.stream_for(owner, video_stream_id).ok_or_else(|| anyhow!("that stream offers no motion data"))?;
        let rx = self.motion.register_rx(owner, info.stream_id, crate::motion::wire::RX_CAPACITY);
        if let Err(e) = self.subscribe(owner, info.stream_id).await {
            self.motion.unregister_rx(owner, info.stream_id);
            return Err(e);
        }
        Ok(rx)
    }

    /// [`Self::subscribe_motion`] for a Motion stream whose id is already known: exactly that stream, never a lookup by video
    /// stream (which could name a newer Motion stream by then).
    pub async fn subscribe_motion_stream(&self, owner: ConnId, motion_id: StreamId) -> Result<std::sync::mpsc::Receiver<MotionFrame>> {
        let rx = self.motion.register_rx(owner, motion_id, crate::motion::wire::RX_CAPACITY);
        if let Err(e) = self.subscribe(owner, motion_id).await {
            self.motion.unregister_rx(owner, motion_id);
            return Err(e);
        }
        Ok(rx)
    }

    /// Ends exactly the subscription [`Self::subscribe_motion_stream`] made: the receiver is unregistered first, whether or
    /// not the stream is still known (so its receiving thread always ends), then the relay is told.
    pub async fn unsubscribe_motion_stream(&self, owner: ConnId, motion_id: StreamId) -> Result<()> {
        self.motion.unregister_rx(owner, motion_id);
        self.unsubscribe(owner, motion_id).await
    }

    /// Ends [`Self::subscribe_motion`] (a no-op when there is no such subscription).
    pub async fn unsubscribe_motion(&self, owner: ConnId, video_stream_id: StreamId) -> Result<()> {
        let Some(info) = self.motion.stream_for(owner, video_stream_id) else { return Ok(()) };
        self.motion.unregister_rx(owner, info.stream_id);
        self.unsubscribe(owner, info.stream_id).await
    }

    pub async fn stop_stream(&self, stream_id: StreamId) -> Result<()> {
        self.send_ring.forget(stream_id);
        self.send_control(&ClientToRelay::StopStream { stream_id }).await
    }

    pub async fn subscribe(&self, target: ConnId, stream_id: StreamId) -> Result<()> {
        self.send_control(&ClientToRelay::Subscribe { target, stream_id }).await
    }

    pub async fn unsubscribe(&self, target: ConnId, stream_id: StreamId) -> Result<()> {
        self.send_control(&ClientToRelay::Unsubscribe { target, stream_id }).await
    }

    pub async fn leave(&self) -> Result<()> {
        self.send_control(&ClientToRelay::Leave).await
    }

    /// Why this connection ended, or `None` while it is still open. Lets the
    /// session tell a relay restart (`0x200`) from a transport drop after a
    /// `ClientEvent::ControlClosed`.
    pub fn close_cause(&self) -> Option<CloseCause> {
        self.connection.close_reason().map(|e| CloseCause::from_connection_error(&e))
    }

    /// Leave on purpose: send `Leave` (bounded, so a wedged control stream
    /// cannot hold up an exit), then close the QUIC connection with
    /// [`CLOSE_CLIENT_LEAVE`] so the relay drops us at once instead of after
    /// its idle timeout.
    ///
    /// `Why both:` `Leave` is the protocol's graceful departure, but quinn may
    /// not have put it on the wire by the time the close goes out; the close
    /// alone is already an implicit `Leave` for the relay (spec section 4.1),
    /// so either reaching it is enough. Idempotent and infallible: an already
    /// closed connection makes both steps no-ops.
    pub async fn leave_and_close(&self) {
        let _ = tokio::time::timeout(std::time::Duration::from_millis(200), self.leave()).await;
        self.connection.close(CLOSE_CLIENT_LEAVE.into(), b"leave");
    }

    async fn send_control(&self, msg: &ClientToRelay) -> Result<()> {
        let mut send = self.control_send.lock().await;
        write_control_message(&mut send, msg).await
    }
}

async fn write_control_message(send: &mut quinn::SendStream, msg: &ClientToRelay) -> Result<()> {
    let framed = encode_control_frame(msg)?;
    send.write_all(&framed).await.context("control stream write failed")
}

/// Send a `Join` with the client-info trailer (spec §4.1.1): platform and "version+commit".
async fn write_join(send: &mut quinn::SendStream, msg: &ClientToRelay) -> Result<()> {
    let framed = encode_control_frame_with_trailer(msg, &own_client_info().trailer())?;
    send.write_all(&framed).await.context("control stream write failed")
}

/// What this client tells the relay about itself: `"linux"` / `"windows"` (else the OS name) and
/// `CARGO_PKG_VERSION` plus the git commit when the build knew it (`0.1.0+abc123456`).
pub(crate) fn own_client_info() -> ClientInfo {
    let platform = if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        std::env::consts::OS
    };
    let commit = env!("SSS_GIT_COMMIT");
    let version = if commit.is_empty() {
        env!("CARGO_PKG_VERSION").to_owned()
    } else {
        format!("{}+{commit}", env!("CARGO_PKG_VERSION"))
    };
    // Motion data (frame generation) exists on Linux only: a client of another platform says nothing, and the relay hides Motion streams from it.
    let caps = if cfg!(target_os = "linux") { CAP_MOTION } else { 0 };
    ClientInfo { platform: platform.to_owned(), version, caps }
}

async fn read_control_message(recv: &mut quinn::RecvStream) -> Result<RelayToClient> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf)
        .await
        .context("control stream closed or read error while reading length prefix")?;
    let len = u32::from_be_bytes(len_buf);
    if len > MAX_CONTROL_FRAME_LEN {
        bail!("control frame claims {len} bytes, exceeding the {MAX_CONTROL_FRAME_LEN}-byte cap");
    }
    let mut payload = vec![0u8; len as usize];
    recv.read_exact(&mut payload)
        .await
        .context("control stream closed or read error while reading payload")?;
    decode_control_payload(&payload)
}

async fn control_reader_loop(mut recv: quinn::RecvStream, tx: mpsc::UnboundedSender<ClientEvent>, motion: Arc<MotionNet>) {
    loop {
        match read_control_message(&mut recv).await {
            Ok(RelayToClient::PresenceDelta { event }) => {
                // Motion streams never reach the roster (see `connect`): recorded in `motion`, the event swallowed.
                match &event {
                    PresenceEvent::StreamStarted(info) if motion.observe_started(info) => continue,
                    PresenceEvent::StreamStopped { conn_id, stream_id } if motion.observe_stopped(*conn_id, *stream_id) => continue,
                    PresenceEvent::MemberLeft { conn_id } => motion.observe_member_left(*conn_id),
                    _ => {}
                }
                if tx.send(ClientEvent::PresenceDelta(event)).is_err() {
                    return;
                }
            }
            Ok(RelayToClient::SubscriberCount { stream_id, count }) => {
                // The count of one of our own Motion streams drives the estimator; it is not an event for the session.
                if motion.own_subscriber_count(stream_id, count) {
                    continue;
                }
                if tx.send(ClientEvent::SubscriberCount { stream_id, count }).is_err() {
                    return;
                }
            }
            Ok(RelayToClient::KeyframeRequest { stream_id }) => {
                if tx.send(ClientEvent::KeyframeRequest { stream_id }).is_err() {
                    return;
                }
            }
            Ok(RelayToClient::JoinRejected { reason }) => {
                let _ = tx.send(ClientEvent::ControlClosed(format!(
                    "relay rejected connection after join: {reason:?}"
                )));
                return;
            }
            Ok(RelayToClient::PresenceSnapshot { .. }) => {
                tracing::warn!("received an unexpected second PresenceSnapshot; ignoring");
            }
            Err(e) => {
                let _ = tx.send(ClientEvent::ControlClosed(e.to_string()));
                return;
            }
        }
    }
}

/// Ask the relay to report who watches our streams (spec §9.1): one 1-byte datagram per second,
/// at most 10, until it acknowledges. An older relay drops it as undersized and never answers,
/// which is how the UI knows to show no viewer count at all.
async fn viewers_hello_loop(connection: quinn::Connection, acked: Arc<AtomicBool>) {
    for _ in 0..10 {
        if acked.load(Ordering::Relaxed) || connection.send_datagram(Bytes::from_static(&[VIEWERS_TAG_HELLO])).is_err() {
            return;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Asks the relay to let us announce Motion streams (spec §4.1.2): one 1-byte datagram per second, at most 10, until it acks; ten without
/// an answer means an older relay (support "no"; a late ack still turns it into "yes"). Linux only: elsewhere there is no motion data.
async fn motion_hello_loop(connection: quinn::Connection, motion: Arc<MotionNet>) {
    if !cfg!(target_os = "linux") {
        motion.set_support(MotionSupport::No);
        return;
    }
    for _ in 0..10 {
        if motion.support() == MotionSupport::Yes || connection.send_datagram(Bytes::from_static(&[MOTION_TAG_HELLO])).is_err() {
            return;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    if motion.support() == MotionSupport::Unknown {
        tracing::debug!("the relay did not answer the motion hello: it does not carry motion data");
        motion.set_support(MotionSupport::No);
    }
}

/// Our emoji avatar as the net tasks of one connection share it (spec §9.2).
struct AvatarSync {
    /// What we want the room to show ("" = none).
    want: std::sync::Mutex<String>,
    /// The relay answered our avatar-hello.
    acked: AtomicBool,
    /// The relay's last list agrees with `want` (starts true: nothing wanted, nothing to send).
    relay_has_it: AtomicBool,
}

impl Default for AvatarSync {
    fn default() -> Self {
        Self { want: Default::default(), acked: AtomicBool::new(false), relay_has_it: AtomicBool::new(true) }
    }
}

/// Emoji avatars (spec §9.2): a 1-byte hello every second (at most 10) until the relay acks, which
/// an older relay never does; after that our emoji is re-sent four times a second until the relay's
/// list shows it. The loop ends with the connection.
async fn avatar_loop(connection: quinn::Connection, avatar: Arc<AvatarSync>) {
    let mut hellos = 0;
    for tick in 0u32.. {
        let sent = if !avatar.acked.load(Ordering::Relaxed) {
            if tick % 4 != 0 {
                true
            } else if hellos == 10 {
                return;
            } else {
                hellos += 1;
                connection.send_datagram(Bytes::from_static(&[AVATAR_TAG_HELLO])).is_ok()
            }
        } else if !avatar.relay_has_it.load(Ordering::Relaxed) {
            let want = avatar.want.lock().unwrap().clone();
            connection.send_datagram(Bytes::from(pack_avatar_set(&want).unwrap_or_default())).is_ok()
        } else {
            true
        };
        if !sent {
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// How often the datagram loop polls the reassembler while a frame is being repaired.
const NACK_TICK: Duration = Duration::from_millis(5);

async fn datagram_reader_loop(
    connection: quinn::Connection,
    room_key: [u8; 32],
    tx: mpsc::UnboundedSender<ClientEvent>,
    own_id: ConnId,
    send_ring: Arc<SendRing>,
    nack_acked: Arc<AtomicBool>,
    diag_acked: Arc<AtomicBool>,
    viewers_acked: Arc<AtomicBool>,
    avatar: Arc<AvatarSync>,
    motion: Arc<MotionNet>,
) {
    let mut reassembler = Reassembler::new();
    // Motion streams get a reassembler of their own, always in legacy mode: no NACK requests, no waiting for earlier frames.
    let mut motion_reassembler = Reassembler::new();
    let mut last_poll = Instant::now();
    let mut logged = (crate::fragment::NackStats::default(), 0u64, Instant::now());
    loop {
        let tick = reassembler.has_pending();
        let datagram = tokio::select! {
            d = connection.read_datagram() => match d {
                Ok(d) => Some(d),
                Err(e) => {
                    tracing::debug!("media datagram loop ending: {e}");
                    return;
                }
            },
            _ = async { if tick { tokio::time::sleep(NACK_TICK).await } else { std::future::pending().await } } => None,
        };
        let now = Instant::now();
        let mut frames = Vec::new();
        let mut motion_frames = Vec::new();
        if let Some(datagram) = datagram {
            if datagram.first() == Some(&VIEWERS_TAG_LIST) {
                // Who watches one of our streams (spec §9.1). A media datagram never starts with
                // this byte (its version byte is 0x01), whatever its length.
                if let Some((stream_id, viewers)) = unpack_viewers(&datagram)
                    && tx.send(ClientEvent::Viewers { stream_id, viewers }).is_err()
                {
                    return;
                }
            } else if datagram.first() == Some(&AVATAR_TAG_LIST) {
                // Everyone's emoji (spec §9.2); like the viewer list, longer than a media header
                // and recognised by its tag. Our own entry tells us whether the relay has our emoji.
                if let Some(list) = unpack_avatars(&datagram) {
                    let ours = list.iter().find(|(id, _)| *id == own_id).map_or("", |(_, e)| e.as_str());
                    avatar.relay_has_it.store(ours == *avatar.want.lock().unwrap(), Ordering::Relaxed);
                    if tx.send(ClientEvent::Avatars(list)).is_err() {
                        return;
                    }
                }
            } else if datagram.as_ref() == [AVATAR_TAG_ACK] {
                if !avatar.acked.swap(true, Ordering::Relaxed) {
                    tracing::debug!("the relay carries emoji avatars");
                    let _ = tx.send(ClientEvent::AvatarsSupported);
                }
            } else if datagram.as_ref() == [MOTION_TAG_ACK] {
                if motion.support() != MotionSupport::Yes {
                    tracing::debug!("the relay carries motion data");
                    motion.set_support(MotionSupport::Yes);
                }
            } else if datagram.as_ref() == [VIEWERS_TAG_ACK] {
                if !viewers_acked.swap(true, Ordering::Relaxed) {
                    tracing::debug!("the relay reports who watches our streams");
                    let _ = tx.send(ClientEvent::ViewersSupported);
                }
            } else if is_nack_datagram(&datagram) && datagram[0] == DIAG_TAG_ACK {
                // The relay stores diagnostics uploads (spec §6.7); independent of NACK.
                if !diag_acked.swap(true, Ordering::Relaxed) {
                    tracing::info!("the relay accepts diagnostics uploads");
                }
            } else if is_nack_datagram(&datagram) {
                handle_nack_datagram(&datagram, &connection, own_id, &send_ring, &nack_acked, &mut reassembler);
            } else {
                match MediaHeader::unpack(&datagram) {
                    Ok((header, fragment_payload)) if motion.is_rx(header.conn_id, header.stream_id) => {
                        motion_frames.extend(motion_reassembler.ingest(now, &header, fragment_payload))
                    }
                    Ok((header, fragment_payload)) => frames.extend(reassembler.ingest(now, &header, fragment_payload)),
                    Err(e) => tracing::warn!("dropping malformed media datagram: {e}"),
                }
            }
        }
        if reassembler.has_pending() && now.duration_since(last_poll) >= NACK_TICK {
            last_poll = now;
            let (released, requests) = reassembler.poll(now, connection.rtt());
            frames.extend(released);
            for range in requests {
                let _ = connection.send_datagram(Bytes::copy_from_slice(&range.pack(NACK_TAG_REQUEST)));
            }
        }
        log_nack_activity(&reassembler, &send_ring, &connection, &mut logged);
        for done in motion_frames {
            let nonce = build_nonce(done.conn_id, done.frame_id);
            match decrypt_frame(&room_key, done.stream_id, nonce, &done.ciphertext) {
                Ok((pts_us, payload)) => motion.deliver(MotionFrame { owner: done.conn_id, stream_id: done.stream_id, pts_us, payload }),
                Err(e) => tracing::warn!("dropping motion packet that failed to decrypt: {e}"),
            }
        }
        for done in frames {
            let nonce = build_nonce(done.conn_id, done.frame_id);
            match decrypt_frame(&room_key, done.stream_id, nonce, &done.ciphertext) {
                Ok((pts, payload)) => {
                    let frame = DecryptedMediaFrame {
                        conn_id: done.conn_id,
                        stream_id: done.stream_id,
                        pts,
                        keyframe: done.is_keyframe(),
                        stalled: done.is_stalled(),
                        loss: done.loss,
                        arrival: Some(done.arrival),
                        payload,
                    };
                    if tx.send(ClientEvent::MediaFrame(frame)).is_err() {
                        return;
                    }
                }
                Err(e) => tracing::warn!("dropping media frame that failed to decrypt: {e}"),
            }
        }
    }
}

/// One NACK-family datagram (spec §6.6): the relay's `HelloAck` switches the reassembler to NACK
/// mode, a `Miss` ends the wait for a frame, a forwarded `Request` (we are the stream owner) makes
/// the send ring re-send. Everything is ignored when the feature is off.
fn handle_nack_datagram(
    datagram: &[u8],
    connection: &quinn::Connection,
    own_id: ConnId,
    send_ring: &SendRing,
    nack_acked: &AtomicBool,
    reassembler: &mut Reassembler,
) {
    if !crate::nack::enabled() {
        return;
    }
    match datagram[0] {
        NACK_TAG_HELLO_ACK => {
            nack_acked.store(true, Ordering::Relaxed);
            reassembler.set_nack(true);
        }
        NACK_TAG_MISS => {
            if let Some((_, range)) = NackRange::unpack(datagram) {
                reassembler.nack_miss(&range);
            }
        }
        NACK_TAG_REQUEST => {
            if let Some((_, range)) = NackRange::unpack(datagram)
                && range.conn_id == own_id
            {
                send_ring.resend(connection, &range);
            }
        }
        _ => {}
    }
}

/// Log the NACK counters at most every 5 s, and only when something moved.
fn log_nack_activity(
    reassembler: &Reassembler,
    send_ring: &SendRing,
    connection: &quinn::Connection,
    logged: &mut (crate::fragment::NackStats, u64, Instant),
) {
    if logged.2.elapsed() < Duration::from_secs(5) {
        return;
    }
    let stats = reassembler.stats();
    let resent = send_ring.resent.load(Ordering::Relaxed);
    if stats != logged.0 || resent != logged.1 {
        tracing::info!(
            requests = stats.requests - logged.0.requests,
            fragments_requested = stats.fragments_requested - logged.0.fragments_requested,
            fragments_recovered = stats.fragments_recovered - logged.0.fragments_recovered,
            frames_recovered = stats.frames_recovered - logged.0.frames_recovered,
            frames_abandoned = stats.frames_abandoned - logged.0.frames_abandoned,
            fragments_resent_for_others = resent - logged.1,
            rtt_ms = connection.rtt().as_millis() as u64,
            "NACK activity in the last 5 s"
        );
    }
    *logged = (stats, resent, Instant::now());
}

async fn preview_uni_loop(connection: quinn::Connection, room_key: [u8; 32], tx: mpsc::UnboundedSender<ClientEvent>) {
    loop {
        let recv = match connection.accept_uni().await {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!("preview uni-stream accept loop ending: {e}");
                return;
            }
        };
        tokio::spawn(handle_preview_stream(recv, room_key, tx.clone()));
    }
}

async fn handle_preview_stream(mut recv: quinn::RecvStream, room_key: [u8; 32], tx: mpsc::UnboundedSender<ClientEvent>) {
    // ~30s JPEG previews; 4 MiB is a generous ceiling well above anything a
    // sane preview snapshot should ever be.
    let bytes = match recv.read_to_end(4 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!("failed to read preview uni-stream: {e}");
            return;
        }
    };
    let (header, ciphertext) = match PreviewHeader::unpack(&bytes) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("dropping malformed preview stream: {e}");
            return;
        }
    };
    if header.stream_type != STREAM_TYPE_PREVIEW {
        tracing::warn!("uni-stream had unexpected stream_type {:#x}; ignoring", header.stream_type);
        return;
    }
    let nonce = build_nonce(header.conn_id, header.counter);
    match decrypt_preview(&room_key, header.stream_id, nonce, ciphertext) {
        Ok(jpeg) => {
            let _ = tx.send(ClientEvent::Preview(DecryptedPreview {
                conn_id: header.conn_id,
                stream_id: header.stream_id,
                jpeg,
            }));
        }
        Err(e) => tracing::warn!("dropping preview that failed to decrypt: {e}"),
    }
}

/// Why a relay address (the server field of a join link / the create dialog)
/// is unusable. Kept apart from DNS failures so each gets its own message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerAddrError {
    /// Nothing typed.
    Empty,
    /// No port (`host`), or a bare IPv6 literal without brackets (`::1`).
    NoPort,
    /// A port that is not a number in 1-65535, or an empty host.
    BadPort,
}

impl std::fmt::Display for ServerAddrError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("server address is empty"),
            Self::NoPort => f.write_str("server address needs a port, e.g. host:4433"),
            Self::BadPort => f.write_str("server address has an invalid port (use 1-65535), e.g. host:4433"),
        }
    }
}

impl std::error::Error for ServerAddrError {}

/// Split a relay address into `(host, port)`: `host:port`, `1.2.3.4:port` or
/// `[ipv6]:port` (host returned without the brackets); port 1-65535. A bare
/// host is [`ServerAddrError::NoPort`], never defaulted.
///
/// Why: the relay's default port is 4433 but real deployments use others
/// (41000 on vogelnest.any64.de); silently adding one turns a typo into an
/// opaque timeout. The user hit it 2026-10-15: `ToSocketAddrs` on a bare host
/// fails with "invalid socket address", which read like a DNS failure.
/// Browser twin: `docs/js/core/joinlink.js` `parseServerAddr`.
pub fn parse_server_addr(server: &str) -> Result<(&str, u16), ServerAddrError> {
    let s = server.trim();
    if s.is_empty() {
        return Err(ServerAddrError::Empty);
    }
    let (host, port) = if let Some(rest) = s.strip_prefix('[') {
        let (host, tail) = rest.split_once(']').ok_or(ServerAddrError::BadPort)?;
        match tail.strip_prefix(':') {
            Some(p) => (host, p),
            None if tail.is_empty() => return Err(ServerAddrError::NoPort),
            None => return Err(ServerAddrError::BadPort),
        }
    } else {
        // Exactly one ':' - a second one is a bare IPv6 literal, which has no
        // way to say where the port starts.
        match s.split_once(':') {
            None => return Err(ServerAddrError::NoPort),
            Some((_, p)) if p.contains(':') => return Err(ServerAddrError::NoPort),
            Some(hp) => hp,
        }
    };
    if host.is_empty() || port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ServerAddrError::BadPort);
    }
    match port.parse::<u16>() {
        Ok(p) if p != 0 => Ok((host, p)),
        _ => Err(ServerAddrError::BadPort),
    }
}

async fn resolve_server_addr(server: &str) -> Result<SocketAddr> {
    let (host, port) = parse_server_addr(server)?;
    // `{e}` inline, not `.context`: the UI shows only the outermost message.
    tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| anyhow!("could not resolve host {host:?}: {e}"))?
        .next()
        .ok_or_else(|| anyhow!("host {host:?} resolved to no addresses"))
}

/// Build the one local QUIC endpoint every [`ScreenshareClient::connect`]
/// call shares. See the module docs' "One endpoint, N connections".
///
/// Must be called with a Tokio runtime entered (quinn's `runtime-tokio`
/// feature looks the reactor up at bind time) — both front-ends build this
/// from inside `main.rs`'s entered runtime.
pub fn build_client_endpoint() -> Result<quinn::Endpoint> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut crypto = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .context("failed to configure TLS protocol versions")?
        .dangerous()
        .with_custom_certificate_verifier(SkipServerVerification::new(provider))
        .with_no_client_auth();
    crypto.alpn_protocols = vec![ALPN.to_vec()];

    let quic_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(crypto)
        .context("failed to build QUIC TLS config")?;
    let mut client_config = quinn::ClientConfig::new(Arc::new(quic_crypto));

    // Mirror of the relay's `server/src/transport.rs` defaults; keep the two in
    // step. Why each value (measured, `superdoc/features/relay-transport.md`):
    // - BBR instead of quinn's Cubic: this connection's congestion controller
    //   governs the sharer's uplink. Cubic reads ~1 % random loss as
    //   congestion, shrinks the window below the stream bitrate and the send
    //   queue then silently evicts its oldest datagrams, breaking most frames;
    //   BBR keeps the rate up. `SSSHARE_CC=cubic` goes back (lab/rollback).
    // - 20 s idle timeout, 5 s keep-alive (was 60 s / 15 s): a black-holed
    //   path froze the viewer for up to 60 s before the reconnect logic ran.
    //   quinn takes the minimum of both peers' timeouts, so against an older
    //   relay (60 s) this client's 20 s still wins, and against a newer relay
    //   with an older client the relay's does; keep-alives from either side
    //   keep a quiet connection (dialogs, UI pauses) well inside it.
    let mut transport_config = quinn::TransportConfig::default();
    transport_config
        .max_idle_timeout(Some(
            quinn::IdleTimeout::try_from(std::time::Duration::from_secs(20))
                .expect("20s fits in IdleTimeout"),
        ))
        .keep_alive_interval(Some(std::time::Duration::from_secs(5)));
    if std::env::var("SSSHARE_CC").is_ok_and(|v| v.trim().eq_ignore_ascii_case("cubic")) {
        // lab/rollback only: quinn's default controller
    } else {
        transport_config.congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
    }
    client_config.transport_config(Arc::new(transport_config));

    let mut endpoint = quinn::Endpoint::client("[::]:0".parse().unwrap()).context("failed to bind local UDP socket")?;
    endpoint.set_default_client_config(client_config);
    Ok(endpoint)
}

/// Accepts any server certificate without validation.
///
/// See the module-level "Certificate verification" section: this is a
/// deliberate, spec-acknowledged gap for the native-only phase (§11 defers
/// real cert pinning to a later join-link field), not an oversight. It does
/// NOT weaken the room-key AEAD encryption applied to actual media/preview
/// payloads (§5) — those stay confidential and authenticated end to end
/// regardless of QUIC transport trust.
#[derive(Debug)]
struct SkipServerVerification(Arc<rustls::crypto::CryptoProvider>);

impl SkipServerVerification {
    fn new(provider: Arc<rustls::crypto::CryptoProvider>) -> Arc<Self> {
        Arc::new(Self(provider))
    }
}

impl rustls::client::danger::ServerCertVerifier for SkipServerVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_key() -> [u8; 32] {
        [0x42u8; 32]
    }

    #[test]
    fn server_addr_needs_a_valid_port() {
        use ServerAddrError::*;
        assert_eq!(parse_server_addr("vogelnest.any64.de:41000"), Ok(("vogelnest.any64.de", 41000)));
        assert_eq!(parse_server_addr("  host:1  "), Ok(("host", 1)));
        assert_eq!(parse_server_addr("host:65535"), Ok(("host", 65535)));
        assert_eq!(parse_server_addr("1.2.3.4:4433"), Ok(("1.2.3.4", 4433)));
        assert_eq!(parse_server_addr("[::1]:4433"), Ok(("::1", 4433)));
        assert_eq!(parse_server_addr(""), Err(Empty));
        assert_eq!(parse_server_addr("   "), Err(Empty));
        assert_eq!(parse_server_addr("host"), Err(NoPort));
        assert_eq!(parse_server_addr("1.2.3.4"), Err(NoPort));
        assert_eq!(parse_server_addr("::1"), Err(NoPort), "bare IPv6 has no port");
        assert_eq!(parse_server_addr("[::1]"), Err(NoPort));
        assert_eq!(parse_server_addr("host:0"), Err(BadPort));
        assert_eq!(parse_server_addr("host:70000"), Err(BadPort));
        assert_eq!(parse_server_addr("host:"), Err(BadPort));
        assert_eq!(parse_server_addr("host:abc"), Err(BadPort));
        assert_eq!(parse_server_addr(":4433"), Err(BadPort));
        assert_eq!(parse_server_addr("[::1:4433"), Err(BadPort));
    }

    #[tokio::test]
    async fn connect_errors_tell_a_missing_port_from_a_dns_failure() {
        let e = resolve_server_addr("vogelnest.any64.de").await.unwrap_err().to_string();
        assert_eq!(e, "server address needs a port, e.g. host:4433");
        let e = resolve_server_addr("no-such-host.invalid:4433").await.unwrap_err().to_string();
        assert!(e.starts_with("could not resolve host \"no-such-host.invalid\": "), "{e}");
        assert!(resolve_server_addr("127.0.0.1:4433").await.is_ok());
    }

    #[test]
    fn join_string_round_trip() {
        let room_id: RoomId = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ];
        let key = test_key();
        let joined = format_join_string("relay.example.com:4433", &room_id, &key);
        let parsed = parse_join_string(&joined).unwrap();
        assert_eq!(parsed.server, "relay.example.com:4433");
        assert_eq!(parsed.room_id, room_id);
        assert_eq!(parsed.room_key, key);
        assert_eq!(parsed.cert_hash, None);
        assert_eq!(joined.matches('|').count(), 2, "3-field form has no trailing separator");
    }

    #[test]
    fn join_string_round_trip_with_cert_hash() {
        let room_id: RoomId = [0xabu8; 16];
        let key = test_key();
        let hash = cert_hash_of_der(b"some relay certificate");
        let joined = format_join_string_with_hash("relay.example.com:4433", &room_id, &key, Some(&hash));
        assert_eq!(joined.matches('|').count(), 3);
        assert!(joined.ends_with(&encode_cert_hash(&hash)));
        let parsed = parse_join_string(&joined).unwrap();
        assert_eq!(parsed.server, "relay.example.com:4433");
        assert_eq!(parsed.room_id, room_id);
        assert_eq!(parsed.room_key, key);
        assert_eq!(parsed.cert_hash, Some(hash));
        // `None` falls back to the 3-field form, which also still parses.
        let plain = format_join_string_with_hash("relay.example.com:4433", &room_id, &key, None);
        assert_eq!(plain, format_join_string("relay.example.com:4433", &room_id, &key));
        assert_eq!(parse_join_string(&plain).unwrap().cert_hash, None);
        // Whitespace around a pasted link and a dangling separator are tolerated.
        assert_eq!(parse_join_string(&format!("  {joined}\n")).unwrap().cert_hash, Some(hash));
        assert_eq!(parse_join_string(&format!("{plain}|")).unwrap().cert_hash, None);
    }

    #[test]
    fn join_string_rejects_bad_cert_hash() {
        let base = format_join_string("h:1", &[1u8; 16], &test_key());
        assert!(parse_join_string(&format!("{base}|not-base64!")).is_err());
        assert!(parse_join_string(&format!("{base}|AAAA")).is_err(), "wrong length");
    }

    #[test]
    fn join_string_name_round_trip_all_forms() {
        let (id, key) = ([0x12u8; 16], test_key());
        let hash = cert_hash_of_der(b"cert");
        let hash_s = encode_cert_hash(&hash);
        // name + hash
        let l = format_join_string_full("h:1", &id, &key, Some(&hash), Some("Friday Films"));
        assert!(l.ends_with(&format!("|{hash_s}|Friday%20Films")), "{l}");
        let p = parse_join_string(&l).unwrap();
        assert_eq!((p.name.as_deref(), p.cert_hash), (Some("Friday Films"), Some(hash)));
        // name, no hash: empty 4th field
        let l = format_join_string_full("h:1", &id, &key, None, Some("Movies"));
        assert!(l.ends_with("||Movies"), "{l}");
        let p = parse_join_string(&l).unwrap();
        assert_eq!((p.name.as_deref(), p.cert_hash), (Some("Movies"), None));
        // blank name = old forms
        assert_eq!(format_join_string_full("h:1", &id, &key, None, Some("  ")), format_join_string("h:1", &id, &key));
        assert_eq!(
            format_join_string_full("h:1", &id, &key, Some(&hash), None),
            format_join_string_with_hash("h:1", &id, &key, Some(&hash))
        );
        // old 3/4-field links have no name
        assert_eq!(parse_join_string(&format_join_string("h:1", &id, &key)).unwrap().name, None);
        assert_eq!(parse_join_string(&format!("{}|{hash_s}", format_join_string("h:1", &id, &key))).unwrap().name, None);
        // empty 5th field
        assert_eq!(parse_join_string(&format!("{}||", format_join_string("h:1", &id, &key))).unwrap().name, None);
    }

    #[test]
    fn join_string_name_special_characters() {
        let (id, key) = ([3u8; 16], test_key());
        for name in ["a|b", "100%", "%41", "with space", "Größe Ünï", "Movie \u{1F3AC} night", "~-._ok", "a|b|c|d"] {
            let l = format_join_string_full("h:1", &id, &key, None, Some(name));
            assert_eq!(l.matches('|').count(), 4, "name must not add separators: {l}");
            assert!(l.is_ascii(), "{l}");
            let p = parse_join_string(&l).unwrap();
            assert_eq!(p.name.as_deref(), Some(name), "{l}");
            assert_eq!(p.room_id, id);
        }
        // browser encodeURIComponent output (leaves !'()* alone) decodes too
        let base = format_join_string("h:1", &id, &key);
        assert_eq!(parse_join_string(&format!("{base}||Hi!%20(x)")).unwrap().name.as_deref(), Some("Hi! (x)"));
    }

    #[test]
    fn join_string_bad_name_is_dropped_not_rejected() {
        let base = format_join_string("h:1", &[1u8; 16], &test_key());
        for bad in ["100%", "%4", "%zz", "%FF%FE", "%0A", "   ", "%20%20"] {
            let p = parse_join_string(&format!("{base}||{bad}")).expect("link must still parse");
            assert_eq!(p.name, None, "{bad}");
            assert_eq!(p.room_key, test_key());
        }
        // trimmed, control chars dropped, capped
        assert_eq!(parse_join_string(&format!("{base}||%20%20Hi%0A%20")).unwrap().name.as_deref(), Some("Hi"));
        let long = "x".repeat(200);
        let p = parse_join_string(&format!("{base}||{long}")).unwrap();
        assert_eq!(p.name.unwrap().chars().count(), MAX_LINK_ROOM_NAME_CHARS);
    }

    #[test]
    fn join_string_rejects_wrong_field_count() {
        assert!(parse_join_string("only-one-field").is_err());
        assert!(parse_join_string("server|only-two-fields").is_err());
    }

    #[test]
    fn nonce_sequence_increments_and_matches_layout() {
        let seq = NonceSequence::new(0x0102_0304_0506_0708);
        let (nonce0, c0) = seq.next_nonce(0).unwrap();
        let (nonce1, c1) = seq.next_nonce(5).unwrap();
        assert_eq!(c0, 0);
        assert_eq!(c1, 1);
        assert_eq!(&nonce0[0..8], &0x0102_0304_0506_0708u64.to_be_bytes());
        assert_eq!(&nonce0[8..12], &0u32.to_be_bytes());
        assert_eq!(&nonce1[8..12], &1u32.to_be_bytes());
        // stream_id must NOT affect the nonce (spec §5.1: single shared counter).
        assert_eq!(&nonce0[0..8], &nonce1[0..8]);
    }

    #[test]
    fn nonce_sequence_detects_exhaustion() {
        let seq = NonceSequence {
            conn_id: 1,
            next: AtomicU64::new(u32::MAX as u64),
        };
        let (_, last) = seq.next_nonce(0).unwrap();
        assert_eq!(last, u32::MAX);
        assert!(seq.next_nonce(0).is_err());
    }

    #[test]
    fn encrypt_then_decrypt_frame_round_trips() {
        let key = test_key();
        let nonce = build_nonce(0xAABB_CCDD_EEFF_0011, 42);
        let payload = b"fake h264 access unit bytes";
        let ciphertext = encrypt_frame(&key, 3, nonce, 123_456_789, payload).unwrap();
        let (pts, decrypted) = decrypt_frame(&key, 3, nonce, &ciphertext).unwrap();
        assert_eq!(pts, 123_456_789);
        assert_eq!(decrypted, payload);
    }

    #[test]
    fn decrypt_frame_rejects_tampered_ciphertext() {
        let key = test_key();
        let nonce = build_nonce(1, 1);
        let mut ciphertext = encrypt_frame(&key, 0, nonce, 1, b"hello").unwrap();
        let last = ciphertext.len() - 1;
        ciphertext[last] ^= 0xFF; // flip a bit in the GCM tag
        assert!(decrypt_frame(&key, 0, nonce, &ciphertext).is_err());
    }

    #[test]
    fn decrypt_frame_rejects_wrong_stream_id_aad() {
        let key = test_key();
        let nonce = build_nonce(1, 1);
        let ciphertext = encrypt_frame(&key, 5, nonce, 1, b"hello").unwrap();
        // Decrypting with a different stream_id changes the AAD -> must fail.
        assert!(decrypt_frame(&key, 6, nonce, &ciphertext).is_err());
    }

    #[test]
    fn decrypt_frame_rejects_wrong_key() {
        let key = test_key();
        let mut wrong_key = key;
        wrong_key[0] ^= 0xFF;
        let nonce = build_nonce(1, 1);
        let ciphertext = encrypt_frame(&key, 0, nonce, 1, b"hello").unwrap();
        assert!(decrypt_frame(&wrong_key, 0, nonce, &ciphertext).is_err());
    }

    #[test]
    fn encrypt_then_decrypt_preview_round_trips() {
        let key = test_key();
        let nonce = build_nonce(9, 2);
        let jpeg = b"\xff\xd8\xff\xe0 pretend jpeg bytes \xff\xd9";
        let ciphertext = encrypt_preview(&key, 4, nonce, jpeg).unwrap();
        let decrypted = decrypt_preview(&key, 4, nonce, &ciphertext).unwrap();
        assert_eq!(decrypted, jpeg);
    }

    fn app_closed(code: u32) -> quinn::ConnectionError {
        quinn::ConnectionError::ApplicationClosed(quinn::ApplicationClose { error_code: code.into(), reason: Default::default() })
    }

    #[test]
    fn relay_close_codes_map_to_causes() {
        assert_eq!(CloseCause::from_code(0x200), CloseCause::RelayShutdown);
        assert_eq!(CloseCause::from_code(0x102), CloseCause::RoomFull);
        assert_eq!(CloseCause::from_code(0x101), CloseCause::Malformed);
        assert_eq!(CloseCause::from_code(0), CloseCause::Other);
        assert_eq!(CloseCause::from_code(0x300), CloseCause::Other, "our own leave code is not a relay verdict");
        assert_eq!(CloseCause::from_connection_error(&app_closed(0x200)), CloseCause::RelayShutdown);
        assert_eq!(CloseCause::from_connection_error(&app_closed(0x102)), CloseCause::RoomFull);
        // Transport-level ends carry no code and just get retried.
        assert_eq!(CloseCause::from_connection_error(&quinn::ConnectionError::TimedOut), CloseCause::Other);
        assert_eq!(CloseCause::from_connection_error(&quinn::ConnectionError::Reset), CloseCause::Other);
        assert_eq!(CloseCause::from_connection_error(&quinn::ConnectionError::LocallyClosed), CloseCause::Other);
    }

    #[test]
    fn connect_errors_are_classified_through_their_context_chain() {
        // A typed rejection wins.
        let rejected = anyhow::Error::new(JoinRejectedError(RejectReason::RoomFull)).context("joining");
        assert_eq!(CloseCause::from_error(&rejected), CloseCause::RoomFull);
        assert_eq!(rejected.to_string(), "joining");
        assert_eq!(
            CloseCause::from_error(&anyhow::Error::new(JoinRejectedError(RejectReason::Malformed))),
            CloseCause::Malformed
        );
        assert_eq!(JoinRejectedError(RejectReason::RoomFull).to_string(), "join rejected: RoomFull");
        // A relay close buried under `.context(..)`, as `connect()` produces them.
        let closed = anyhow::Error::new(app_closed(0x200)).context("QUIC handshake failed");
        assert_eq!(CloseCause::from_error(&closed), CloseCause::RelayShutdown);
        // Anything else is a plain retry.
        assert_eq!(CloseCause::from_error(&anyhow!("could not resolve server address")), CloseCause::Other);
        assert_eq!(CloseCause::from_error(&anyhow::Error::new(quinn::ConnectionError::TimedOut)), CloseCause::Other);
    }
}
