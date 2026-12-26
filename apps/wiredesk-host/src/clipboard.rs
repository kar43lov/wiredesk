//! Clipboard sync — Windows side.
//!
//! Symmetric with the Mac client: poll local clipboard, push changes to the
//! peer as ClipOffer + ClipChunks; reassemble incoming and write to local.
//!
//! Supports three formats over the existing `ClipOffer.format` field:
//!   - `FORMAT_TEXT_UTF8` (0) — UTF-8 text (256 KB cap).
//!   - `FORMAT_PNG_IMAGE` (1) — PNG-encoded RGBA image (20 MB encoded cap).
//!   - `FORMAT_FILE` — a single file (20 MB content cap).
//!
//! Single-threaded: invoked from the Session tick loop, so the dedup state
//! doesn't need synchronisation (unlike the Mac side which polls in a
//! background thread).

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use wiredesk_protocol::clip_file::{
    pack_first_chunk, sanitize_basename, unpack_first_chunk, MAX_FILE_BYTES, MAX_FILE_PAYLOAD_BYTES,
};
use wiredesk_protocol::message::{Message, FORMAT_FILE, FORMAT_PNG_IMAGE, FORMAT_TEXT_UTF8};

use crate::clipboard_files;

/// The only four places that touch the OS clipboard.
///
/// Every one of them takes the process-wide lock from
/// [`wiredesk_core::clipboard_lock`] first: the client polls the clipboard on
/// one thread and commits incoming payloads on another, and two concurrent
/// pasteboard calls abort the process on macOS (see that module for the
/// measurement). Routing every call through these helpers is what keeps a new
/// call site from quietly skipping the lock.
#[allow(clippy::disallowed_methods)] // the blessed call site
fn locked_get_text(clip: &mut arboard::Clipboard) -> Result<String, arboard::Error> {
    let _guard = wiredesk_core::clipboard_lock::hold();
    clip.get_text()
}

#[allow(clippy::disallowed_methods)] // the blessed call site
fn locked_get_image(
    clip: &mut arboard::Clipboard,
) -> Result<arboard::ImageData<'static>, arboard::Error> {
    let _guard = wiredesk_core::clipboard_lock::hold();
    clip.get_image()
}

#[allow(clippy::disallowed_methods)] // the blessed call site
fn locked_set_text(clip: &mut arboard::Clipboard, text: String) -> Result<u32, arboard::Error> {
    let _guard = wiredesk_core::clipboard_lock::hold();
    clip.set_text(text)?;
    Ok(clipboard_files::current_clipboard_seq())
}

#[allow(clippy::disallowed_methods)] // the blessed call site
fn locked_set_image(
    clip: &mut arboard::Clipboard,
    img: arboard::ImageData<'_>,
) -> Result<u32, arboard::Error> {
    let _guard = wiredesk_core::clipboard_lock::hold();
    clip.set_image(img)?;
    Ok(clipboard_files::current_clipboard_seq())
}

fn locked_file_path() -> Option<PathBuf> {
    let _guard = wiredesk_core::clipboard_lock::hold();
    clipboard_files::poll_cf_hdrop()
}

#[cfg(all(target_os = "windows", not(test)))]
fn locked_set_file(
    path: &std::path::Path,
) -> Result<Option<u32>, clipboard_files::FileClipboardError> {
    let _guard = wiredesk_core::clipboard_lock::hold();
    clipboard_files::set_cf_hdrop(path)?;
    // The lock serializes this process only. Do not mark a racing Explorer
    // copy as delivered. If verification fails the content hash still
    // prevents an echo, and the next poll can see a user's new file.
    let seq = clipboard_files::current_clipboard_seq();
    Ok((seq != 0
        && clipboard_files::poll_cf_hdrop().as_deref() == Some(path)
        && clipboard_files::current_clipboard_seq() == seq)
        .then_some(seq))
}

const CHANGE_POLL: Duration = Duration::from_millis(40);
const CLIP_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Check the Windows generation before opening the clipboard. A full read
/// still happens at the previous cadence for delayed rendering, resets and
/// platforms without a usable sequence number.
struct PollSchedule {
    last_check: Instant,
    last_read: Instant,
    observed: u32,
    file_sequence: u32,
    retry: Option<u32>,
}

impl PollSchedule {
    fn new(now: Instant, sequence: u32) -> Self {
        Self {
            last_check: now,
            last_read: now,
            observed: sequence,
            file_sequence: sequence,
            retry: None,
        }
    }

    fn written(&mut self, sequence: u32) {
        self.observed = sequence;
        self.retry = None;
    }

    fn due(&mut self, now: Instant, read_sequence: impl FnOnce() -> u32) -> Option<(u32, bool)> {
        let full = now.duration_since(self.last_read) >= CLIP_POLL_INTERVAL;
        if !full && now.duration_since(self.last_check) < CHANGE_POLL {
            return None;
        }
        self.last_check = now;
        let seq = read_sequence();
        let changed = seq != 0 && seq != self.observed;
        if !full && !changed && self.retry != Some(seq) {
            return None;
        }
        self.last_read = now;
        if seq != 0 {
            self.observed = seq;
        }
        // Consume before reading: a successful text/image read can return
        // without ever reaching the file branch.
        let retry = self.retry.take() == Some(seq);
        Some((seq, retry))
    }

    /// Called only if neither text nor an image was readable. A new
    /// generation can be visible while the owner still holds the clipboard.
    /// Keep it eligible until the next check, then retire it even on failure.
    fn probe_file(
        &mut self,
        seq: u32,
        retry: bool,
        probe: impl FnOnce() -> Option<PathBuf>,
    ) -> Option<PathBuf> {
        if seq == 0 || seq == self.file_sequence {
            return None;
        }
        let path = probe();
        if path.is_none() && !retry {
            self.retry = Some(seq);
        } else {
            self.file_sequence = seq;
            self.retry = None;
        }
        path
    }
}

/// Per-chunk byte cap: everything a `ClipChunk` can carry.
///
/// The payload of that message is the 2-byte chunk index followed by the
/// data, so the data fills `MAX_PAYLOAD` minus those two bytes. It was 1024
/// — a number chosen when the chunk had to fit a much smaller payload, and
/// left behind when `MAX_PAYLOAD` grew to 4096; a megabyte image went as
/// 1024 packets where 257 would do. Computed here rather than written out,
/// because that is exactly how 1024 came to be wrong.
///
/// The index is a `u16`, so chunk size also sets the ceiling on a single
/// transfer: 4094 × 65535 ≈ 256 MB, comfortably past the 20 MB file cap.
/// Chunking is a sender-side decision — the peer reassembles by index and
/// the offer's total length — so the two sides need not agree on it.
pub const CHUNK_SIZE: usize = wiredesk_protocol::packet::MAX_PAYLOAD - 2;
const MAX_CLIPBOARD_BYTES: usize = 256 * 1024; // text cap
/// Codex iter2 D3: Session::tick() blocks on `transport.send` for every
/// message returned by `poll()` before reaching `transport.recv()`. A 1 MB
/// image transfer = ~4097 messages × ~22 ms each at 115200 baud = ~90 seconds
/// during which heartbeats and input cannot be received → connection dies on
/// the 6 s heartbeat timeout. Cap how many messages `poll()` returns per call
/// so the tick loop interleaves wire-sends with `recv()`. Remaining chunks
/// sit in `pending_outbox` and drain on subsequent ticks.
const MAX_MESSAGES_PER_POLL: usize = 8;
/// Cap on encoded-PNG length pushed to the peer. Larger payloads are dropped
/// with a warning log (no UI on Host — see Mac client for toast).
/// Encoded-PNG cap. Bumped 1 MB → 20 MB after the BLE transport
/// landed (Plan C): high-res screenshots / multi-monitor captures
/// no longer hit the cap on day-to-day use. Serial users still
/// shouldn't push 20 MB through CH340 (would take ~30 minutes); the
/// cap is generous, not a performance promise.
pub(crate) const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024; // 20 MB encoded

/// Type-tagged hash of the most recent clipboard content owned/observed by us.
/// Mirrors the Mac-side enum (CLAUDE.md explicitly allows this duplication).
/// Image hash is taken over the RGBA buffer because PNG encode is not
/// deterministic across peers.
///
/// **Cross-format dedup gap** (pre-existing, not file-feature-specific):
/// `LastKind` is single-slot — stamping `Text(h)` overwrites a prior
/// `Image(h')` or `File(h'')`. The Mac side uses a multi-slot `LastSeen`
/// struct (separate `text_history` LRU, `image`, `oversize_image`, `file`,
/// `oversize_file`) so it can dedup independently per format on the same
/// poll tick. The Win side gets away with the single slot because the
/// outbound poll path probes text → image → file in priority order and
/// commits at most one format per tick; cross-format aliasing only matters
/// when a single Cmd+C carries multiple formats AND each format flips
/// between identical/different hashes between ticks — rare in practice.
/// Migrating Win to per-kind slots is a follow-up; the gap is not a
/// regression introduced by `FORMAT_FILE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum LastKind {
    #[default]
    None,
    Text(u64),
    Image(u64),
    /// RGBA hash of the most recent image rejected by the size cap. Lets the
    /// poll path short-circuit the expensive RGBA→PNG re-encode for the same
    /// buffer on every poll tick.
    OversizeImage(u64),
    /// Content hash of the most recent file sent or received. Independent of
    /// Image/Text — the system clipboard can carry CF_HDROP alongside other
    /// formats, and the loop-avoidance dedup must not bleed across kinds.
    File(u64),
    /// Path hash of the most recent file rejected by the size cap. Mirrors
    /// `OversizeImage` — lets the poll path short-circuit re-reading the same
    /// oversize file each tick. Hash is over the path string (not content)
    /// because we never read the oversize file's content.
    OversizeFile(u64),
}

impl LastKind {
    /// True when this state has stamped the given RGBA hash either as a
    /// successfully-sent/received image (loop-avoidance dedup) or as an
    /// oversize-rejected image (CPU-saving short-circuit). Symmetric with
    /// the Mac side — duplication is intentional per CLAUDE.md.
    fn matches_image_hash(&self, hash: u64) -> bool {
        matches!(self, LastKind::Image(h) | LastKind::OversizeImage(h) if *h == hash)
    }

    /// True when this state has stamped the given content hash either as a
    /// successfully-sent/received file (loop-avoidance dedup) or as an
    /// oversize-rejected file. Symmetric with `matches_image_hash` — the
    /// poll path uses it to skip re-reading the same file on every tick.
    fn matches_file_hash(&self, hash: u64) -> bool {
        matches!(self, LastKind::File(h) | LastKind::OversizeFile(h) if *h == hash)
    }
}

fn hash_text(s: &str) -> u64 {
    hash_bytes(s.as_bytes())
}

/// Stable hash over arbitrary bytes (RGBA buffers, encoded payloads, …).
fn hash_bytes(bytes: &[u8]) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

/// Encode an arboard `ImageData` (RGBA8) to PNG bytes.
fn encode_rgba_to_png(img: &arboard::ImageData<'_>) -> Result<Vec<u8>, image::ImageError> {
    use image::ImageEncoder;
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out).write_image(
        &img.bytes,
        img.width as u32,
        img.height as u32,
        image::ExtendedColorType::Rgba8,
    )?;
    Ok(out)
}

/// 64 MB upper bound on decoder allocations. Single source of truth for
/// "safe to decode": any PNG whose decoded RGBA buffer would exceed this
/// budget is rejected regardless of per-axis dimensions.
///
/// Codex iter6: a per-axis dimension cap (previously 4096) was strictly more
/// restrictive than the alloc budget — it rejected legitimate widescreen /
/// high-resolution screenshots (5K Retina ≈ 58.6 MB, inside the budget).
/// Dropped per-axis cap; rely on alloc budget + explicit post-decode check
/// for `to_rgba8()` (allocates independently of decoder `Limits`).
const DECODE_MAX_ALLOC: u64 = 64 * 1024 * 1024;

/// Decode PNG bytes to an arboard `ImageData` (RGBA8, owned).
///
/// Codex iter2 D2 + iter3 E1 + iter6: caps decoded allocations so a PNG bomb
/// (palette image expanding to hundreds of MB of RGBA) cannot blow up memory.
/// `image::Limits.max_alloc` covers the decoder's internal buffers; the
/// explicit post-decode `(w * h * 4) > DECODE_MAX_ALLOC` check covers the
/// fresh `to_rgba8()` allocation, which is independent of `Limits`.
fn decode_png_to_rgba(bytes: &[u8]) -> Result<arboard::ImageData<'static>, image::ImageError> {
    use image::GenericImageView;
    use std::io::Cursor;
    let mut limits = image::Limits::default();
    // No max_image_width / max_image_height — alloc budget is the real cap.
    limits.max_alloc = Some(DECODE_MAX_ALLOC);
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), image::ImageFormat::Png);
    reader.limits(limits);
    let dyn_img = reader.decode()?;
    let (w, h) = dyn_img.dimensions();
    let alloc = (w as u64).saturating_mul(h as u64).saturating_mul(4);
    if alloc > DECODE_MAX_ALLOC {
        return Err(image::ImageError::Limits(
            image::error::LimitError::from_kind(image::error::LimitErrorKind::InsufficientMemory),
        ));
    }
    let rgba = dyn_img.to_rgba8();
    let (w, h) = rgba.dimensions();
    Ok(arboard::ImageData {
        width: w as usize,
        height: h as usize,
        bytes: std::borrow::Cow::Owned(rgba.into_raw()),
    })
}

/// Pure size-check helper — used by production poll (`MAX_IMAGE_BYTES`) and
/// by unit tests with a low limit so synthetic 4×4 fixtures hit the path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ImageTooLarge {
    pub png_len: usize,
}

pub(crate) fn check_image_size(png_len: usize, limit: usize) -> Result<(), ImageTooLarge> {
    if png_len > limit {
        Err(ImageTooLarge { png_len })
    } else {
        Ok(())
    }
}

/// Pure-helper error returned when a file's on-disk size exceeds the per-
/// transfer cap. Mirrors `ImageTooLarge` so the poll thread can branch on a
/// typed error without going through `std::io::Error`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileTooLarge {
    pub size_bytes: usize,
}

/// Pure helper used both by the poll thread (with `MAX_FILE_BYTES`) and the
/// unit tests (with a low limit so synthetic fixtures can exercise the
/// oversize branch). Symmetric with `check_image_size`.
pub(crate) fn check_file_size(size_bytes: usize, limit: usize) -> Result<(), FileTooLarge> {
    if size_bytes > limit {
        Err(FileTooLarge { size_bytes })
    } else {
        Ok(())
    }
}

/// Human-readable toast string for files dropped at the size cap. Reports KB
/// like the image variant for consistency between image and file caps.
///
/// Wording diverges from the Mac client's `format_oversize_file_toast` by
/// design: the host surfaces this through a Win11 tray balloon (formal
/// `"X KB > Y KB limit"` reads better) while the Mac side renders into a
/// narrow chrome panel toast (terse phrasing). Same divergence applies to
/// the image-cap path — see `pending_warning` site at the image-too-large
/// branch.
pub(crate) fn format_oversize_file_toast(e: &FileTooLarge, limit: usize) -> String {
    let kb = e.size_bytes / 1024;
    let limit_kb = limit / 1024;
    format!(
        "Clipboard file too large to send: {} KB > {} KB limit. \
         Copy a smaller file.",
        kb, limit_kb
    )
}

/// Result of running the outbound file-poll helper on a single CF_HDROP
/// pasteboard path. Captures both success and the oversize-skip branch so
/// the poll thread (and unit tests) can stamp dedup slots / pending warnings
/// without touching the filesystem from inside the test runner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FilePollOutcome {
    /// File read successfully. Caller emits offer + chunks then stamps
    /// `LastKind::File(hash)`.
    Ready {
        name: String,
        hash: u64,
        packed: Vec<u8>,
    },
    /// File exceeded `limit`. Caller stamps `LastKind::OversizeFile(path_hash)`
    /// and surfaces the toast.
    Oversize { path_hash: u64, err: FileTooLarge },
    /// Path failed sanity (empty basename, IO error, pack failure). Caller
    /// logs at debug and skips this tick without stamping anything.
    Skipped(&'static str),
}

/// Pure(-ish) helper for the outbound file branch. Reads `path`, hashes the
/// content, checks the size cap, and packs the first chunk via
/// `wiredesk_protocol::clip_file::pack_first_chunk`.
///
/// Hashing is over **content** (not filename) — copy-rename-paste produces the
/// same hash → dedup catches it. Path-hash is used only to stamp the oversize
/// slot so a sticky too-big file doesn't re-warn every tick.
///
/// Symmetric with the Mac side's `pack_file_or_warn` — the duplication is
/// intentional per CLAUDE.md (both sides poll their own OS clipboard).
pub(crate) fn pack_file_or_warn(path: &std::path::Path, limit: usize) -> FilePollOutcome {
    use std::fs;

    let name = match path.file_name().and_then(|s| s.to_str()) {
        Some(n) if !n.is_empty() => n.to_owned(),
        _ => return FilePollOutcome::Skipped("empty or non-UTF-8 basename"),
    };

    // Stat first so we can short-circuit oversize files without reading the
    // entire content into memory. `metadata().len()` is u64; cast checked.
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(_) => return FilePollOutcome::Skipped("stat failed"),
    };
    let size_u64 = meta.len();
    let size_usize = size_u64 as usize;
    if (size_u64 as u128) != (size_usize as u128) {
        return FilePollOutcome::Skipped("file larger than usize");
    }

    if let Err(e) = check_file_size(size_usize, limit) {
        // Hash the path (not the content) so the dedup stamp is cheap and
        // stable across ticks without re-reading the oversize file.
        let path_hash = hash_bytes(path.to_string_lossy().as_bytes());
        return FilePollOutcome::Oversize { path_hash, err: e };
    }

    let content = match fs::read(path) {
        Ok(b) => b,
        Err(_) => return FilePollOutcome::Skipped("read failed"),
    };

    let hash = hash_bytes(&content);
    let packed = match pack_first_chunk(&name, &content) {
        Ok(p) => p,
        Err(_) => return FilePollOutcome::Skipped("pack failed"),
    };
    FilePollOutcome::Ready { name, hash, packed }
}

/// Outcome of the startup pre-stamp probe for a CF_HDROP file path.
/// Mirrors the Mac client's `FilePreStampOutcome` — the runtime poll path
/// already has its own oversize toast and dedup logic; the pre-stamp branch
/// just needs to record a hash so we don't re-emit on the first tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FilePreStampOutcome {
    /// File read successfully; caller stamps `LastKind::File(hash)`.
    Stamped { name: String, hash: u64 },
    /// File exceeded `limit`. Caller logs a warning and skips stamping —
    /// stamping the oversize slot would suppress the user's next genuine
    /// attempt to copy that same file (they might want the toast). Let the
    /// runtime poll path handle the toast.
    Oversize { size_bytes: usize },
    /// Path failed sanity (empty basename, IO error, …). Caller logs at
    /// debug and skips.
    Skipped(&'static str),
}

/// Pre-stamp helper for a CF_HDROP path discovered at startup. Symmetric
/// with `pack_file_or_warn` but stripped of the packing step — we don't need
/// to build a wire payload, only the content hash for runtime-poll dedup.
///
/// Pure helper: I/O is unavoidable (we have to read the file to hash content),
/// but pulled out of `stamp_initial` so unit tests can drive it with a
/// `tempfile`-backed path and a low limit.
pub(crate) fn pre_stamp_file_path(path: &std::path::Path, limit: usize) -> FilePreStampOutcome {
    use std::fs;

    let name = match path.file_name().and_then(|s| s.to_str()) {
        Some(n) if !n.is_empty() => n.to_owned(),
        _ => return FilePreStampOutcome::Skipped("empty or non-UTF-8 basename"),
    };

    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(_) => return FilePreStampOutcome::Skipped("stat failed"),
    };
    let size_u64 = meta.len();
    let size_usize = size_u64 as usize;
    if (size_u64 as u128) != (size_usize as u128) {
        return FilePreStampOutcome::Skipped("file larger than usize");
    }

    if check_file_size(size_usize, limit).is_err() {
        return FilePreStampOutcome::Oversize {
            size_bytes: size_usize,
        };
    }

    let content = match fs::read(path) {
        Ok(b) => b,
        Err(_) => return FilePreStampOutcome::Skipped("read failed"),
    };

    let hash = hash_bytes(&content);
    FilePreStampOutcome::Stamped { name, hash }
}

/// Build a `ClipOffer` + N `ClipChunk` messages for one payload. Pure helper.
fn build_offer_and_chunks(format: u8, payload: &[u8]) -> Vec<Message> {
    let mut msgs = Vec::with_capacity(1 + payload.len().div_ceil(CHUNK_SIZE));
    msgs.push(Message::ClipOffer {
        format,
        total_len: payload.len() as u32,
    });
    for (idx, chunk) in payload.chunks(CHUNK_SIZE).enumerate() {
        msgs.push(Message::ClipChunk {
            index: idx as u16,
            data: chunk.to_vec(),
        });
    }
    msgs
}

/// Hash the current clipboard content so the first poll-tick after startup
/// short-circuits via the `LastKind` dedup. Without this, a host restart
/// re-uploads whatever the user already had on the Win clipboard.
///
/// Probe order: text → image → file (Task 9b). Whichever lands first wins —
/// the system clipboard can hold all three, but the poll loop is single-
/// slotted (`self.last: LastKind`) so we can only stamp one. Matches the
/// poll() probe precedence: text takes priority, then image, then file.
fn stamp_initial(
    clip: Option<&mut arboard::Clipboard>,
    poll_file: impl FnOnce() -> Option<PathBuf>,
) -> LastKind {
    if let Some(clip) = clip {
        if let Ok(text) = locked_get_text(clip) {
            if !text.is_empty() {
                log::info!(
                    "clipboard: pre-stamped existing text ({} bytes) — not sending on startup",
                    text.len()
                );
                return LastKind::Text(hash_text(&text));
            }
        }
        if let Ok(img) = locked_get_image(clip) {
            log::info!(
                "clipboard: pre-stamped existing image ({}x{}) — not sending on startup",
                img.width,
                img.height
            );
            return LastKind::Image(hash_bytes(&img.bytes));
        }
    }
    // File probe goes through the CF_HDROP FFI rather than arboard (which
    // doesn't expose file URLs). Skipped on non-Windows builds — the host
    // crate compiles on macOS for the dev loop, but `poll_cf_hdrop` returns
    // None there. Oversize files log a warning and don't stamp so the
    // runtime poll path is free to fire its toast on the first tick.
    if let Some(path) = poll_file() {
        match pre_stamp_file_path(&path, MAX_FILE_BYTES) {
            FilePreStampOutcome::Stamped { name, hash } => {
                log::info!(
                    "clipboard: pre-stamped existing file '{name}' ({} content hash) — not sending on startup",
                    hash
                );
                return LastKind::File(hash);
            }
            FilePreStampOutcome::Oversize { size_bytes } => {
                log::warn!(
                    "clipboard: pre-existing file at {} is {} bytes (over {} cap) — skipping stamp; runtime poll will surface the warning",
                    path.display(),
                    size_bytes,
                    MAX_FILE_BYTES,
                );
            }
            FilePreStampOutcome::Skipped(reason) => {
                log::debug!(
                    "clipboard: pre-existing file at {} not stamped — {reason}",
                    path.display()
                );
            }
        }
    }
    LastKind::None
}

pub struct ClipboardSync {
    clip: Option<arboard::Clipboard>,
    last: LastKind,
    schedule: PollSchedule,

    // Reassembly state for incoming offers.
    expected_len: u32,
    expected_format: u8,
    received_total: u32,
    received: BTreeMap<u16, Vec<u8>>,

    // Progress counters — atomics so the always-on-top overlay (separate
    // UI thread) can poll without locking. Host stays single-threaded for
    // mutation: only the session-thread bumps these.
    //   - incoming_*: written by `on_offer` / `on_chunk` / `commit` /
    //     `reset_reassembly`.
    //   - outgoing_*: written by `poll()` (sets total when transfer starts,
    //     bumps progress per chunk drained from the outbox; cleared once
    //     progress reaches total or `reset()` runs).
    incoming_progress: Arc<AtomicU64>,
    incoming_total: Arc<AtomicU64>,
    outgoing_progress: Arc<AtomicU64>,
    outgoing_total: Arc<AtomicU64>,

    /// Codex iter2 D3: pending outbound messages from a started transfer.
    /// `poll()` builds the full offer+chunks list once, pushes everything
    /// here, and returns at most `MAX_MESSAGES_PER_POLL`. Subsequent ticks
    /// drain the rest. This keeps Session::tick interleaving sends with
    /// recv() so heartbeats and input keep flowing during image transfers.
    pending_outbox: VecDeque<Message>,

    /// Transient warning the UI should surface (e.g., "image too large to
    /// send"). Set inside `poll()`; consumed by the session thread once per
    /// tick via [`take_warning`]. Single-slot — repeated warnings within a
    /// tick overwrite the previous (rare; oversize-skip is the only writer).
    pending_warning: Option<String>,

    /// Runtime toggle (Settings → Receive files): when off, incoming file
    /// offers (`format = FORMAT_FILE`) are declined with `ClipDecline` and
    /// no reassembly state is armed. Mirrors the Mac side's flag (Task 7a).
    /// Wired through `with_counters` — Settings UI surfaces it in Task 8.
    receive_files: Arc<AtomicBool>,

    /// Optional override for the cache directory used by inbound file
    /// commits. Production code leaves this `None` and the commit path falls
    /// back to `%TEMP%\WireDesk` (with `dirs::cache_dir()` and
    /// `std::env::temp_dir()` as further fallbacks). Tests inject a tempdir
    /// so the file-write branch can be exercised without polluting the real
    /// cache. Mirror of the Mac client `IncomingClipboard.cache_dir_override`.
    cache_dir_override: Option<PathBuf>,
    /// Path of the file most recently materialized by `commit_file()`. Tracked
    /// so that `reset()` (called on disconnect / new HelloAck / mid-transfer
    /// abort) can remove a partially-written file rather than leaving stale
    /// fragments in the cache. Cleared after a successful commit_file.
    in_flight_file_path: Option<PathBuf>,

    /// Test-only sink — captures the last successfully committed payload so
    /// unit tests can assert on outcomes without depending on a live arboard
    /// clipboard backend.
    #[cfg(test)]
    last_committed: Option<CommittedPayload>,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CommittedPayload {
    Text(String),
    Image {
        width: usize,
        height: usize,
        bytes: Vec<u8>,
    },
    /// File materialized into the cache dir. Carries the absolute path, the
    /// sanitized basename used to compose it, and the raw content bytes so
    /// tests can assert on byte-equal roundtrip.
    File {
        path: PathBuf,
        name: String,
        content: Vec<u8>,
    },
}

/// Bundle of progress atomics shared between `ClipboardSync` and any
/// external observer (the always-on-top transfer overlay). All four counters
/// are owned by the session thread; the overlay thread only reads them.
#[derive(Clone, Default)]
pub struct ProgressCounters {
    pub outgoing_progress: Arc<AtomicU64>,
    pub outgoing_total: Arc<AtomicU64>,
    pub incoming_progress: Arc<AtomicU64>,
    pub incoming_total: Arc<AtomicU64>,
}

impl ClipboardSync {
    /// Convenience shim with a default-on `receive_files` toggle. Task 8
    /// moved every production call site to `with_counters_and_toggles` so
    /// this lives on for legacy/test use. `#[allow(dead_code)]` is set
    /// because the workspace `-D warnings` lint would otherwise flag it.
    #[allow(dead_code)]
    pub fn with_counters(counters: ProgressCounters) -> Self {
        Self::with_counters_and_toggles(counters, Arc::new(AtomicBool::new(true)))
    }

    /// Full constructor — used by the session thread once Task 8 wires the
    /// runtime `receive_files` toggle from Settings UI. Existing callers go
    /// through `with_counters` which defaults the flag to `true`.
    pub fn with_counters_and_toggles(
        counters: ProgressCounters,
        receive_files: Arc<AtomicBool>,
    ) -> Self {
        let mut clip = arboard::Clipboard::new().ok();
        // Pre-stamp existing clipboard content so a fresh host process
        // doesn't try to push whatever the user happened to leave on the
        // Win clipboard from a previous session (or from a foreign app).
        // Only the user's NEXT explicit Cmd+C produces a different hash
        // and triggers a real outbound sync.
        let sequence = clipboard_files::current_clipboard_seq();
        let initial_last = stamp_initial(clip.as_mut(), locked_file_path);
        Self {
            clip,
            last: initial_last,
            schedule: PollSchedule::new(Instant::now(), sequence),
            expected_len: 0,
            expected_format: 0,
            received_total: 0,
            received: BTreeMap::new(),
            incoming_progress: counters.incoming_progress,
            incoming_total: counters.incoming_total,
            outgoing_progress: counters.outgoing_progress,
            outgoing_total: counters.outgoing_total,
            pending_outbox: VecDeque::new(),
            pending_warning: None,
            receive_files,
            cache_dir_override: None,
            in_flight_file_path: None,
            #[cfg(test)]
            last_committed: None,
        }
    }

    /// Test constructor — skips arboard init (which would fail in headless CI
    /// without a window server) and lets us inspect committed payloads.
    #[cfg(test)]
    fn new_for_test() -> Self {
        Self {
            clip: None,
            last: LastKind::None,
            schedule: PollSchedule::new(Instant::now(), 0),
            expected_len: 0,
            expected_format: 0,
            received_total: 0,
            received: BTreeMap::new(),
            incoming_progress: Arc::new(AtomicU64::new(0)),
            incoming_total: Arc::new(AtomicU64::new(0)),
            outgoing_progress: Arc::new(AtomicU64::new(0)),
            outgoing_total: Arc::new(AtomicU64::new(0)),
            pending_outbox: VecDeque::new(),
            pending_warning: None,
            receive_files: Arc::new(AtomicBool::new(true)),
            cache_dir_override: None,
            in_flight_file_path: None,
            last_committed: None,
        }
    }

    /// Test constructor that keeps the production counters and toggle but
    /// leaves `clip` empty.
    ///
    /// `Session::new` builds its `ClipboardSync` through this, so no unit test
    /// ever reaches the real system clipboard. That is not only hygiene — it
    /// was the whole `wiredesk-host` suite's flake: three `session::tests`
    /// each opened a clipboard and read it, libtest ran them on separate
    /// threads, and concurrent pasteboard reads abort the process on macOS
    /// (`wiredesk_core::clipboard_lock`). Reading the developer's actual
    /// clipboard from a unit test is the other half of the reason.
    #[cfg(test)]
    pub(crate) fn new_for_test_with(
        counters: ProgressCounters,
        receive_files: Arc<AtomicBool>,
    ) -> Self {
        Self {
            incoming_progress: counters.incoming_progress,
            incoming_total: counters.incoming_total,
            outgoing_progress: counters.outgoing_progress,
            outgoing_total: counters.outgoing_total,
            receive_files,
            ..Self::new_for_test()
        }
    }

    /// Test-only: redirect file commits to a caller-provided directory so
    /// tempdir-backed tests don't pollute the real `%TEMP%\WireDesk`. Mirror
    /// of the Mac client's `IncomingClipboard::set_cache_dir_override`.
    #[cfg(test)]
    fn set_cache_dir_override(&mut self, dir: PathBuf) {
        self.cache_dir_override = Some(dir);
    }

    /// Test-only setter — flips the `receive_files` Arc so tests can exercise
    /// both the accept and the ClipDecline branches without spinning the
    /// real Settings wiring.
    #[cfg(test)]
    pub(crate) fn set_receive_files_for_test(&self, on: bool) {
        self.receive_files.store(on, Ordering::Relaxed);
    }

    /// Drain the most recent warning, if any. Called by the session thread
    /// after every tick — a `Some(msg)` is forwarded to the tray UI as a
    /// balloon notification ("image too large", etc.).
    pub fn take_warning(&mut self) -> Option<String> {
        self.pending_warning.take()
    }

    /// Stash a warning to be surfaced as a tray-balloon on the next
    /// session tick. Task 7d: session.rs uses this from the ClipDecline
    /// handler so the Win user sees a UI notification when the Mac peer
    /// refuses a file (parity with Mac's `TransportEvent::Toast`).
    pub fn push_warning(&mut self, msg: String) {
        self.pending_warning = Some(msg);
    }

    /// `true` while either side of clipboard sync is mid-transfer:
    /// outgoing chunks queued in `pending_outbox`, or incoming reassembly
    /// armed by a `ClipOffer` and not yet committed/aborted. Used by
    /// `Session::tick` to extend the heartbeat timeout while the wire is
    /// saturated by a large image — at 11 KB/s an 80 KB image takes ~7 s,
    /// during which the peer's heartbeats can be drowned out by chunk
    /// traffic and the strict 6 s timeout would falsely disconnect.
    pub fn transfer_in_flight(&self) -> bool {
        self.expected_len > 0 || !self.pending_outbox.is_empty()
    }

    /// Drop everything currently queued in `pending_outbox`. Called when
    /// the peer signals `ClipDecline` — they don't want this transfer,
    /// no point spending wire bandwidth on chunks they'll discard.
    /// Also resets the outgoing-progress counters so the UI doesn't
    /// stick at a stale percentage. Returns the number of packets
    /// dropped for logging purposes.
    pub fn cancel_outgoing(&mut self) -> usize {
        let n = self.pending_outbox.len();
        self.pending_outbox.clear();
        self.outgoing_progress.store(0, Ordering::Relaxed);
        self.outgoing_total.store(0, Ordering::Relaxed);
        n
    }

    /// Drain up to `MAX_MESSAGES_PER_POLL` messages from `pending_outbox`
    /// into a fresh Vec. Returned to the caller in arrival order. Any
    /// `ClipChunk` removed from the queue bumps `outgoing_progress` so the
    /// overlay sees per-chunk progress (matches Mac's writer-thread bump).
    /// The counters are NOT cleared on completion — the overlay latches the
    /// 100% state for ~1 s before fading out, and then the next transfer's
    /// `outgoing_total` write replaces the value naturally.
    fn drain_outbox(&mut self) -> Vec<Message> {
        let n = self.pending_outbox.len().min(MAX_MESSAGES_PER_POLL);
        let drained: Vec<Message> = self.pending_outbox.drain(..n).collect();
        for m in &drained {
            if let Message::ClipChunk { data, .. } = m {
                self.outgoing_progress
                    .fetch_add(data.len() as u64, Ordering::Relaxed);
            }
        }
        drained
    }

    /// Called from session.tick(). Returns up to `MAX_MESSAGES_PER_POLL`
    /// messages to send. If a transfer is in flight (pending_outbox not
    /// empty) drain that batch first — DO NOT probe the local clipboard
    /// again, otherwise a 4097-message image transfer would be
    /// interleaved with new offers spawning more chunks. Only after the
    /// outbox empties does the next change-counter check run.
    pub fn poll(&mut self) -> Vec<Message> {
        if !self.pending_outbox.is_empty() {
            return self.drain_outbox();
        }
        let Some(clip) = self.clip.as_mut() else {
            return Vec::new();
        };
        let Some((seq, retry)) = self
            .schedule
            .due(Instant::now(), clipboard_files::current_clipboard_seq)
        else {
            return Vec::new();
        };

        // 1) Text path.
        //
        // TODO: probe image even when text exists (codex C3). Rich
        // selections (web page with text + image) put BOTH on the
        // clipboard; we currently only forward the text. Two-phase
        // probe in the same tick would need LastKind split into
        // independent text and image hashes — deferred. See ignored
        // test `host_c3_rich_selection_image_dropped`.
        match locked_get_text(clip) {
            Ok(text) if !text.is_empty() => {
                let hash = hash_text(&text);
                if matches!(self.last, LastKind::Text(h) if h == hash) {
                    return Vec::new();
                }
                // Codex iter3 E2 (acceptable): sender dedup is set on enqueue,
                // not on successful send. If transport fails mid-transfer,
                // retry happens only when clipboard content changes again.
                // Acceptable: heartbeat covers disconnect within 6s, app
                // restart clears state.
                self.last = LastKind::Text(hash);

                let bytes = text.as_bytes();
                if bytes.len() > MAX_CLIPBOARD_BYTES {
                    log::warn!(
                        "clipboard: skipping push — {} bytes exceeds limit",
                        bytes.len()
                    );
                    return Vec::new();
                }

                log::info!("clipboard: sending text to peer ({} bytes)", bytes.len());
                // Stamp totals BEFORE drain so the overlay's first read sees
                // a non-zero total and renders the in-flight string. Reset
                // progress to 0 — a previous transfer may have left it at
                // its terminal value (we keep it there so the 100% latch
                // works on the receiver side).
                self.outgoing_total
                    .store(bytes.len() as u64, Ordering::Relaxed);
                self.outgoing_progress.store(0, Ordering::Relaxed);
                self.pending_outbox
                    .extend(build_offer_and_chunks(FORMAT_TEXT_UTF8, bytes));
                return self.drain_outbox();
            }
            _ => {} // fall through to image probe
        }

        // 2) Image path.
        //
        // Wrapped in a labeled block so each early-exit falls through to the
        // file probe below. The OS clipboard can carry CF_HDROP alongside
        // text/image (rich Explorer copy); a stale image dedup must not
        // suppress a fresh file sync. Mirror of the Mac side's `'image:`
        // refactor in Task 6b.
        'image: {
            let img = match locked_get_image(clip) {
                Ok(i) => i,
                Err(_) => break 'image, // not an image
            };

            let hash = hash_bytes(&img.bytes);
            // Short-circuit BEFORE the expensive RGBA→PNG encode for both:
            // - already-sent images (LastKind::Image),
            // - already-rejected oversized images (LastKind::OversizeImage).
            // Otherwise every poll tick re-encodes (~30-150 ms CPU) and re-logs
            // the warning for the SAME oversize buffer.
            if self.last.matches_image_hash(hash) {
                break 'image;
            }

            let png = match encode_rgba_to_png(&img) {
                Ok(p) => p,
                Err(e) => {
                    log::warn!("clipboard: PNG encode failed: {e}");
                    break 'image;
                }
            };

            if let Err(e) = check_image_size(png.len(), MAX_IMAGE_BYTES) {
                log::warn!(
                    "clipboard: image too large ({} bytes, limit {}), skipping",
                    e.png_len,
                    MAX_IMAGE_BYTES
                );
                // Surface a transient UI notification — the host has no chrome
                // panel of its own, so without this the user only sees a log
                // entry and an unexplained "no transfer started" silence. The
                // session thread takes the warning out via `take_warning` and
                // forwards it as a balloon notification.
                let kb = e.png_len / 1024;
                let limit_kb = MAX_IMAGE_BYTES / 1024;
                self.pending_warning = Some(format!(
                    "Clipboard image too large to send: {} KB > {} KB limit. \
                     Copy a smaller selection.",
                    kb, limit_kb
                ));
                // Stamp the RGBA hash so the next poll tick short-circuits for
                // the same buffer. A new RGBA (user re-copied) gives a new hash
                // and re-tries the encode path.
                self.last = LastKind::OversizeImage(hash);
                break 'image;
            }

            // Codex iter3 E2 (acceptable): sender dedup is set on enqueue, not
            // on successful send. If transport fails mid-transfer, retry happens
            // only when clipboard content changes again. Acceptable: heartbeat
            // covers disconnect within 6s, app restart clears state.
            self.last = LastKind::Image(hash);
            log::info!("clipboard: sending image to peer ({} bytes)", png.len());
            self.outgoing_total
                .store(png.len() as u64, Ordering::Relaxed);
            self.outgoing_progress.store(0, Ordering::Relaxed);
            self.pending_outbox
                .extend(build_offer_and_chunks(FORMAT_PNG_IMAGE, &png));
            return self.drain_outbox();
        }

        // 3) File path. Same shape as Mac side's outbound file branch:
        // probe CF_HDROP, run pack_file_or_warn, dedup vs LastKind::File /
        // OversizeFile. File sync is always-on at outbound — the runtime
        // toggle (`receive_files`) lives on the receive side (Task 7a).
        'file: {
            // Gate on the clipboard sequence number (Win equivalent of the
            // Mac `changeCount`): only probe for a file when the clipboard
            // actually changed since our last file probe. This is what stops
            // per-tick re-emits now that the file branch no longer stamps a
            // sender-side dedup hash on enqueue — and dropping that stamp is
            // what lets a re-copy of the same file after a peer ClipDecline
            // or cancel be re-sent (Codex review). Loop-avoidance for the
            // Mac→Host receive path still works: `commit_file` stamps
            // `LastKind::File(hash)` before writing CF_HDROP, and the
            // `matches_file_hash` check below consults that stamp.
            let path = match self.schedule.probe_file(seq, retry, locked_file_path) {
                Some(p) => p,
                None => break 'file,
            };

            match pack_file_or_warn(&path, MAX_FILE_BYTES) {
                FilePollOutcome::Ready { name, hash, packed } => {
                    // Dedup only against the commit/receive stamp (loop
                    // avoidance) — NOT a send-enqueue stamp. See the seq-gate
                    // comment above for why we no longer stamp on send.
                    if self.last.matches_file_hash(hash) {
                        break 'file;
                    }
                    log::info!(
                        "clipboard: sending file '{}' to peer ({} packed bytes)",
                        name,
                        packed.len(),
                    );
                    self.outgoing_total
                        .store(packed.len() as u64, Ordering::Relaxed);
                    self.outgoing_progress.store(0, Ordering::Relaxed);
                    self.pending_outbox
                        .extend(build_offer_and_chunks(FORMAT_FILE, &packed));
                    return self.drain_outbox();
                }
                FilePollOutcome::Oversize { path_hash, err } => {
                    // Use the path hash (not content hash) to stamp the
                    // oversize slot — we never read the content, and a
                    // different file at the same path will eventually
                    // shift the user to copy something new.
                    if self.last.matches_file_hash(path_hash) {
                        break 'file;
                    }
                    log::warn!(
                        "clipboard: file too large ({} bytes, limit {}), skipping",
                        err.size_bytes,
                        MAX_FILE_BYTES,
                    );
                    self.pending_warning = Some(format_oversize_file_toast(&err, MAX_FILE_BYTES));
                    self.last = LastKind::OversizeFile(path_hash);
                }
                FilePollOutcome::Skipped(reason) => {
                    log::debug!("clipboard: file poll skipped — {reason}");
                }
            }
        }

        Vec::new()
    }

    /// Mirrors the Mac client's `IncomingClipboard::on_offer`: returns
    /// `Some(Message::ClipDecline { format })` when the offer is rejected
    /// for a *peer-policy* reason (Settings toggle off). The session loop
    /// must forward the decline back so the sender drops its outbox and
    /// stops saturating the wire with chunks we're about to discard.
    /// Unsupported formats and over-cap offers return `None` — those are
    /// "the peer is broken" cases, not policy refusals.
    pub fn on_offer(&mut self, format: u8, total_len: u32) -> Option<Message> {
        // Abort an in-progress reassembly if a new offer arrives mid-transfer.
        if self.received_total > 0 && self.received_total < self.expected_len {
            log::warn!(
                "clipboard: incoming offer aborted previous reassembly ({} of {} bytes accumulated)",
                self.received_total,
                self.expected_len
            );
        }
        // Reject unknown format values BEFORE arming reassembly. Without this
        // a peer could send `ClipOffer { format=99, total_len=u32::MAX }` and
        // we'd accept up to 4 GB of chunks (the per-format size cap below
        // only fires for known formats). Reset state and bail out — chunks
        // for the unknown format will hit the expected_len==0 guard in
        // on_chunk and be dropped.
        if format != FORMAT_TEXT_UTF8 && format != FORMAT_PNG_IMAGE && format != FORMAT_FILE {
            log::warn!("clipboard: incoming offer with unsupported format {format}, ignoring");
            self.expected_len = 0;
            self.expected_format = 0;
            self.received.clear();
            self.received_total = 0;
            self.incoming_total.store(0, Ordering::Relaxed);
            self.incoming_progress.store(0, Ordering::Relaxed);
            return None;
        }
        // Runtime toggle (Settings → Receive files): drop incoming file
        // offers when the user disabled file receive. The text/image path
        // has no per-format receive toggle today — only files do — so this
        // check is FORMAT_FILE-specific.
        if format == FORMAT_FILE && !self.receive_files.load(Ordering::Relaxed) {
            log::info!(
                "clipboard: incoming file offer ({total_len} bytes) declined — receive_files disabled"
            );
            self.expected_len = 0;
            self.expected_format = 0;
            self.received.clear();
            self.received_total = 0;
            self.incoming_total.store(0, Ordering::Relaxed);
            self.incoming_progress.store(0, Ordering::Relaxed);
            return Some(Message::ClipDecline { format });
        }
        // Bound peer-supplied total_len to local caps before allocating any
        // state. Without this a malicious or buggy peer could ask us to
        // allocate up to 4 GB inside `commit()` (Vec::with_capacity).
        let total_len_usize = total_len as usize;
        let over_cap = match format {
            FORMAT_PNG_IMAGE => total_len_usize > MAX_IMAGE_BYTES,
            FORMAT_TEXT_UTF8 => total_len_usize > MAX_CLIPBOARD_BYTES,
            // File cap = MAX_FILE_BYTES + MAX_FILENAME_LEN + 2-byte name_len
            // header. Centralised in `clip_file::MAX_FILE_PAYLOAD_BYTES` so
            // both sides stay in sync with `pack_first_chunk`'s wire layout.
            FORMAT_FILE => total_len_usize > MAX_FILE_PAYLOAD_BYTES,
            _ => false,
        };
        if over_cap {
            log::warn!(
                "clipboard: incoming offer too large (format={format}, {total_len} bytes), ignoring"
            );
            // Leave reassembly state reset — chunks for this oversized offer
            // will be dropped by on_chunk's expected_len==0 guard. Note we
            // do NOT call the full `reset()` here because that would also
            // clear `pending_outbox` and `self.last` (sender state), which
            // are unrelated to a receive-side cap rejection.
            self.reset_reassembly();
            // Drop any hypothetical partial file from a prior aborted commit
            // — the cap-rejected offer is unrelated, but the slot must not
            // outlive an inbound state transition.
            if let Some(path) = self.in_flight_file_path.take() {
                let _ = std::fs::remove_file(&path);
            }
            return None;
        }
        self.expected_len = total_len;
        self.expected_format = format;
        self.received.clear();
        self.received_total = 0;
        self.incoming_total
            .store(total_len as u64, Ordering::Relaxed);
        self.incoming_progress.store(0, Ordering::Relaxed);
        log::info!("clipboard.recv START format={format} total={total_len} bytes");
        None
    }

    pub fn on_chunk(&mut self, index: u16, data: Vec<u8>) {
        // Drop chunks that arrive without (or after) an active offer:
        // - oversized offer was rejected (expected_len stays 0),
        // - chunks arrive before any offer,
        // - chunks arrive after a successful commit() zeroed expected_len.
        // Without this guard, BTreeMap::insert grows unbounded (memory leak).
        if self.expected_len == 0 {
            log::warn!("clipboard.recv chunk idx={index} dropped (no active offer)");
            return;
        }

        let added = data.len() as u32;
        // Only count this chunk if its index hasn't been seen before.
        // BTreeMap::insert silently overwrites duplicates, which would let
        // a duplicated index pump received_total over expected_len with a
        // truncated buffer — silent corruption.
        if self.received.insert(index, data).is_none() {
            // saturating_add: a malicious peer could otherwise overflow u32
            // by spamming chunks past expected_len before the >= guard fires.
            let prev_total = self.received_total;
            self.received_total = self.received_total.saturating_add(added);
            self.incoming_progress
                .fetch_add(added as u64, Ordering::Relaxed);
            // Milestone logging — every 25% of expected_len.
            if self.expected_len > 0 {
                let prev_q = (prev_total * 4) / self.expected_len.max(1);
                let new_q = (self.received_total * 4) / self.expected_len.max(1);
                if new_q > prev_q {
                    log::info!(
                        "clipboard.recv {}/{} bytes ({}%)",
                        self.received_total,
                        self.expected_len,
                        (self.received_total * 100) / self.expected_len.max(1)
                    );
                }
            }
        }

        if self.received_total >= self.expected_len {
            log::info!(
                "clipboard.recv DONE {} bytes ({} chunks) → commit",
                self.received_total,
                self.received.len()
            );
            self.commit();
        }
    }

    /// Test-only accessor — lets session.rs unit tests verify that the
    /// reset() call on disconnect / heartbeat-timeout / re-handshake actually
    /// drops in-flight reassembly state.
    #[cfg(test)]
    pub(crate) fn expected_len(&self) -> u32 {
        self.expected_len
    }

    /// Drop any in-flight reassembly state and zero progress counters.
    /// Called from the session loop on disconnect / new Hello so a partial
    /// transfer doesn't leak across sessions. Also drops any queued
    /// outbound messages — a 1 MB transfer that started before disconnect
    /// must NOT keep streaming after a reconnect (peer's last_kind already
    /// stamped, would just dedup, but the wire-time is wasted).
    ///
    /// Also clears the sender-side `last` dedup hash (Codex iter4 F2).
    /// Without this, if a transfer aborts mid-stream and the peer reconnects
    /// (or the session re-handshakes), the next poll-tick would see the same
    /// OS-clipboard content, match `LastKind`, and dedup → silent lost-update.
    /// Trade-off: after a brief disconnect both sides may resend their
    /// current clipboard contents (each thinks the other doesn't have it) —
    /// that's correct sync behaviour, better than a silent lost update.
    pub fn reset(&mut self) {
        self.reset_reassembly();
        self.pending_outbox.clear();
        self.last = LastKind::None;
        self.schedule.retry = None;
        // Drop sender-side overlay totals too: a session boundary should
        // wipe the "Sending X" string, not leave a stale 100% banner.
        self.outgoing_progress.store(0, Ordering::Relaxed);
        self.outgoing_total.store(0, Ordering::Relaxed);
        // Cache cleanup: a partial file from an aborted inbound transfer must
        // not survive into the next session. After a successful commit_file
        // the slot is cleared inline, so this branch only fires on the abort
        // path (mid-write panic / explicit reset between offer and full
        // delivery). Mirror of the Mac client (Task 7b).
        if let Some(path) = self.in_flight_file_path.take() {
            match std::fs::remove_file(&path) {
                Ok(()) => log::debug!(
                    "clipboard: removed in-flight file on reset: {}",
                    path.display()
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => log::warn!(
                    "clipboard: failed to remove in-flight file {}: {e}",
                    path.display()
                ),
            }
        }
    }

    /// Cleanup that zeros reassembly state but preserves `self.last` (sender
    /// dedup) and the outbound queue (unrelated to incoming reassembly).
    ///
    /// Used by:
    ///   - successful-commit fall-through (preserves the freshly-stamped
    ///     `self.last` set by `commit_text` / `commit_image`),
    ///   - corruption branches in `commit()` — non-contiguous indices,
    ///     length mismatch (Phase 4 M1: full `reset()` would silently drop a
    ///     mid-flight outgoing transfer's `pending_outbox` and clear sender
    ///     dedup, both unrelated to a receive-side failure).
    ///
    /// Full `reset()` is reserved for session-boundary callers (Disconnect,
    /// heartbeat-timeout, re-Hello) where the entire link state is torn down.
    fn reset_reassembly(&mut self) {
        self.expected_len = 0;
        self.expected_format = 0;
        self.received.clear();
        self.received_total = 0;
        self.incoming_progress.store(0, Ordering::Relaxed);
        self.incoming_total.store(0, Ordering::Relaxed);
    }

    fn commit(&mut self) {
        // Codex C2: verify chunk indices form a contiguous 0..N sequence
        // BEFORE concatenation. Without this guard a peer can drop chunk 3
        // and send chunk 7 of the same size — `received_total` reaches
        // `expected_len` (so commit fires) but the buffer has gaps with
        // later chunks shifted, silently corrupting the payload. Refuse to
        // commit on non-contiguous indices and reset state.
        let n = self.received.len();
        let contiguous = self
            .received
            .keys()
            .enumerate()
            .all(|(i, k)| *k as usize == i);
        if !contiguous {
            log::warn!(
                "clipboard: non-contiguous chunk indices ({n} chunks, expected 0..{n}), dropping payload"
            );
            // Phase 4 M1: only clear reassembly state. Full reset() would also
            // drain pending_outbox (mid-flight outgoing transfer would be
            // silently dropped → peer waits forever) and clear sender-side
            // `last` (causing a redundant resend on the next poll tick).
            // A receive-side corruption is unrelated to our send queue.
            self.reset_reassembly();
            return;
        }

        let mut buf = Vec::with_capacity(self.expected_len as usize);
        for (_, chunk) in std::mem::take(&mut self.received) {
            buf.extend_from_slice(&chunk);
        }

        // Codex iter2 D1: even with the duplicate-index guard in on_chunk,
        // a peer can replace chunk K's stored bytes via BTreeMap::insert
        // overwrite with a different length — received_total tracked only
        // the first arrival, so the actual reassembled buffer length may
        // diverge from expected_len. Verify before decoding.
        if buf.len() as u32 != self.expected_len {
            log::warn!(
                "clipboard: reassembled length mismatch (got {} bytes, expected {}), dropping payload",
                buf.len(),
                self.expected_len,
            );
            // Phase 4 M1: only clear reassembly state — see non-contiguous
            // branch above for rationale.
            self.reset_reassembly();
            return;
        }

        match self.expected_format {
            FORMAT_TEXT_UTF8 => self.commit_text(buf),
            FORMAT_PNG_IMAGE => self.commit_image(&buf),
            FORMAT_FILE => self.commit_file(&buf),
            other => {
                log::warn!(
                    "clipboard: unknown format {other}, skipping {} bytes",
                    buf.len()
                );
            }
        }

        // End-of-commit cleanup: zero reassembly counters but keep the
        // freshly-stamped `self.last` (commit_text/image/file just set it)
        // and any queued outbound work. `received` is already drained via
        // mem::take above, so the BTreeMap clear is a no-op.
        // After a successful commit_file the `in_flight_file_path` slot is
        // cleared inline (the file is now "delivered"), so this reset is a
        // no-op for the file-cleanup branch.
        self.reset_reassembly();
    }

    fn commit_text(&mut self, buf: Vec<u8>) {
        match String::from_utf8(buf) {
            Ok(text) => {
                let hash = hash_text(&text);
                #[cfg(test)]
                {
                    self.last_committed = Some(CommittedPayload::Text(text.clone()));
                }
                // Codex iter3 E3: write OS clipboard FIRST, mark hash on
                // success. If set_text fails, leaving `last` unchanged lets
                // the next poll detect the (still-stale) OS clipboard and
                // re-send instead of suppressing forever.
                let mut wrote_ok = self.clip.is_none(); // no backend (tests) → ok
                if let Some(clip) = self.clip.as_mut() {
                    let len = text.len();
                    match locked_set_text(clip, text) {
                        Ok(sequence) => {
                            self.schedule.written(sequence);
                            log::debug!("clipboard: wrote {len} bytes from client");
                            wrote_ok = true;
                        }
                        Err(e) => log::warn!("clipboard: set_text failed: {e}"),
                    }
                }
                if wrote_ok {
                    self.last = LastKind::Text(hash);
                }
            }
            Err(e) => log::warn!("clipboard: incoming bytes not valid UTF-8: {e}"),
        }
    }

    fn commit_image(&mut self, buf: &[u8]) {
        let img = match decode_png_to_rgba(buf) {
            Ok(i) => i,
            Err(e) => {
                log::warn!("clipboard: PNG decode failed: {e}");
                return;
            }
        };

        let hash = hash_bytes(&img.bytes);

        log::info!("clipboard: received image from peer ({} bytes)", buf.len());

        #[cfg(test)]
        {
            self.last_committed = Some(CommittedPayload::Image {
                width: img.width,
                height: img.height,
                bytes: img.bytes.to_vec(),
            });
        }

        // Codex iter3 E3: write OS clipboard FIRST, mark hash on success.
        let mut wrote_ok = self.clip.is_none();
        if let Some(clip) = self.clip.as_mut() {
            match locked_set_image(clip, img) {
                Ok(sequence) => {
                    self.schedule.written(sequence);
                    log::debug!(
                        "clipboard: wrote image from client ({} encoded bytes)",
                        buf.len()
                    );
                    wrote_ok = true;
                }
                Err(e) => log::warn!("clipboard: set_image failed: {e}"),
            }
        }
        if wrote_ok {
            self.last = LastKind::Image(hash);
        }
    }

    /// Commit a reassembled `FORMAT_FILE` payload: unpack
    /// `[name_len][name][content]`, sanitize the basename, write the content
    /// to the cache directory (`%TEMP%\WireDesk` by default), then point the
    /// system clipboard at the resulting path via
    /// `clipboard_files::set_cf_hdrop`.
    ///
    /// Failures (unpack / sanitize / IO) leave the receiver ready for a new
    /// offer. `set_cf_hdrop` errors are logged but don't fail the commit —
    /// the file is still in the cache and the user can drag it manually
    /// from the cache dir as a fallback.
    ///
    /// The dedup hash (`LastKind::File`) is stamped on the *content* hash
    /// (matching the outbound branch in `pack_file_or_warn`) so a
    /// copy-rename-paste roundtrip doesn't loop. Mirror of the Mac client's
    /// `IncomingClipboard::commit_file` (Task 7b).
    fn commit_file(&mut self, buf: &[u8]) {
        let (raw_name, content) = match unpack_first_chunk(buf) {
            Ok(v) => v,
            Err(e) => {
                log::warn!(
                    "clipboard: file unpack failed ({e}), dropping {} bytes",
                    buf.len()
                );
                return;
            }
        };
        let basename = sanitize_basename(&raw_name);
        let dir = self.resolve_cache_dir();
        if let Err(e) = std::fs::create_dir_all(&dir) {
            log::warn!(
                "clipboard: cache dir create failed at {}: {e}",
                dir.display()
            );
            return;
        }
        let path = dir.join(&basename);
        let hash = hash_bytes(&content);

        // Stamp the in-flight path BEFORE writing so a panic/abort mid-write
        // leaves a reset()-removable breadcrumb. After a successful write the
        // path is cleared (the file is "delivered" and the user owns it).
        self.in_flight_file_path = Some(path.clone());

        if let Err(e) = std::fs::write(&path, &content) {
            log::warn!("clipboard: file write failed at {}: {e}", path.display());
            // Clean up any partial bytes the OS wrote before the error. Clear
            // the in_flight slot so a subsequent reset() doesn't double-remove
            // a non-existent path.
            let _ = std::fs::remove_file(&path);
            self.in_flight_file_path = None;
            return;
        }

        #[cfg(test)]
        {
            self.last_committed = Some(CommittedPayload::File {
                path: path.clone(),
                name: basename.clone(),
                content: content.clone(),
            });
        }

        log::info!(
            "clipboard: received file from peer ({} content bytes, name={basename:?})",
            content.len()
        );

        // Point the system clipboard at the new file. FFI errors are non-
        // fatal — the bytes are on disk and the user can still recover them.
        // We skip the FFI call on non-Windows builds (the stub returns
        // `ClipboardLocked` and there's no real clipboard backend anyway).
        //
        // CRITICAL: only stamp `LastKind::File(hash)` when the CF_HDROP
        // write actually succeeded. If the FFI failed, the OS clipboard
        // still points at whatever it had before — stamping our content
        // hash anyway would mean the next poll tick treats the user's
        // (un-replaced) clipboard as "fresh" and re-emits it, creating a
        // bidirectional re-emit loop. Mirrors `commit_text` / `commit_image`.
        #[cfg(all(target_os = "windows", not(test)))]
        let wrote_ok = match locked_set_file(&path) {
            Ok(sequence) => {
                if let Some(sequence) = sequence {
                    self.schedule.written(sequence);
                    self.schedule.file_sequence = sequence;
                }
                log::debug!(
                    "clipboard: wrote file {} ({} content bytes) from peer",
                    path.display(),
                    content.len()
                );
                true
            }
            Err(e) => {
                log::warn!("clipboard: set_cf_hdrop failed for {}: {e}", path.display());
                false
            }
        };
        // CF_HDROP is independent of arboard: a test with clip: None must
        // not replace the real Windows clipboard with a temporary file.
        #[cfg(any(test, not(target_os = "windows")))]
        let wrote_ok = true;

        if wrote_ok {
            self.last = LastKind::File(hash);
        }
        // Successfully delivered → file no longer "in-flight"; reset() won't
        // remove it on next disconnect. Even when the FFI failed we clear
        // the slot — the bytes are on disk and we don't want reset() to wipe
        // a file the user might still want to recover from cache.
        self.in_flight_file_path = None;
    }

    /// Resolve the directory where inbound files are materialised. Honours
    /// the test override; otherwise prefers `%TEMP%\WireDesk` (Windows convention
    /// for ephemeral data per the plan), with `dirs::cache_dir()/WireDesk`
    /// and finally `std::env::temp_dir()/WireDesk` as fallbacks for unusual
    /// environments where `TEMP` is unset.
    fn resolve_cache_dir(&self) -> PathBuf {
        if let Some(dir) = self.cache_dir_override.as_ref() {
            return dir.clone();
        }
        default_cache_dir()
    }
}

/// Resolve the WireDesk cache directory used by inbound-file commits.
///
/// Windows convention: `%TEMP%\WireDesk` (per the brief — `%TEMP%` is the
/// canonical ephemeral-data location on Win). Falls back to
/// `dirs::cache_dir()` and finally `std::env::temp_dir()` when `TEMP`
/// is unset or empty (unusual environments — service accounts without
/// per-user profile, CI runners). Shared with the startup vacuum hook
/// (`run_startup_vacuum`) so the directory it cleans matches the one
/// `IncomingClipboard::commit` writes into.
pub(crate) fn default_cache_dir() -> PathBuf {
    if let Ok(temp) = std::env::var("TEMP") {
        if !temp.is_empty() {
            return PathBuf::from(temp).join("WireDesk");
        }
    }
    if let Some(cache) = dirs::cache_dir() {
        return cache.join("WireDesk");
    }
    std::env::temp_dir().join("WireDesk")
}

/// Run the cache-vacuum sweep at process startup. Removes inbound-file
/// cache entries older than `older_than` from `default_cache_dir()`.
///
/// Non-fatal: per-file errors are absorbed by `vacuum_cache_dir` (logged
/// at `warn`); a missing directory returns `Ok(0)` (first-run case);
/// any enumeration failure is logged at `warn` and the process keeps
/// booting. The 24h default matches the brief: cache lives a day, then
/// gets cleared on next start. Callers (main.rs) pass
/// `Duration::from_secs(24 * 3600)` for production.
pub fn run_startup_vacuum(older_than: Duration) {
    let dir = default_cache_dir();
    match wiredesk_core::cache_vacuum::vacuum_cache_dir(&dir, older_than) {
        Ok(0) => {
            log::debug!("cache vacuum: nothing to remove under {}", dir.display());
        }
        Ok(n) => {
            log::info!(
                "cache vacuum: removed {n} stale file(s) under {}",
                dir.display()
            );
        }
        Err(e) => {
            log::warn!("cache vacuum: enumeration of {} failed: {e}", dir.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The chunk size is derived from the protocol limit, so the derivation
    /// has to stay true: one full chunk must encode, one byte more must not.
    #[test]
    fn clipboard_poll_checks_the_generation_cheaply_and_keeps_a_backstop() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut schedule = PollSchedule::new(start, 5);
        assert_eq!(schedule.due(at(39), || panic!("too early")), None);
        assert_eq!(schedule.due(at(40), || 5), None);
        assert_eq!(schedule.due(at(80), || 6), Some((6, false)));
        assert_eq!(schedule.due(at(120), || 6), None);
        assert_eq!(schedule.due(at(560), || 6), None);
        assert_eq!(schedule.due(at(580), || 6), Some((6, false)));
        assert_eq!(schedule.due(at(620), || 0), None);
        assert_eq!(schedule.due(at(1080), || 0), Some((0, false)));
        assert_eq!(schedule.due(at(1120), || 6), None);
        assert_eq!(schedule.due(at(1160), || u32::MAX), Some((u32::MAX, false)));
        assert_eq!(schedule.due(at(1200), || 1), Some((1, false)));
    }

    #[test]
    fn incoming_write_skips_an_echo_but_not_the_next_local_copy() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut schedule = PollSchedule::new(start, 17);
        schedule.written(18);
        assert_eq!(schedule.due(at(40), || 18), None);
        assert_eq!(schedule.due(at(80), || 19), Some((19, false)));
        // Even a concurrent write observed at the tail of set_text only
        // defers the next full read. It must not consume a file generation.
        schedule.written(20);
        assert_eq!(schedule.due(at(580), || 20), Some((20, false)));
        let local = PathBuf::from("local.txt");
        assert_eq!(
            schedule.probe_file(20, false, || Some(local.clone())),
            Some(local)
        );
    }

    #[test]
    fn locked_clipboard_retries_once_without_losing_or_duplicating_a_file() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut schedule = PollSchedule::new(start, 7);
        let mut read = |ms, seq, ready: bool| {
            let (n, retry) = schedule.due(at(ms), || seq).unwrap();
            let file = schedule.probe_file(n, retry, || ready.then(|| PathBuf::from("doc.txt")));
            (retry, file)
        };
        assert_eq!(read(40, 8, false), (false, None));
        assert_eq!(read(80, 8, true), (true, Some("doc.txt".into())));
        assert_eq!(read(580, 8, true), (false, None));
        // Declined transfers can still be retried by copying the file again.
        assert_eq!(read(620, 9, true), (false, Some("doc.txt".into())));
        assert_eq!(read(660, 10, false), (false, None));
        assert_eq!(read(700, 11, false), (false, None));
        assert_eq!(read(740, 11, false), (true, None));
        assert_eq!(schedule.due(at(780), || 11), None);
    }

    #[test]
    fn text_on_the_second_attempt_consumes_the_retry_without_a_file_probe() {
        let start = Instant::now();
        let mut schedule = PollSchedule::new(start, 1);
        assert_eq!(schedule.due(start + CHANGE_POLL, || 2), Some((2, false)));
        assert_eq!(schedule.probe_file(2, false, || None), None);
        assert_eq!(schedule.due(start + CHANGE_POLL * 2, || 2), Some((2, true)));
        assert_eq!(schedule.due(start + CHANGE_POLL * 3, || 2), None);
    }

    #[test]
    fn a_full_chunk_is_the_largest_a_clip_chunk_can_carry() {
        use wiredesk_protocol::packet::{Packet, MAX_PAYLOAD};
        let full = Packet::new(
            Message::ClipChunk {
                index: 0,
                data: vec![0xAB; CHUNK_SIZE],
            },
            0,
        );
        assert!(
            full.to_bytes().is_ok(),
            "a full chunk must fit the protocol"
        );
        let over = Packet::new(
            Message::ClipChunk {
                index: 0,
                data: vec![0xAB; CHUNK_SIZE + 1],
            },
            0,
        );
        assert!(
            over.to_bytes().is_err(),
            "CHUNK_SIZE must be the largest that fits, not merely a safe one"
        );
        assert_eq!(
            CHUNK_SIZE,
            MAX_PAYLOAD - 2,
            "index takes the other two bytes"
        );
    }

    /// Reproduces the crash the `locked_*` helpers exist to prevent, and is
    /// ignored because it needs a real window server and reads the machine's
    /// actual clipboard (it never writes).
    ///
    /// Run it with `cargo test -p wiredesk-host -- --ignored
    /// concurrent_clipboard_reads`. Through the helpers it passes; take the
    /// `_guard` line out of `locked_get_text` and the process dies every time
    /// — 3 runs of 3 by SIGSEGV inside `objc_msgSend`, and in other shapes by
    /// SIGABRT with `fatal runtime error: Rust cannot catch foreign
    /// exceptions` (measured 2026-09-11, macOS 15, arboard 3.6.1, the newest
    /// release). That is the shape the client runs in production: the poll
    /// thread holds a clipboard and reads it while every reconnect builds a
    /// fresh `IncomingClipboard` on the reader thread.
    #[test]
    #[ignore = "needs a real OS clipboard; reads the developer's actual clipboard"]
    fn concurrent_clipboard_reads_do_not_abort_the_process() {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_reader = Arc::clone(&stop);
        let reader = std::thread::spawn(move || {
            let Ok(mut clip) = arboard::Clipboard::new() else {
                return;
            };
            while !stop_reader.load(Ordering::Relaxed) {
                let _ = locked_get_text(&mut clip);
            }
        });

        for _ in 0..400 {
            if let Ok(mut clip) = arboard::Clipboard::new() {
                let _ = locked_get_text(&mut clip);
            }
        }

        stop.store(true, Ordering::Relaxed);
        reader.join().expect("reader thread panicked");
    }

    /// Build a synthetic 4×4 RGBA buffer with deterministic content.
    fn synthetic_rgba_4x4() -> arboard::ImageData<'static> {
        let mut bytes = Vec::with_capacity(4 * 4 * 4);
        for y in 0..4u8 {
            for x in 0..4u8 {
                bytes.push(x * 64); // R
                bytes.push(y * 64); // G
                bytes.push(0x80); // B
                bytes.push(0xFF); // A
            }
        }
        arboard::ImageData {
            width: 4,
            height: 4,
            bytes: std::borrow::Cow::Owned(bytes),
        }
    }

    /// Push `payload` through `ClipboardSync` as one offer + N chunks.
    fn feed_offer(sync: &mut ClipboardSync, format: u8, payload: &[u8]) {
        sync.on_offer(format, payload.len() as u32);
        for (i, chunk) in payload.chunks(CHUNK_SIZE).enumerate() {
            sync.on_chunk(i as u16, chunk.to_vec());
        }
    }

    #[test]
    fn host_encode_decode_roundtrip() {
        let original = synthetic_rgba_4x4();
        let png = encode_rgba_to_png(&original).expect("encode");
        let decoded = decode_png_to_rgba(&png).expect("decode");
        assert_eq!(decoded.width, original.width);
        assert_eq!(decoded.height, original.height);
        assert_eq!(
            &*decoded.bytes, &*original.bytes,
            "RGBA must roundtrip byte-for-byte"
        );
    }

    #[test]
    fn host_hash_bytes_stable() {
        let img = synthetic_rgba_4x4();
        let h1 = hash_bytes(&img.bytes);
        let h2 = hash_bytes(&img.bytes);
        assert_eq!(h1, h2);

        let mut other = img.bytes.to_vec();
        other[0] ^= 0xFF;
        let h3 = hash_bytes(&other);
        assert_ne!(h1, h3);
    }

    #[test]
    fn host_hash_text_matches_hash_bytes() {
        let s = "hello, мир";
        assert_eq!(hash_text(s), hash_bytes(s.as_bytes()));
    }

    #[test]
    fn host_image_too_large_skipped() {
        // Pure helper test — synthetic PNG vs tiny limit.
        let original = synthetic_rgba_4x4();
        let png = encode_rgba_to_png(&original).expect("encode");
        assert!(png.len() > 32);

        let result = check_image_size(png.len(), 32);
        let err = result.expect_err("expected oversize");
        assert_eq!(err.png_len, png.len());

        // Within-limit branch.
        assert_eq!(check_image_size(100, 1024), Ok(()));
        assert_eq!(check_image_size(1024, 1024), Ok(()), "boundary inclusive");
    }

    #[test]
    fn host_build_offer_and_chunks_shape() {
        // Build a payload longer than CHUNK_SIZE so we get >1 chunk.
        let payload: Vec<u8> = (0..(CHUNK_SIZE * 3 + 7))
            .map(|i| (i & 0xFF) as u8)
            .collect();
        let msgs = build_offer_and_chunks(FORMAT_PNG_IMAGE, &payload);

        match &msgs[0] {
            Message::ClipOffer { format, total_len } => {
                assert_eq!(*format, FORMAT_PNG_IMAGE);
                assert_eq!(*total_len as usize, payload.len());
            }
            other => panic!("expected ClipOffer, got {other:?}"),
        }

        let mut reassembled: Vec<u8> = Vec::new();
        for (i, m) in msgs[1..].iter().enumerate() {
            match m {
                Message::ClipChunk { index, data } => {
                    assert_eq!(*index as usize, i);
                    assert!(data.len() <= CHUNK_SIZE);
                    reassembled.extend_from_slice(data);
                }
                other => panic!("expected ClipChunk at {i}, got {other:?}"),
            }
        }
        assert_eq!(reassembled, payload);
        // ceil((CHUNK_SIZE*3 + 7) / CHUNK_SIZE) = 4
        assert_eq!(msgs.len() - 1, 4);
    }

    #[test]
    fn host_incoming_image_reassembly() {
        // synthetic RGBA → encode → feed back through ClipboardSync →
        // decoded RGBA must match the original byte-for-byte.
        let original = synthetic_rgba_4x4();
        let png = encode_rgba_to_png(&original).expect("encode");

        let mut sync = ClipboardSync::new_for_test();
        feed_offer(&mut sync, FORMAT_PNG_IMAGE, &png);

        match sync.last_committed.as_ref().expect("committed payload") {
            CommittedPayload::Image {
                width,
                height,
                bytes,
            } => {
                assert_eq!(*width, original.width);
                assert_eq!(*height, original.height);
                assert_eq!(bytes.as_slice(), &*original.bytes);
            }
            other => panic!("expected image payload, got {other:?}"),
        }
        assert!(matches!(sync.last, LastKind::Image(_)));
    }

    #[test]
    fn host_incoming_text_reassembly_unchanged() {
        // Regression: text path keeps working (format=0).
        let text = "hello, мир";
        let bytes = text.as_bytes().to_vec();

        let mut sync = ClipboardSync::new_for_test();
        feed_offer(&mut sync, FORMAT_TEXT_UTF8, &bytes);

        match sync.last_committed.as_ref().expect("committed payload") {
            CommittedPayload::Text(s) => assert_eq!(s, text),
            other => panic!("expected text, got {other:?}"),
        }
        assert!(matches!(sync.last, LastKind::Text(_)));
    }

    #[test]
    fn host_incoming_invalid_png_skipped() {
        // format=1 + non-PNG payload → no panic, no commit, no state update.
        let mut sync = ClipboardSync::new_for_test();
        let garbage = vec![0xDE, 0xAD, 0xBE, 0xEF, 0x00, 0x01, 0x02, 0x03];
        feed_offer(&mut sync, FORMAT_PNG_IMAGE, &garbage);

        assert!(sync.last_committed.is_none());
        assert!(matches!(sync.last, LastKind::None));
        // Receiver ready for next offer.
        assert_eq!(sync.expected_len, 0);
        assert_eq!(sync.expected_format, 0);
    }

    #[test]
    fn host_incoming_invalid_text_skipped() {
        // format=0 with non-UTF-8 bytes must NOT panic, NOT commit, and
        // leave LastKind at None so a subsequent valid push can proceed.
        let mut sync = ClipboardSync::new_for_test();
        let invalid = vec![0xFF, 0xFE, 0xFD];
        feed_offer(&mut sync, FORMAT_TEXT_UTF8, &invalid);

        assert!(sync.last_committed.is_none());
        assert!(matches!(sync.last, LastKind::None));
        assert_eq!(sync.expected_len, 0);
        assert_eq!(sync.expected_format, 0);
    }

    #[test]
    fn host_incoming_unknown_format_skipped() {
        let mut sync = ClipboardSync::new_for_test();
        feed_offer(&mut sync, 0xFE, b"opaque");

        assert!(sync.last_committed.is_none());
        assert!(matches!(sync.last, LastKind::None));
    }

    /// Codex C3 deferred: see Mac-side `c3_rich_selection_image_dropped`
    /// for context. Symmetric gap on Host: Windows Ctrl+C on rich content
    /// puts text and CF_DIB simultaneously, and the poll only forwards text.
    #[test]
    #[ignore = "C3 deferred: rich-selection image+text not both forwarded"]
    fn host_c3_rich_selection_image_dropped() {
        panic!("C3 not yet implemented: text+image dual-send still missing");
    }

    #[test]
    fn host_on_offer_unknown_format_rejected() {
        // Codex C1: `ClipOffer { format=99, total_len=u32::MAX }` would have
        // been stashed (over_cap returns false for unknown formats) and
        // chunks accepted up to memory exhaustion. Verify the early-reject
        // branch leaves state clean and chunks are dropped.
        let mut sync = ClipboardSync::new_for_test();

        // Unknown format with deliberately large total_len — must NOT arm.
        sync.on_offer(0xFE, u32::MAX);

        assert_eq!(
            sync.expected_len, 0,
            "unknown format must not arm reassembly"
        );
        assert_eq!(sync.expected_format, 0);
        assert_eq!(sync.incoming_total.load(Ordering::Relaxed), 0);
        assert_eq!(sync.incoming_progress.load(Ordering::Relaxed), 0);

        // Follow-up chunks must be dropped by the expected_len==0 guard.
        for i in 0..16u16 {
            sync.on_chunk(i, vec![0u8; 256]);
        }
        assert_eq!(
            sync.received.len(),
            0,
            "post-rejection chunks must not buffer"
        );
        assert_eq!(sync.received_total, 0);
    }

    #[test]
    fn host_incoming_offer_during_reassembly_aborts_previous() {
        // Start a 1024-byte text offer, push one 256-byte chunk, then send a
        // fresh PNG offer. Receiver must drop the partial text and switch.
        let mut sync = ClipboardSync::new_for_test();

        sync.on_offer(FORMAT_TEXT_UTF8, 1024);
        sync.on_chunk(0, vec![b'a'; 256]);
        assert_eq!(sync.received_total, 256);

        sync.on_offer(FORMAT_PNG_IMAGE, 512);
        assert_eq!(sync.expected_format, FORMAT_PNG_IMAGE);
        assert_eq!(sync.expected_len, 512);
        assert_eq!(sync.received_total, 0);
        assert!(sync.received.is_empty());
    }

    #[test]
    fn host_commit_clears_incoming_counters() {
        // After a successful reassembly, both incoming counters must be zero.
        let mut sync = ClipboardSync::new_for_test();
        let text = "hello";
        feed_offer(&mut sync, FORMAT_TEXT_UTF8, text.as_bytes());

        assert!(sync.last_committed.is_some());
        assert_eq!(sync.incoming_progress.load(Ordering::Relaxed), 0);
        assert_eq!(sync.incoming_total.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn host_on_offer_oversize_image_rejected() {
        // total_len above MAX_IMAGE_BYTES must NOT be stored — protects
        // commit() from a 4 GB Vec::with_capacity attempt.
        let mut sync = ClipboardSync::new_for_test();
        sync.on_offer(FORMAT_PNG_IMAGE, (MAX_IMAGE_BYTES as u32).saturating_add(1));

        assert_eq!(sync.expected_len, 0);
        assert_eq!(sync.expected_format, 0);
        assert_eq!(sync.incoming_total.load(Ordering::Relaxed), 0);
        assert_eq!(sync.incoming_progress.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn host_on_offer_oversize_text_rejected() {
        let mut sync = ClipboardSync::new_for_test();
        sync.on_offer(
            FORMAT_TEXT_UTF8,
            (MAX_CLIPBOARD_BYTES as u32).saturating_add(1),
        );

        assert_eq!(sync.expected_len, 0);
        assert_eq!(sync.expected_format, 0);
        assert_eq!(sync.incoming_total.load(Ordering::Relaxed), 0);
        assert_eq!(sync.incoming_progress.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn host_on_chunk_non_contiguous_indices_drops_payload() {
        // Codex C2: indices {5, 7} pump received_total to expected_len but
        // leave gaps. commit() must refuse (contiguity guard) and reset.
        let mut sync = ClipboardSync::new_for_test();
        sync.on_offer(FORMAT_TEXT_UTF8, 512);
        sync.on_chunk(5, vec![b'a'; 256]);
        sync.on_chunk(7, vec![b'b'; 256]);

        assert!(
            sync.last_committed.is_none(),
            "non-contiguous must not commit"
        );
        assert_eq!(sync.expected_len, 0);
        assert_eq!(sync.expected_format, 0);
        assert_eq!(sync.received_total, 0);
        assert_eq!(sync.incoming_progress.load(Ordering::Relaxed), 0);
        assert_eq!(sync.incoming_total.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn host_commit_failure_preserves_outbox_and_sender_dedup() {
        // Phase 4 M1: a receive-side commit failure (corrupt offer from
        // peer) must NOT drain `pending_outbox` (mid-flight outgoing
        // transfer would be silently dropped → peer waits forever) and
        // must NOT clear `self.last` (would force a redundant resend on
        // the next poll tick). Only reassembly state should be reset.
        //
        // Two failure paths exercised:
        //   a) non-contiguous indices (commit() ~line 501 branch),
        //   b) length mismatch (commit() ~line 521 branch).

        // --- (a) non-contiguous indices ---
        let mut sync = ClipboardSync::new_for_test();
        // Pick payload = 3 * CHUNK_SIZE so we get exactly 3 chunks
        // (regardless of whether CHUNK_SIZE is 256 or 1024).
        let outgoing = vec![0xAA; CHUNK_SIZE * 3];
        for m in build_offer_and_chunks(FORMAT_PNG_IMAGE, &outgoing) {
            sync.pending_outbox.push_back(m);
        }
        let outbox_len_before = sync.pending_outbox.len();
        assert_eq!(outbox_len_before, 4, "fixture: 1 offer + 3 chunks");
        sync.last = LastKind::Image(0xDEAD);

        sync.on_offer(FORMAT_TEXT_UTF8, 512);
        sync.on_chunk(5, vec![b'a'; 256]);
        sync.on_chunk(7, vec![b'b'; 256]);

        assert!(
            sync.last_committed.is_none(),
            "non-contiguous must not commit"
        );
        assert_eq!(
            sync.last,
            LastKind::Image(0xDEAD),
            "sender dedup must be preserved across receive-side failure"
        );
        assert_eq!(
            sync.pending_outbox.len(),
            outbox_len_before,
            "outbound queue must be preserved across receive-side failure"
        );
        // Reassembly state IS cleared.
        assert_eq!(sync.expected_len, 0);
        assert_eq!(sync.expected_format, 0);
        assert_eq!(sync.received_total, 0);
        assert!(sync.received.is_empty());
        assert_eq!(sync.incoming_progress.load(Ordering::Relaxed), 0);
        assert_eq!(sync.incoming_total.load(Ordering::Relaxed), 0);

        // --- (b) length mismatch (replace chunk 0 with shorter buf) ---
        let mut sync = ClipboardSync::new_for_test();
        for m in build_offer_and_chunks(FORMAT_PNG_IMAGE, &outgoing) {
            sync.pending_outbox.push_back(m);
        }
        sync.last = LastKind::Image(0xDEAD);

        sync.on_offer(FORMAT_TEXT_UTF8, 768);
        sync.on_chunk(0, vec![b'a'; 200]);
        sync.on_chunk(0, vec![b'x'; 50]); // overwrite, counter unchanged
        sync.on_chunk(1, vec![b'b'; 256]);
        sync.on_chunk(2, vec![b'c'; 312]); // total reaches 768 → commit fires

        assert!(
            sync.last_committed.is_none(),
            "length mismatch must not commit"
        );
        assert_eq!(
            sync.last,
            LastKind::Image(0xDEAD),
            "sender dedup must be preserved across length-mismatch failure"
        );
        assert_eq!(
            sync.pending_outbox.len(),
            outbox_len_before,
            "outbound queue must be preserved across length-mismatch failure"
        );
        assert_eq!(sync.expected_len, 0);
        assert_eq!(sync.received_total, 0);
    }

    #[test]
    fn host_on_chunk_replaced_with_different_size_buffer_corruption_blocked() {
        // Codex iter2 D1: duplicate-index counter guard prevents
        // received_total overshoot, but BTreeMap::insert silently swaps
        // the stored bytes. If the swap is to a *different* length,
        // reassembled buf.len() != expected_len → commit() must refuse.
        let mut sync = ClipboardSync::new_for_test();

        sync.on_offer(FORMAT_TEXT_UTF8, 768);
        sync.on_chunk(0, vec![b'a'; 200]);
        assert_eq!(sync.received_total, 200);

        // Replace chunk 0 with 50 bytes — counter stays 200.
        sync.on_chunk(0, vec![b'x'; 50]);
        assert_eq!(sync.received_total, 200);

        sync.on_chunk(1, vec![b'b'; 256]);
        sync.on_chunk(2, vec![b'c'; 312]);
        // received_total = 768, but stored buf = 50+256+312 = 618.
        assert!(
            sync.last_committed.is_none(),
            "length mismatch must block commit"
        );
        assert_eq!(sync.expected_len, 0);
        assert_eq!(sync.received_total, 0);
    }

    #[test]
    fn host_decode_png_oversize_alloc_rejected() {
        // Codex iter6: per-axis dimension cap dropped — alloc budget is the
        // sole gate. 5000×4000 RGBA = ~76 MB > DECODE_MAX_ALLOC (64 MB).
        let w: u32 = 5000;
        let h: u32 = 4000;
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            rgba.extend_from_slice(&[0, 0, 0, 0xFF]);
        }
        let mut png = Vec::new();
        {
            use image::ImageEncoder;
            image::codecs::png::PngEncoder::new(&mut png)
                .write_image(&rgba, w, h, image::ExtendedColorType::Rgba8)
                .expect("encode oversize png");
        }
        let result = decode_png_to_rgba(&png);
        assert!(
            result.is_err(),
            "decode must reject {}×{} PNG ({} bytes RGBA exceeds 64 MB budget)",
            w,
            h,
            (w as u64) * (h as u64) * 4,
        );
    }

    #[test]
    fn host_decode_png_palette_bomb_rejected() {
        // Codex iter3 E1 + iter6: explicit guard against a palette PNG that
        // would compress small but expand to ~256 MB of RGBA via to_rgba8().
        let w: u32 = 8000;
        let h: u32 = 8000;
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            rgba.extend_from_slice(&[0, 0, 0, 0xFF]);
        }
        let mut png = Vec::new();
        {
            use image::ImageEncoder;
            image::codecs::png::PngEncoder::new(&mut png)
                .write_image(&rgba, w, h, image::ExtendedColorType::Rgba8)
                .expect("encode palette-bomb png");
        }
        let result = decode_png_to_rgba(&png);
        assert!(
            result.is_err(),
            "decode must reject {}×{} PNG (would allocate ~256 MB RGBA)",
            w,
            h,
        );
    }

    #[test]
    fn host_decode_png_5k_screenshot_succeeds() {
        // Codex iter6: 5K Retina screenshot (5120×2880) ≈ 58.6 MB RGBA —
        // inside the 64 MB budget. Regression test for the old per-axis cap.
        let w: u32 = 5120;
        let h: u32 = 2880;
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            rgba.extend_from_slice(&[0, 0, 0, 0xFF]);
        }
        let mut png = Vec::new();
        {
            use image::ImageEncoder;
            image::codecs::png::PngEncoder::new(&mut png)
                .write_image(&rgba, w, h, image::ExtendedColorType::Rgba8)
                .expect("encode 5k png");
        }
        let result = decode_png_to_rgba(&png);
        assert!(
            result.is_ok(),
            "decode must accept {}×{} PNG (~{} MB RGBA, inside 64 MB budget)",
            w,
            h,
            (w as u64) * (h as u64) * 4 / (1024 * 1024),
        );
        let img = result.unwrap();
        assert_eq!(img.width, w as usize);
        assert_eq!(img.height, h as usize);
    }

    #[test]
    fn host_poll_drains_chunks_in_batches_not_all_at_once() {
        // Codex iter2 D3: poll() must return at most MAX_MESSAGES_PER_POLL
        // messages per call. A payload spanning many chunks should be
        // dripped out across multiple poll() calls so Session::tick()
        // interleaves wire-sends with recv() (heartbeat liveness).
        //
        // Drive the build_offer_and_chunks → outbox → drain path directly
        // via on_chunk-style fixture: push a synthetic large payload by
        // calling build_offer_and_chunks and seeding pending_outbox, then
        // exercise drain semantics across consecutive poll() calls. This
        // avoids needing a live arboard backend.
        let mut sync = ClipboardSync::new_for_test();

        // Payload sized to need MAX_MESSAGES_PER_POLL + 1 messages so the
        // drain has to spill across two poll() calls. With CHUNK_SIZE=1024
        // and MAX_MESSAGES_PER_POLL=8, we need 8 chunks to drain in the
        // first poll and 1 trailing chunk + the offer split across the
        // second. Pick payload = 8*CHUNK_SIZE so we get exactly 8 chunks.
        let chunk_count = MAX_MESSAGES_PER_POLL; // ensure first poll fills exactly
        let payload = vec![0xABu8; CHUNK_SIZE * chunk_count];
        let built = build_offer_and_chunks(FORMAT_TEXT_UTF8, &payload);
        assert_eq!(
            built.len(),
            chunk_count + 1,
            "fixture: {chunk_count} chunks + 1 offer"
        );
        for m in built {
            sync.pending_outbox.push_back(m);
        }
        assert_eq!(sync.pending_outbox.len(), chunk_count + 1);

        // First poll() call: returns up to MAX_MESSAGES_PER_POLL (= 8).
        let first = sync.poll();
        assert_eq!(
            first.len(),
            MAX_MESSAGES_PER_POLL,
            "first poll must return exactly MAX_MESSAGES_PER_POLL messages"
        );
        // (chunks+1) - MAX = 1 message remains in outbox.
        assert_eq!(sync.pending_outbox.len(), 1);

        // Second poll() call: drains the remainder (the trailing chunk).
        let second = sync.poll();
        assert_eq!(second.len(), 1, "second poll must drain remainder");
        assert!(sync.pending_outbox.is_empty());

        // Third poll() call: outbox empty → falls through to clipboard
        // probe path; with `clip = None` (test ctor) returns empty.
        let third = sync.poll();
        assert!(third.is_empty(), "no work pending → empty Vec");
    }

    #[test]
    fn host_reset_clears_outbox() {
        // Codex iter2 D3: reset() must drop queued outbound messages so
        // an in-flight transfer does not keep streaming after a session
        // reset (heartbeat-timeout / re-handshake).
        let mut sync = ClipboardSync::new_for_test();
        let payload = vec![0xAB; 2048];
        for m in build_offer_and_chunks(FORMAT_TEXT_UTF8, &payload) {
            sync.pending_outbox.push_back(m);
        }
        assert!(!sync.pending_outbox.is_empty());

        sync.reset();
        assert!(sync.pending_outbox.is_empty(), "reset must drain outbox");
    }

    #[test]
    fn host_on_chunk_duplicate_index_does_not_overcount() {
        // Duplicate index → received_total counts the first chunk only.
        // Otherwise a second-arrival overwrite would silently truncate the
        // buffer once received_total >= expected_len fires commit().
        let mut sync = ClipboardSync::new_for_test();
        sync.on_offer(FORMAT_TEXT_UTF8, 1024);
        sync.on_chunk(0, vec![b'a'; 256]);
        assert_eq!(sync.received_total, 256);
        assert_eq!(sync.incoming_progress.load(Ordering::Relaxed), 256);

        sync.on_chunk(0, vec![b'b'; 256]);
        assert_eq!(
            sync.received_total, 256,
            "duplicate index must not bump total"
        );
        assert_eq!(sync.incoming_progress.load(Ordering::Relaxed), 256);
    }

    #[test]
    fn host_reset_clears_state() {
        let mut sync = ClipboardSync::new_for_test();

        sync.on_offer(FORMAT_PNG_IMAGE, 4096);
        sync.on_chunk(0, vec![0u8; 256]);
        sync.on_chunk(1, vec![0u8; 256]);
        // Stamp sender dedup so reset can prove it clears that too. Without
        // this, a mid-transfer abort leaves `last` stamped → after reconnect
        // the same OS-clipboard content would match the dedup and skip the
        // resend (silent lost-update).
        sync.last = LastKind::Text(0xDEAD_BEEF);
        assert!(sync.received_total > 0);
        assert!(sync.incoming_progress.load(Ordering::Relaxed) > 0);
        assert!(sync.incoming_total.load(Ordering::Relaxed) > 0);

        sync.reset();

        assert_eq!(sync.expected_len, 0);
        assert_eq!(sync.expected_format, 0);
        assert_eq!(sync.received_total, 0);
        assert!(sync.received.is_empty());
        assert_eq!(sync.incoming_progress.load(Ordering::Relaxed), 0);
        assert_eq!(sync.incoming_total.load(Ordering::Relaxed), 0);
        assert!(
            matches!(sync.last, LastKind::None),
            "reset must clear sender dedup"
        );
    }

    #[test]
    fn host_on_chunk_without_offer_drops_data() {
        // Chunks arriving before any ClipOffer must NOT be buffered —
        // otherwise BTreeMap::insert grows unbounded and a misbehaving peer
        // can DoS us via memory pressure (M2/C1 finding).
        let mut sync = ClipboardSync::new_for_test();

        sync.on_chunk(0, vec![0u8; 256]);
        sync.on_chunk(1, vec![0u8; 256]);
        sync.on_chunk(2, vec![0u8; 256]);

        assert_eq!(
            sync.received.len(),
            0,
            "chunks without offer must not buffer"
        );
        assert_eq!(sync.received_total, 0);
        assert_eq!(sync.incoming_progress.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn host_on_chunk_after_oversize_offer_drops_data() {
        // After on_offer rejects an oversized payload, follow-up chunks must
        // be dropped — not accumulated in BTreeMap (M2/C1 memory leak).
        let mut sync = ClipboardSync::new_for_test();

        sync.on_offer(FORMAT_PNG_IMAGE, (MAX_IMAGE_BYTES as u32).saturating_add(1));
        assert_eq!(sync.expected_len, 0);

        for i in 0..16u16 {
            sync.on_chunk(i, vec![0u8; 256]);
        }

        assert_eq!(
            sync.received.len(),
            0,
            "post-rejection chunks must not buffer"
        );
        assert_eq!(sync.received_total, 0);
        assert_eq!(sync.incoming_progress.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn host_oversize_dedup_skips_repoll() {
        // Once an RGBA hash is stamped as LastKind::OversizeImage, the next
        // poll tick with the same RGBA must hit the dedup branch BEFORE
        // re-encoding (M1: avoid 30-150ms CPU + duplicate warn-log every 500ms).
        // Drives the production `LastKind::matches_image_hash` method.
        let img = synthetic_rgba_4x4();
        let hash = hash_bytes(&img.bytes);

        assert!(
            !LastKind::None.matches_image_hash(hash),
            "first tick must NOT skip"
        );

        let last_oversize = LastKind::OversizeImage(hash);
        assert!(
            last_oversize.matches_image_hash(hash),
            "repeated oversize must short-circuit"
        );

        // Different RGBA gives a different hash → must NOT skip.
        let mut other = img.bytes.to_vec();
        other[0] ^= 0xFF;
        let other_hash = hash_bytes(&other);
        assert!(
            !last_oversize.matches_image_hash(other_hash),
            "different RGBA must re-try encode path"
        );
    }

    #[test]
    fn host_lastkind_file_dedup_per_slot() {
        // LastKind::File holds a content hash. matches_file_hash returns true
        // for the same hash; matches_image_hash returns false for it
        // (independent slots, no cross-kind aliasing).
        let h = 0x1234_5678_u64;
        let last_file = LastKind::File(h);
        assert!(last_file.matches_file_hash(h));
        assert!(
            !last_file.matches_image_hash(h),
            "file hash must not match image dedup slot"
        );
    }

    #[test]
    fn host_lastkind_file_oversize_distinct() {
        // File(h) and OversizeFile(h) carry the same hash but are distinct
        // variants. Equality must NOT collapse them; both match the file
        // dedup though (for poll-path short-circuiting).
        let h = 0xC0DE_u64;
        let f = LastKind::File(h);
        let of = LastKind::OversizeFile(h);
        assert_ne!(f, of, "File and OversizeFile variants must remain distinct");
        assert!(f.matches_file_hash(h));
        assert!(of.matches_file_hash(h));
    }

    #[test]
    fn host_oversize_file_dedup_skips_repoll() {
        // Symmetric with host_oversize_dedup_skips_repoll: once an oversize
        // file hash is stamped, the next poll tick with the same content
        // must short-circuit (no re-read, no repeat warn-log).
        let h = 0xABCD_u64;
        assert!(
            !LastKind::None.matches_file_hash(h),
            "first tick must NOT skip"
        );

        let last_oversize = LastKind::OversizeFile(h);
        assert!(
            last_oversize.matches_file_hash(h),
            "repeated oversize file must short-circuit"
        );

        // Different content → different hash → must NOT skip.
        let other_hash = h ^ 0xFFFF_FFFF;
        assert!(
            !last_oversize.matches_file_hash(other_hash),
            "different file content must re-try send path"
        );
    }

    #[test]
    fn host_lastkind_text_image_file_slot_independence() {
        // Smoke check on the three same-hash variants: each variant must
        // ONLY match its own kind's dedup method — no cross-slot aliasing.
        let h = 0xFEED_u64;
        let text = LastKind::Text(h);
        let image = LastKind::Image(h);
        let file = LastKind::File(h);

        // image_hash matches Image+OversizeImage only.
        assert!(image.matches_image_hash(h));
        assert!(!text.matches_image_hash(h));
        assert!(!file.matches_image_hash(h));

        // file_hash matches File+OversizeFile only.
        assert!(file.matches_file_hash(h));
        assert!(!text.matches_file_hash(h));
        assert!(!image.matches_file_hash(h));
    }

    // ------------------------------------------------------------
    // Task 6c: outbound file sync — pure helpers + dedup behaviour
    // ------------------------------------------------------------

    #[test]
    fn host_check_file_size_within_limit() {
        assert_eq!(check_file_size(100, 1024), Ok(()));
        assert_eq!(check_file_size(1024, 1024), Ok(()), "boundary is inclusive");
    }

    #[test]
    fn host_check_file_size_over_limit_reports_bytes() {
        let err = check_file_size(2048, 1024).expect_err("expected oversize");
        assert_eq!(err.size_bytes, 2048);
    }

    #[test]
    fn host_format_oversize_file_toast_includes_kb_and_limit() {
        // Toast must report size + limit in KB and instruct the user to copy
        // a smaller selection. Pure helper — keeps the wording unit-testable.
        let e = FileTooLarge {
            size_bytes: 25_000 * 1024,
        };
        let msg = format_oversize_file_toast(&e, MAX_FILE_BYTES);
        assert!(msg.contains("25000"), "KB count missing: {msg}");
        assert!(msg.contains("smaller"), "actionable hint missing: {msg}");
        assert!(msg.contains("too large"), "leading prefix missing: {msg}");
        assert!(msg.contains("limit"), "limit mention missing: {msg}");
    }

    #[test]
    fn host_pack_file_or_warn_ready_for_normal_file() {
        // Drive the helper with a tempfile containing 4 KB of synthetic
        // content. Expect Ready { name, hash, packed } with correct shape.
        use std::io::Write;
        let mut tmp = tempfile::NamedTempFile::new().expect("tempfile");
        let content: Vec<u8> = (0..4096).map(|i| (i & 0xFF) as u8).collect();
        tmp.write_all(&content).expect("write");
        let path = tmp.path().to_owned();

        let outcome = pack_file_or_warn(&path, MAX_FILE_BYTES);
        match outcome {
            FilePollOutcome::Ready { name, hash, packed } => {
                assert_eq!(name, path.file_name().unwrap().to_string_lossy());
                assert_eq!(hash, hash_bytes(&content), "hash must be over file content");
                // Packed layout: [u16 LE name_len][name][content].
                assert!(packed.len() > content.len(), "packed must include header");
                let name_len = u16::from_le_bytes([packed[0], packed[1]]) as usize;
                assert_eq!(name_len, name.len());
                let tail = &packed[2 + name_len..];
                assert_eq!(tail, content.as_slice(), "content must round-trip");
            }
            other => panic!("expected Ready, got {other:?}"),
        }
    }

    #[test]
    fn host_pack_file_or_warn_oversize_emits_path_hash_and_err() {
        // Synthetic limit much smaller than file → Oversize branch fires
        // without reading the content (helper short-circuits on stat).
        use std::io::Write;
        let mut tmp = tempfile::NamedTempFile::new().expect("tempfile");
        let content = vec![0xAB_u8; 2048];
        tmp.write_all(&content).expect("write");
        let path = tmp.path().to_owned();

        let outcome = pack_file_or_warn(&path, 512);
        match outcome {
            FilePollOutcome::Oversize { path_hash, err } => {
                assert_eq!(err.size_bytes, 2048);
                assert_eq!(
                    path_hash,
                    hash_bytes(path.to_string_lossy().as_bytes()),
                    "path hash must be over the path string"
                );
            }
            other => panic!("expected Oversize, got {other:?}"),
        }
    }

    #[test]
    fn host_pack_file_or_warn_missing_file_skipped() {
        // Non-existent path → Skipped("stat failed"). Stable on any platform.
        let path = std::path::PathBuf::from("/nonexistent/wiredesk-host-test-FILE-DNE-XYZ.bin");
        match pack_file_or_warn(&path, MAX_FILE_BYTES) {
            FilePollOutcome::Skipped(_) => {}
            other => panic!("expected Skipped, got {other:?}"),
        }
    }

    #[test]
    fn host_outbound_dedup_skips_same_file_hash() {
        // Brief T5 mirror (Win side): after stamping LastKind::File(hash),
        // the production poll-path guard (`matches_file_hash`) short-circuits
        // the next tick. This test exercises the dedup gate in isolation.
        use std::io::Write;
        let mut tmp = tempfile::NamedTempFile::new().expect("tempfile");
        let content = vec![0x42_u8; 1024];
        tmp.write_all(&content).expect("write");
        let path = tmp.path().to_owned();

        let outcome = pack_file_or_warn(&path, MAX_FILE_BYTES);
        let hash = match outcome {
            FilePollOutcome::Ready { hash, .. } => hash,
            other => panic!("expected Ready, got {other:?}"),
        };

        // Stamp + assert dedup hit.
        let last = LastKind::File(hash);
        assert!(
            last.matches_file_hash(hash),
            "stamped hash must short-circuit next tick"
        );

        // Different content → different hash → no dedup.
        let mut tmp2 = tempfile::NamedTempFile::new().expect("tempfile2");
        let content2 = vec![0x99_u8; 1024];
        tmp2.write_all(&content2).expect("write");
        let outcome2 = pack_file_or_warn(tmp2.path(), MAX_FILE_BYTES);
        let hash2 = match outcome2 {
            FilePollOutcome::Ready { hash, .. } => hash,
            other => panic!("expected Ready, got {other:?}"),
        };
        assert_ne!(hash, hash2);
        assert!(
            !last.matches_file_hash(hash2),
            "different content hash must NOT dedup"
        );
    }

    #[test]
    fn host_outbound_emits_offer_and_chunks_for_file() {
        // Drive the poll-path internals: synthesize content → pack via helper
        // → run through build_offer_and_chunks → assert offer shape
        // (format=FORMAT_FILE, total_len=packed_len) + chunks reassemble.
        use std::io::Write;
        let mut tmp = tempfile::NamedTempFile::new().expect("tempfile");
        let content: Vec<u8> = (0..(CHUNK_SIZE * 4 + 17))
            .map(|i| (i & 0xFF) as u8)
            .collect();
        tmp.write_all(&content).expect("write");
        let path = tmp.path().to_owned();

        let outcome = pack_file_or_warn(&path, MAX_FILE_BYTES);
        let packed = match outcome {
            FilePollOutcome::Ready { packed, .. } => packed,
            other => panic!("expected Ready, got {other:?}"),
        };

        let msgs = build_offer_and_chunks(FORMAT_FILE, &packed);
        assert!(
            msgs.len() > 2,
            "must emit offer + >=2 chunks for ~4 KB payload"
        );

        // Offer assertion.
        match &msgs[0] {
            Message::ClipOffer { format, total_len } => {
                assert_eq!(*format, FORMAT_FILE);
                assert_eq!(*total_len as usize, packed.len());
            }
            other => panic!("expected ClipOffer, got {other:?}"),
        }

        // Chunks reassemble byte-for-byte → packed payload (header + content).
        let mut reassembled = Vec::new();
        for (i, m) in msgs[1..].iter().enumerate() {
            match m {
                Message::ClipChunk { index, data } => {
                    assert_eq!(*index as usize, i, "chunks must be sequential");
                    reassembled.extend_from_slice(data);
                }
                other => panic!("expected ClipChunk at {i}, got {other:?}"),
            }
        }
        assert_eq!(reassembled, packed);
    }

    #[test]
    fn host_outbound_oversize_emits_warning_only() {
        // Win mirror of Mac's mac_outbound_oversize_emits_toast_only:
        // - File over limit → Oversize branch fires.
        // - Code path emits a warning (pending_warning) — NOT a ClipOffer.
        // - LastKind is stamped with OversizeFile(path_hash) so the next
        //   tick short-circuits.
        use std::io::Write;
        let mut tmp = tempfile::NamedTempFile::new().expect("tempfile");
        let content = vec![0u8; 2048];
        tmp.write_all(&content).expect("write");
        let path = tmp.path().to_owned();

        // Reproduce the production branch shape on a fresh ClipboardSync.
        let mut sync = ClipboardSync::new_for_test();
        match pack_file_or_warn(&path, 256) {
            FilePollOutcome::Oversize { path_hash, err } => {
                sync.pending_warning = Some(format_oversize_file_toast(&err, MAX_FILE_BYTES));
                sync.last = LastKind::OversizeFile(path_hash);
            }
            other => panic!("expected Oversize, got {other:?}"),
        }

        // No outbox packets emitted (no transfer started).
        assert!(
            sync.pending_outbox.is_empty(),
            "no offer/chunk packets for oversize"
        );

        // Warning surfaces through take_warning.
        let warning = sync.take_warning().expect("warning must be set");
        assert!(
            warning.contains("too large"),
            "warning missing prefix: {warning}"
        );
        assert!(
            warning.contains("smaller"),
            "warning missing hint: {warning}"
        );
        assert!(
            warning.contains("limit"),
            "warning missing limit: {warning}"
        );

        // Oversize slot stamped via path hash so next tick short-circuits.
        let path_hash = hash_bytes(path.to_string_lossy().as_bytes());
        assert!(
            sync.last.matches_file_hash(path_hash),
            "OversizeFile slot must be stamped"
        );
    }

    #[test]
    fn host_outbound_oversize_path_hash_cached() {
        // Symmetric with mac_outbound_oversize_path_hash_cached: after the
        // first oversize stamp, the next tick's matches_file_hash gate must
        // short-circuit BEFORE re-running pack_file_or_warn / re-emitting
        // the warning (avoid spam every 500ms).
        use std::io::Write;
        let mut tmp = tempfile::NamedTempFile::new().expect("tempfile");
        tmp.write_all(&vec![0u8; 4096]).expect("write");
        let path = tmp.path().to_owned();

        let mut sync = ClipboardSync::new_for_test();

        // First tick: oversize → stamp.
        let path_hash = hash_bytes(path.to_string_lossy().as_bytes());
        sync.last = LastKind::OversizeFile(path_hash);

        // Second-tick logic: matches_file_hash must be true → short-circuit.
        assert!(
            sync.last.matches_file_hash(path_hash),
            "repeated oversize path must hit dedup branch"
        );
    }

    // ------------------------------------------------------------
    // Task 7a: receive_files flag + ClipDecline path for FORMAT_FILE
    // ------------------------------------------------------------

    #[test]
    fn host_incoming_file_declined_when_flag_off() {
        // receive_files=false → on_offer(FORMAT_FILE) must return ClipDecline
        // AND leave reassembly state un-armed so subsequent chunks for the
        // declined offer hit the expected_len==0 drop guard.
        let mut sync = ClipboardSync::new_for_test();
        sync.set_receive_files_for_test(false);

        let reply = sync.on_offer(FORMAT_FILE, 4096);
        match reply {
            Some(Message::ClipDecline { format }) => assert_eq!(format, FORMAT_FILE),
            other => panic!("expected ClipDecline {{ FORMAT_FILE }}, got {other:?}"),
        }
        assert_eq!(sync.expected_len, 0);
        assert_eq!(sync.expected_format, 0);
        assert_eq!(sync.incoming_total.load(Ordering::Relaxed), 0);
        assert_eq!(sync.incoming_progress.load(Ordering::Relaxed), 0);

        for i in 0..8u16 {
            sync.on_chunk(i, vec![0u8; 128]);
        }
        assert!(
            sync.received.is_empty(),
            "post-decline chunks must not buffer"
        );
        assert_eq!(sync.received_total, 0);
    }

    #[test]
    fn host_incoming_file_accepted_when_flag_on() {
        // receive_files=true → on_offer(FORMAT_FILE) must NOT decline; it
        // arms reassembly state ready for chunks. Task 7c adds the actual
        // commit path; this test only covers the policy gate.
        let mut sync = ClipboardSync::new_for_test();
        sync.set_receive_files_for_test(true);

        let reply = sync.on_offer(FORMAT_FILE, 4096);
        assert!(
            reply.is_none(),
            "accepted offer must not return ClipDecline"
        );
        assert_eq!(sync.expected_len, 4096);
        assert_eq!(sync.expected_format, FORMAT_FILE);
        assert_eq!(sync.incoming_total.load(Ordering::Relaxed), 4096);
        assert_eq!(sync.incoming_progress.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn host_receive_files_toggle_is_live_across_offers() {
        // Task 8 live-toggle guarantee: `on_offer` must re-read the
        // `receive_files` flag on EVERY call, not cache it at construction.
        // This is the property that lets the Settings UI store into the
        // shared Arc and have the running session honor it without a restart.
        // We flip the flag between offers on the SAME instance and assert the
        // accept/decline policy follows each store.
        let mut sync = ClipboardSync::new_for_test();
        let flag = sync.receive_files.clone(); // external handle, as main.rs holds

        // Start ON → file offer accepted.
        flag.store(true, Ordering::Relaxed);
        assert!(
            sync.on_offer(FORMAT_FILE, 4096).is_none(),
            "flag ON → offer accepted"
        );

        // Flip OFF via the external handle → next offer declined live.
        flag.store(false, Ordering::Relaxed);
        match sync.on_offer(FORMAT_FILE, 4096) {
            Some(Message::ClipDecline { format }) => assert_eq!(format, FORMAT_FILE),
            other => panic!("flag OFF → expected ClipDecline, got {other:?}"),
        }

        // Flip back ON → accepted again, no restart in between.
        flag.store(true, Ordering::Relaxed);
        assert!(
            sync.on_offer(FORMAT_FILE, 4096).is_none(),
            "flag back ON → offer accepted again"
        );
    }

    #[test]
    fn host_incoming_file_oversize_offer_dropped_no_decline() {
        // Even with receive_files=true, an offer past MAX_FILE_BYTES + name
        // headroom is dropped silently (no ClipDecline — that's reserved for
        // policy refusals). Reassembly stays un-armed.
        let mut sync = ClipboardSync::new_for_test();
        sync.set_receive_files_for_test(true);

        let huge = (MAX_FILE_PAYLOAD_BYTES + 1) as u32;
        let reply = sync.on_offer(FORMAT_FILE, huge);
        assert!(reply.is_none(), "oversize dropped without ClipDecline");
        assert_eq!(sync.expected_len, 0);
        assert_eq!(sync.expected_format, 0);
    }

    #[test]
    fn host_incoming_text_image_unaffected_by_receive_files_flag() {
        // Regression: flipping receive_files=false must NOT affect text or
        // image offers — they continue to be processed normally.
        let mut sync = ClipboardSync::new_for_test();
        sync.set_receive_files_for_test(false);

        // Text accepted.
        let r1 = sync.on_offer(FORMAT_TEXT_UTF8, 64);
        assert!(r1.is_none());
        assert_eq!(sync.expected_format, FORMAT_TEXT_UTF8);
        // Reset state before image (otherwise the next on_offer triggers
        // mid-reassembly abort warning, harmless but noisy).
        sync.reset_reassembly();

        // Image accepted.
        let r2 = sync.on_offer(FORMAT_PNG_IMAGE, 1024);
        assert!(r2.is_none());
        assert_eq!(sync.expected_format, FORMAT_PNG_IMAGE);
    }

    // ------------------------------------------------------------
    // Task 7c: Win inbound file commit (unpack + sanitize + write)
    // Mirror of Mac Task 7b. Win CF_HDROP FFI is skipped on macOS hosts
    // (cfg(not(windows)) stub returns ClipboardLocked, which commit_file
    // logs as a warning and otherwise continues — the file is still on
    // disk in the cache override dir for the test assertions).
    // ------------------------------------------------------------

    /// Build a `ClipboardSync` with `receive_files=true` and a tempdir
    /// override for the cache. Returns (sync, tempdir) — caller keeps the
    /// tempdir alive for the duration of the test (drop = cleanup).
    fn sync_with_tempdir() -> (ClipboardSync, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut sync = ClipboardSync::new_for_test();
        sync.set_cache_dir_override(dir.path().to_path_buf());
        (sync, dir)
    }

    #[test]
    fn host_incoming_file_commits_to_cache() {
        // Feed a ClipOffer + chunks for a small file, then verify the file
        // landed in the cache override directory with byte-equal content
        // and LastKind::File got stamped with the content hash. Brief T5
        // mirror (Win side).
        let (mut sync, dir) = sync_with_tempdir();

        let name = "contract.pdf";
        let content: Vec<u8> = (0..2048).map(|i| (i & 0xFF) as u8).collect();
        let packed = pack_first_chunk(name, &content).expect("pack");

        feed_offer(&mut sync, FORMAT_FILE, &packed);

        let expected = dir.path().join(name);
        assert!(expected.exists(), "file must land in cache dir");
        let on_disk = std::fs::read(&expected).expect("read written file");
        assert_eq!(on_disk, content, "content must round-trip byte-for-byte");

        // LastKind::File must hold the content hash (loop avoidance — next
        // tick reading the same CF_HDROP must short-circuit on
        // matches_file_hash).
        let expected_hash = hash_bytes(&content);
        assert!(
            sync.last.matches_file_hash(expected_hash),
            "LastKind::File must be stamped with content hash"
        );
        assert!(matches!(sync.last, LastKind::File(_)));

        // CommittedPayload mirror for in-test introspection.
        match sync.last_committed.as_ref().expect("committed") {
            CommittedPayload::File {
                path,
                name: n,
                content: c,
            } => {
                assert_eq!(path, &expected);
                assert_eq!(n, name);
                assert_eq!(c, &content);
            }
            other => panic!("expected File, got {other:?}"),
        }

        // After successful delivery the in-flight stamp is cleared — a
        // subsequent reset() must NOT remove the file the user now owns.
        assert!(
            sync.in_flight_file_path.is_none(),
            "successful commit must clear in_flight_file_path"
        );
        sync.reset();
        assert!(expected.exists(), "delivered file must survive reset()");
    }

    #[test]
    fn host_incoming_file_sanitizes_traversal() {
        // Path-traversal name "../evil.exe" — sanitize_basename strips path
        // components and "..", leaving "evil.exe". The file must land inside
        // the cache dir, never one directory up (brief T4 + AC6).
        let (mut sync, dir) = sync_with_tempdir();

        let content = b"MZ\x00\x00 fake PE header".to_vec();
        let packed = pack_first_chunk("../evil.exe", &content).expect("pack");

        feed_offer(&mut sync, FORMAT_FILE, &packed);

        let safe = dir.path().join("evil.exe");
        assert!(safe.exists(), "sanitized file must land inside cache dir");

        // No "../evil.exe" outside the cache dir.
        let parent_evil = dir.path().parent().unwrap().join("evil.exe");
        assert!(
            !parent_evil.exists(),
            "traversal must not write outside cache: {}",
            parent_evil.display()
        );

        let on_disk = std::fs::read(&safe).expect("read");
        assert_eq!(on_disk, content);
    }

    #[test]
    fn host_incoming_file_unicode_filename() {
        // "привет 🎉.pdf" must round-trip as the actual on-disk basename
        // (brief T3 + AC5). NTFS is UTF-16 native so the basename is
        // byte-equal to the input on a Windows host; on macOS dev the
        // tempdir is on APFS which is also UTF-8 native.
        let (mut sync, dir) = sync_with_tempdir();

        let name = "привет 🎉.pdf";
        let content = vec![0xAB_u8; 1024];
        let packed = pack_first_chunk(name, &content).expect("pack");

        feed_offer(&mut sync, FORMAT_FILE, &packed);

        let expected = dir.path().join(name);
        assert!(
            expected.exists(),
            "unicode filename must round-trip: {}",
            expected.display()
        );
        assert_eq!(std::fs::read(&expected).expect("read"), content);
    }

    #[test]
    fn host_incoming_file_oversize_declined() {
        // total_len > MAX_FILE_PAYLOAD_BYTES → silent drop in on_offer (no
        // ClipDecline — reserved for policy refusals). State stays un-armed,
        // no file is written (AC4).
        let (mut sync, dir) = sync_with_tempdir();

        let huge = (MAX_FILE_PAYLOAD_BYTES + 1) as u32;
        let reply = sync.on_offer(FORMAT_FILE, huge);
        assert!(reply.is_none(), "silent drop, no ClipDecline");
        assert_eq!(sync.expected_len, 0);
        assert_eq!(sync.expected_format, 0);

        // Even if a peer keeps sending chunks past the reject, they must be
        // dropped by the expected_len==0 guard and no file is created.
        sync.on_chunk(0, vec![0u8; 256]);
        let dir_empty = std::fs::read_dir(dir.path())
            .expect("read_dir")
            .next()
            .is_none();
        assert!(
            dir_empty,
            "cache dir must remain empty after oversize reject"
        );
        assert!(sync.last_committed.is_none());
    }

    #[test]
    fn host_incoming_partial_file_cleaned_on_reset() {
        // Simulate the mid-write abort scenario: commit_file stamps
        // `in_flight_file_path` BEFORE writing; if reset() fires before
        // the slot is cleared (e.g. write panic, manual abort injection,
        // or a disconnect mid-transfer), the partial file is removed so
        // a stale fragment doesn't survive the session boundary.
        let (mut sync, dir) = sync_with_tempdir();
        let partial = dir.path().join("partial.bin");
        // Materialize a "partial" file the way commit_file would mid-write:
        // some bytes are on disk but the commit hasn't completed yet.
        std::fs::write(&partial, b"partial").expect("write partial");
        sync.in_flight_file_path = Some(partial.clone());
        assert!(partial.exists(), "fixture: partial file must exist");

        sync.reset();

        assert!(
            !partial.exists(),
            "reset must remove the in-flight partial file: {}",
            partial.display()
        );
        assert!(
            sync.in_flight_file_path.is_none(),
            "reset must clear the in-flight path slot"
        );
    }

    #[test]
    fn host_incoming_partial_file_missing_no_panic_on_reset() {
        // Defensive: if reset() runs after the partial file has already been
        // deleted (vacuum tick, external process, AV quarantine), the
        // cleanup branch must swallow `NotFound` without logging an error
        // or panicking.
        let (mut sync, dir) = sync_with_tempdir();
        let ghost = dir.path().join("ghost.bin");
        // Stamp but don't actually create the file.
        sync.in_flight_file_path = Some(ghost);

        sync.reset(); // must not panic

        assert!(sync.in_flight_file_path.is_none());
    }

    #[test]
    fn host_text_and_image_commit_still_work() {
        // Regression: after extending commit() with the FORMAT_FILE branch
        // and changing the reset() lifecycle, the existing text and image
        // paths must still commit normally. AC3 in the brief — Win side.
        let (mut sync, _dir) = sync_with_tempdir();

        // Text path.
        feed_offer(&mut sync, FORMAT_TEXT_UTF8, b"hello, world");
        match sync.last_committed.as_ref().expect("text committed") {
            CommittedPayload::Text(s) => assert_eq!(s, "hello, world"),
            other => panic!("expected Text, got {other:?}"),
        }

        // Image path. Use a synthetic 4×4 RGBA → encoded PNG.
        let original = synthetic_rgba_4x4();
        let png = encode_rgba_to_png(&original).expect("encode");
        feed_offer(&mut sync, FORMAT_PNG_IMAGE, &png);
        match sync.last_committed.as_ref().expect("image committed") {
            CommittedPayload::Image {
                width,
                height,
                bytes,
            } => {
                assert_eq!(*width, original.width);
                assert_eq!(*height, original.height);
                assert_eq!(bytes.as_slice(), &*original.bytes);
            }
            other => panic!("expected Image, got {other:?}"),
        }
    }

    #[test]
    fn host_incoming_file_unpack_failure_leaves_state_clean() {
        // Bogus first-chunk payload (declared name_len > actual buffer)
        // makes unpack_first_chunk return Truncated. commit() must log and
        // skip without panicking or stamping anything. A subsequent valid
        // offer must commit normally — no lingering state.
        let (mut sync, dir) = sync_with_tempdir();

        // Fabricate a payload with name_len=99 but only 4 bytes total.
        let bogus = vec![99, 0, b'A', b'B'];
        feed_offer(&mut sync, FORMAT_FILE, &bogus);

        assert!(sync.last_committed.is_none(), "no commit on unpack failure");
        let dir_empty = std::fs::read_dir(dir.path())
            .expect("read_dir")
            .next()
            .is_none();
        assert!(dir_empty, "cache dir stays empty on unpack failure");

        // Receiver must be ready for a fresh offer.
        assert_eq!(sync.expected_len, 0);
        assert_eq!(sync.expected_format, 0);
        assert!(
            matches!(sync.last, LastKind::None),
            "no stamp on unpack failure: {:?}",
            sync.last
        );

        // Follow-up valid file commit succeeds.
        let content = b"valid".to_vec();
        let packed = pack_first_chunk("good.txt", &content).expect("pack");
        feed_offer(&mut sync, FORMAT_FILE, &packed);
        assert!(
            dir.path().join("good.txt").exists(),
            "next file must commit"
        );
    }

    #[test]
    fn host_incoming_file_reserved_ntfs_name_prefixed() {
        // CON.txt → _CON.txt on disk (sanitize_basename rule for reserved
        // NTFS device names). Especially relevant on the Windows host — a
        // raw "CON.txt" would either fail or open the console device.
        let (mut sync, dir) = sync_with_tempdir();
        let content = b"CON device test".to_vec();
        let packed = pack_first_chunk("CON.txt", &content).expect("pack");

        feed_offer(&mut sync, FORMAT_FILE, &packed);

        assert!(
            dir.path().join("_CON.txt").exists(),
            "NTFS reserved stem must be prefixed: _CON.txt"
        );
        assert!(
            !dir.path().join("CON.txt").exists(),
            "raw reserved name must not appear"
        );
    }

    #[test]
    fn host_incoming_file_empty_name_falls_back_to_clipboard_bin() {
        // Empty raw name (or one stripped to "" by sanitize) → fallback
        // "clipboard.bin". Forms an end-to-end test of the FALLBACK_BASENAME
        // path inside commit_file.
        let (mut sync, dir) = sync_with_tempdir();
        // Use ".." as the name — sanitize_basename collapses to fallback.
        let content = b"data".to_vec();
        let packed = pack_first_chunk("..", &content).expect("pack");

        feed_offer(&mut sync, FORMAT_FILE, &packed);

        assert!(
            dir.path().join("clipboard.bin").exists(),
            "fallback basename must materialize"
        );
    }

    #[test]
    fn host_resolve_cache_dir_honours_override() {
        // The cache_dir_override slot (test-only setter) bypasses both
        // TEMP and dirs::cache_dir(). Sanity check before we trust the
        // tempdir injection across the rest of the suite.
        let mut sync = ClipboardSync::new_for_test();
        let dir = tempfile::tempdir().expect("tempdir");
        sync.set_cache_dir_override(dir.path().to_path_buf());
        assert_eq!(sync.resolve_cache_dir(), dir.path().to_path_buf());
    }

    #[test]
    fn host_default_cache_dir_returns_some_path() {
        // Smoke check: the resolution chain (TEMP → dirs::cache_dir() →
        // env::temp_dir()) always yields *something* on every supported
        // target. We don't care which branch wins — only that the call
        // never returns an empty path that would later fail
        // `create_dir_all`.
        let p = default_cache_dir();
        assert!(p.file_name().is_some(), "cache_dir must end in WireDesk");
        assert_eq!(p.file_name().and_then(|s| s.to_str()), Some("WireDesk"));
    }

    #[test]
    fn host_run_startup_vacuum_handles_missing_dir() {
        // Direct integration check: the helper must not panic when the
        // cache directory hasn't been created yet (first-run boot). We
        // can't redirect the production helper to a tempdir (it reads
        // %TEMP%/dirs::cache_dir() unconditionally) but we *can* assert
        // the underlying call against a known-missing path matches the
        // same Ok(0) contract the helper relies on.
        let missing = std::env::temp_dir().join("wd-host-cache-vacuum-doesnotexist-9a-startup");
        let _ = std::fs::remove_dir_all(&missing);
        let res =
            wiredesk_core::cache_vacuum::vacuum_cache_dir(&missing, Duration::from_secs(24 * 3600));
        assert!(res.is_ok());
        assert_eq!(res.unwrap(), 0);

        // And the helper itself must not panic when called against
        // whatever the production resolver yields — even if the path
        // doesn't exist yet.
        run_startup_vacuum(Duration::from_secs(24 * 3600));
    }

    #[test]
    fn host_run_startup_vacuum_removes_old_files_via_core() {
        // Drive the underlying core helper directly against a tempdir
        // (parallel to the Mac side's wiring). Asserts the end-to-end
        // contract production relies on: old files get removed, fresh
        // files survive. The standalone helper run_startup_vacuum
        // resolves %TEMP%/etc. — we can't divert it without an env
        // mutation that would race other tests, so we cover its core
        // dependency here.
        use filetime::{set_file_mtime, FileTime};
        use std::fs;

        let dir = tempfile::tempdir().expect("tempdir");
        let old_path = dir.path().join("old.bin");
        let fresh_path = dir.path().join("fresh.bin");
        fs::write(&old_path, b"old").expect("write old");
        fs::write(&fresh_path, b"fresh").expect("write fresh");

        let old_ft = FileTime::from_system_time(
            std::time::SystemTime::now() - Duration::from_secs(30 * 3600),
        );
        set_file_mtime(&old_path, old_ft).expect("set old mtime");

        let removed = wiredesk_core::cache_vacuum::vacuum_cache_dir(
            dir.path(),
            Duration::from_secs(24 * 3600),
        )
        .expect("vacuum");

        assert_eq!(removed, 1, "only the >24h file should be removed");
        assert!(!old_path.exists(), "old file should be gone");
        assert!(fresh_path.exists(), "fresh file should survive");
    }

    // ------------------------------------------------------------
    // Task 9b: pre-stamp helper for CF_HDROP at process startup
    // ------------------------------------------------------------

    #[test]
    fn host_pre_stamp_file_path_stamps_normal_file() {
        // Tempfile with 4 KB of synthetic content → Stamped with name and
        // content-hash. Drives the happy path the host startup pre-stamp
        // hits when the OS clipboard already carries CF_HDROP at boot.
        use std::io::Write;
        let mut tmp = tempfile::NamedTempFile::new().expect("tempfile");
        let content: Vec<u8> = (0..4096).map(|i| (i & 0xFF) as u8).collect();
        tmp.write_all(&content).expect("write");
        let path = tmp.path().to_owned();

        match pre_stamp_file_path(&path, MAX_FILE_BYTES) {
            FilePreStampOutcome::Stamped { name, hash } => {
                assert_eq!(name, path.file_name().unwrap().to_string_lossy());
                assert_eq!(hash, hash_bytes(&content));
            }
            other => panic!("expected Stamped, got {other:?}"),
        }
    }

    #[test]
    fn host_pre_stamp_file_path_skips_oversize() {
        // Tempfile with 2 KB of content but 1 KB limit → Oversize. Contract:
        // must NOT read content (defeats the cap) and must NOT signal a
        // stamp value back — caller leaves `LastKind` empty so runtime poll
        // surfaces the warning on first tick.
        use std::io::Write;
        let mut tmp = tempfile::NamedTempFile::new().expect("tempfile");
        let content: Vec<u8> = vec![0xAA; 2048];
        tmp.write_all(&content).expect("write");
        let path = tmp.path().to_owned();

        match pre_stamp_file_path(&path, 1024) {
            FilePreStampOutcome::Oversize { size_bytes } => {
                assert_eq!(size_bytes, 2048);
            }
            other => panic!("expected Oversize, got {other:?}"),
        }
    }

    #[test]
    fn host_pre_stamp_file_path_skipped_for_missing_file() {
        // Non-existent path → Skipped. The startup probe must not panic if
        // CF_HDROP points at a file that disappeared between sessions (user
        // deleted it during host downtime).
        let path = std::path::PathBuf::from("/nonexistent/wiredesk-host-test-9b-missing.bin");
        match pre_stamp_file_path(&path, MAX_FILE_BYTES) {
            FilePreStampOutcome::Skipped(_) => {}
            other => panic!("expected Skipped, got {other:?}"),
        }
    }

    #[test]
    fn host_pre_stamp_then_runtime_poll_dedups() {
        // End-to-end smoke: stamp the helper output via LastKind::File and
        // verify the runtime poll-tick (pack_file_or_warn → matches_file_hash)
        // dedups → no resend on first tick after host boot. Regression guard
        // for the "stamp_initial handles pre-existing file" plan checkbox.
        use std::io::Write;
        let mut tmp = tempfile::NamedTempFile::new().expect("tempfile");
        let content = b"pre-existing host clipboard file";
        tmp.write_all(content).expect("write");
        let path = tmp.path().to_owned();

        let last = match pre_stamp_file_path(&path, MAX_FILE_BYTES) {
            FilePreStampOutcome::Stamped { hash, .. } => LastKind::File(hash),
            other => panic!("expected Stamped, got {other:?}"),
        };

        match pack_file_or_warn(&path, MAX_FILE_BYTES) {
            FilePollOutcome::Ready { hash, .. } => {
                assert!(
                    last.matches_file_hash(hash),
                    "runtime poll must dedup against pre-stamped LastKind::File"
                );
            }
            other => panic!("expected Ready, got {other:?}"),
        }
    }

    #[test]
    fn host_pre_stamp_oversize_does_not_pollute_lastkind() {
        // Oversize files at startup must NOT produce a LastKind::File or
        // LastKind::OversizeFile stamp — the runtime poll path needs to fire
        // its oversize branch (and push_warning) on the first tick so the
        // user actually sees the tray-balloon notification.
        use std::io::Write;
        let mut tmp = tempfile::NamedTempFile::new().expect("tempfile");
        let content: Vec<u8> = vec![0xDD; 4096];
        tmp.write_all(&content).expect("write");
        let path = tmp.path().to_owned();

        // Simulate the host startup branch: pre-stamp -> Oversize -> no stamp.
        let last = match pre_stamp_file_path(&path, 1024) {
            FilePreStampOutcome::Oversize { .. } => LastKind::None,
            other => panic!("expected Oversize, got {other:?}"),
        };

        assert_eq!(
            last,
            LastKind::None,
            "oversize pre-stamp must NOT set LastKind"
        );
    }

    #[test]
    fn host_stamp_initial_none_input_returns_none() {
        let last = stamp_initial(None, || None);
        assert_eq!(last, LastKind::None, "no clipboard → no stamp");
    }

    #[test]
    fn host_stamp_initial_probes_files_without_arboard() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("initial.txt");
        std::fs::write(&file, b"initial").unwrap();
        assert_eq!(
            stamp_initial(None, || Some(file)),
            LastKind::File(hash_bytes(b"initial"))
        );
    }
}
