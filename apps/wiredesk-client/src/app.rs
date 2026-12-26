use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use wiredesk_protocol::message::Message;
use wiredesk_protocol::packet::Packet;

use crate::config::ClientConfig;
use crate::input::mapper::InputMapper;
use crate::keyboard_tap::{self, TapEvent, TapHandle};
use crate::mac_window;
use crate::monitor;

const HOTKEY_MODIFIER: &str = if cfg!(windows) { "Ctrl" } else { "Cmd" };

fn visible_serial_port(name: &str, windows: bool) -> bool {
    // macOS lists a dial-in /dev/tty.* alias for the call-out device.
    // Windows already supplies the port names to open, including COM10+.
    windows || name.starts_with("/dev/cu.")
}

fn transport_choices(windows: bool) -> &'static [(&'static str, &'static str)] {
    const SERIAL: (&str, &str) = ("serial", "USB-Serial");
    const BLE: (&str, &str) = ("bluetooth", "Bluetooth LE");
    const RFCOMM: (&str, &str) = ("rfcomm", "Bluetooth Classic (RFCOMM)");
    if windows {
        &[SERIAL, RFCOMM]
    } else {
        &[SERIAL, BLE, RFCOMM]
    }
}

fn transport_label(cfg: &ClientConfig) -> String {
    match cfg.transport.as_str() {
        "bluetooth" => {
            let peer = &cfg.bluetooth.peer_name;
            format!(
                "Bluetooth: {}",
                if peer.is_empty() { "(any host)" } else { peer }
            )
        }
        "rfcomm" => {
            let peer = &cfg.rfcomm.peer_address;
            format!(
                "Bluetooth Classic: {}",
                if peer.is_empty() {
                    "(any paired host)"
                } else {
                    peer
                }
            )
        }
        _ => format!("Serial: {}", cfg.port),
    }
}

/// Labels belong to the transport factory created at launch. Settings can
/// already contain a different, unapplied peer or port during a reconnect.
struct TransportLabels {
    primary: String,
    serial: String,
}

impl TransportLabels {
    fn new(cfg: &ClientConfig) -> Self {
        Self {
            primary: transport_label(cfg),
            serial: format!("Serial: {}", cfg.port),
        }
    }

    fn current(&self, using_serial: bool) -> &str {
        if using_serial {
            &self.serial
        } else {
            &self.primary
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum ConnectionState {
    Disconnected,
    Connecting,
    Connected,
    /// Link supervisor is reopening the transport after a disconnect. The
    /// 1-based attempt number is stored separately in `WireDeskApp`
    /// (`reconnect_attempt`) so the enum stays `Copy`.
    Reconnecting,
}

impl std::fmt::Display for ConnectionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConnectionState::Disconnected => write!(f, "Not connected"),
            ConnectionState::Connecting => write!(f, "Connecting…"),
            ConnectionState::Connected => write!(f, "Connected"),
            ConnectionState::Reconnecting => write!(f, "Reconnecting…"),
        }
    }
}

/// State to show while the supervisor is (re)opening the transport: a cold
/// start (no handshake ever completed) is a first connect — "Connecting…" —
/// while any later cycle is a true "Reconnecting…". Pure helper so the
/// wording rule is unit-testable.
fn reconnect_state(ever_connected: bool) -> ConnectionState {
    if ever_connected {
        ConnectionState::Reconnecting
    } else {
        ConnectionState::Connecting
    }
}

/// Messages from the transport thread to the UI.
#[derive(Debug)]
#[allow(dead_code)]
pub enum TransportEvent {
    Connected {
        using_serial: bool,
        host_name: String,
        screen_w: u16,
        screen_h: u16,
    },
    Disconnected(String),
    /// The link supervisor is reopening the transport after a disconnect.
    /// `attempt` is the 1-based reopen attempt number (drives the
    /// "Reconnecting… (attempt N)" status, Task 5).
    Reconnecting {
        attempt: u32,
    },
    ClipboardFromHost(String),
    Heartbeat,
    /// Transient user-facing notification — surfaced as an inline toast in the
    /// chrome panel for ~3 seconds. Used by the clipboard poll thread when an
    /// oversize image is dropped (so the user knows their copy didn't make it
    /// to the peer), but kept generic for any future single-line warning.
    Toast(String),
}

/// How long to wait after a fullscreen exit before trying to put the window
/// back. macOS animates the Spaces transition for roughly half a second and
/// drops position commands issued during it.
const FULLSCREEN_SETTLE: Duration = Duration::from_millis(600);

/// Gap between restore attempts once the first one has fired.
const RESTORE_RETRY: Duration = Duration::from_millis(300);

/// Give up after this many attempts (~2 s of trying) and fall back to the
/// off-screen rescue, so a window that refuses to move is at least reachable.
const RESTORE_MAX_ATTEMPTS: u8 = 6;

/// How close the window has to land to count as restored. AppKit clamps
/// positions against the menu bar and Dock, so an exact match is not
/// guaranteed even on success.
const RESTORE_TOLERANCE: f32 = 24.0;

/// If winit hasn't confirmed a `Fullscreen` command we issued within this
/// long, stop treating the mismatch as ours and believe the reported state.
const FULLSCREEN_CONFIRM_TIMEOUT: Duration = Duration::from_secs(2);

/// Decide what to do when winit's reported fullscreen state disagrees with
/// ours.
///
/// `Some(state)` means "adopt this"; `None` means the disagreement is
/// expected and must be ignored.
///
/// The subtlety is borderless fullscreen. We enter it by removing
/// decorations and sizing the window to the display — winit is never told
/// "fullscreen", so `viewport().fullscreen` stays `false` for as long as we
/// are in it. Treating that as "the user left fullscreen" is what made the
/// window drop out of fullscreen ~2 s after every Cmd+Enter, taking capture
/// with it. A *native* fullscreen (the fallback path when no monitor could
/// be resolved) is still visible to winit and still worth following: that is
/// how ⌃⌘F and the green button are noticed.
/// Should the window sit above the menu bar right now?
///
/// Only a focused borderless fullscreen wants that level. Native fullscreen
/// gets its own Space and manages the menu bar itself, and an unfocused
/// window must never float above other apps — see [`WireDeskApp::sync_fullscreen_level`].
/// Pure so the rule is testable without AppKit.
fn wants_above_menu_bar(fullscreen: bool, native: bool, focused: bool) -> bool {
    fullscreen && !native && focused
}

fn decide_fullscreen_sync(ours: bool, reported: bool, native: bool) -> Option<bool> {
    if reported == ours {
        return None;
    }
    if ours && !native && !reported {
        // Borderless: winit reporting "not fullscreen" is the normal state
        // of affairs, not an event.
        return None;
    }
    Some(reported)
}

/// A queued attempt to put the window back where it was before fullscreen.
#[derive(Debug, Clone, Copy)]
struct PendingRestore {
    pos: egui::Pos2,
    size: egui::Vec2,
    /// Earliest instant the next attempt may fire.
    next_at: Instant,
    attempts: u8,
}

/// True when the window's outer origin is close enough to `target` to call
/// the restore done.
fn restore_landed(actual: egui::Pos2, target: egui::Pos2) -> bool {
    (actual.x - target.x).abs() <= RESTORE_TOLERANCE
        && (actual.y - target.y).abs() <= RESTORE_TOLERANCE
}

/// How long the window has to stay still before its geometry is written to
/// the config. Long enough that a drag or a resize produces a single write,
/// short enough that a quick move-then-quit still gets persisted by the
/// `update()` path before `on_exit` has to catch it.
const GEOMETRY_SETTLE: Duration = Duration::from_millis(800);

/// Ignore sub-pixel jitter: AppKit reports fractional points on scaled
/// displays and we don't want a rewrite for a 0.5pt drift.
const GEOMETRY_EPSILON: f32 = 1.0;

/// State of the one-shot "did the restored position land off-screen?" check.
///
/// The restored rectangle can point at a display that has since been
/// unplugged (closed the window on the external monitor, came back with just
/// the laptop). macOS does not reliably pull such a window back, so we look
/// once — after giving winit a beat to actually place the window — and move
/// it onto the primary display if nothing is visible.
#[derive(Debug, Clone, Copy)]
enum OffscreenCheck {
    /// Waiting out the settle delay that started at this instant.
    Armed(Instant),
}

/// Smallest visible sliver that still counts as "the user can grab this
/// window". Roughly a title-bar-sized corner.
const MIN_VISIBLE: egui::Vec2 = egui::vec2(120.0, 40.0);

/// True when `rect` overlaps no monitor by at least [`MIN_VISIBLE`].
///
/// An empty monitor list means we couldn't enumerate displays (non-macOS
/// build, or the call came too early) — report "on screen" rather than
/// teleporting a window based on no information.
fn window_is_offscreen(rect: egui::Rect, monitors: &[monitor::MonitorInfo]) -> bool {
    if monitors.is_empty() {
        return false;
    }
    !monitors.iter().any(|m| {
        let overlap = m.frame.intersect(rect);
        overlap.width() >= MIN_VISIBLE.x && overlap.height() >= MIN_VISIBLE.y
    })
}

type WindowGeometry = (f32, f32, f32, f32);

#[derive(Default)]
struct GeometryTracker {
    settled: Option<WindowGeometry>,
    pending: Option<(WindowGeometry, Instant)>,
}

impl GeometryTracker {
    /// Fullscreen can end without a snapshot of the pre-fullscreen frame.
    fn restore_target(&self) -> Option<(egui::Pos2, egui::Vec2)> {
        self.settled
            .map(|(x, y, w, h)| (egui::pos2(x, y), egui::vec2(w, h)))
    }

    /// Delay until the pending move can be written. A nudge followed by
    /// a return to the original position cancels the write entirely.
    fn observe(&mut self, sampled: WindowGeometry, now: Instant) -> Option<Duration> {
        if !geometry_changed(self.settled, sampled) {
            self.pending = None;
            return None;
        }
        if let Some((prev, since)) = self.pending {
            if !geometry_changed(Some(prev), sampled) {
                return Some(GEOMETRY_SETTLE.saturating_sub(now.duration_since(since)));
            }
        }
        self.pending = Some((sampled, now));
        Some(GEOMETRY_SETTLE)
    }

    /// Record the last stable position in memory even if the disk write
    /// fails. Otherwise the same frame keeps retrying every 800 ms. A new
    /// move or an explicit Save can retry with the current coordinates.
    fn take_pending(&mut self, edits: &mut ClientConfig) -> Option<WindowGeometry> {
        let (geom, _) = self.pending.take()?;
        self.settled = Some(geom);
        let (x, y, w, h) = geom;
        edits.set_window_geometry(x, y, w, h);
        Some(geom)
    }

    fn reset_settings(&mut self, edits: &mut ClientConfig) {
        // Reset supersedes an earlier drag. Remember the current frame so
        // the next repaint won't write the discarded coordinates back.
        if let Some((geom, _)) = self.pending.take() {
            self.settled = Some(geom);
        }
        *edits = ClientConfig::default();
    }

    fn flush(
        &mut self,
        edits: &mut ClientConfig,
        save: impl FnOnce(f32, f32, f32, f32) -> std::io::Result<()>,
    ) {
        let Some((x, y, w, h)) = self.take_pending(edits) else {
            return;
        };
        // Auto-save only the coordinates. Never commit unsaved Settings.
        match save(x, y, w, h) {
            Ok(()) => log::debug!("window geometry saved: {w}x{h} at {x},{y}"),
            Err(e) => log::warn!("could not save window geometry: {e}"),
        }
    }
}

/// Ignore sub-pixel jitter when comparing two positions.
fn geometry_changed(previous: Option<WindowGeometry>, sampled: WindowGeometry) -> bool {
    match previous {
        None => true,
        Some(prev) => {
            (prev.0 - sampled.0).abs() > GEOMETRY_EPSILON
                || (prev.1 - sampled.1).abs() > GEOMETRY_EPSILON
                || (prev.2 - sampled.2).abs() > GEOMETRY_EPSILON
                || (prev.3 - sampled.3).abs() > GEOMETRY_EPSILON
        }
    }
}

pub struct WireDeskApp {
    state: ConnectionState,
    /// 1-based reopen attempt number, set from `TransportEvent::Reconnecting`.
    /// Only meaningful while `state == ConnectionState::Reconnecting`.
    reconnect_attempt: u32,
    /// True once a handshake has ever completed in this process — picks
    /// "Connecting…" vs "Reconnecting…" wording (cold start isn't a RE-connect).
    ever_connected: bool,
    capturing: bool,
    fullscreen: bool,
    host_name: String,
    screen_w: u16,
    screen_h: u16,
    clipboard_text: String,
    status_msg: String,
    transport_labels: TransportLabels,
    using_serial: bool,
    events_rx: Option<mpsc::Receiver<TransportEvent>>,
    outgoing_tx: mpsc::Sender<Packet>,
    tap_events_rx: Option<mpsc::Receiver<TapEvent>>,
    tap_handle: Option<TapHandle>,
    mapper: InputMapper,
    seq: u16,
    // Permission state
    permission_granted: bool,
    last_perm_check: Instant,
    // Settings panel state — TOML-backed configuration the user is editing.
    pending_config: ClientConfig,
    config_dirty: bool,
    save_toast: Option<(String, Instant)>,
    // Cached available serial ports for the combo-box; refreshed on demand.
    available_ports: Vec<String>,
    // Cached monitor list for the Settings combo-box. `NSScreen::screens()`
    // is a sync IPC call — refreshing once per second (or on combo focus) is
    // plenty for a UI that's already gated behind an open settings panel,
    // and avoids hammering the call at 60 FPS while the panel just sits open.
    cached_monitors: Vec<monitor::MonitorInfo>,
    /// Whether the current fullscreen is the *native* one (winit-managed)
    /// rather than our borderless imitation. Only the native kind is
    /// reflected in `viewport().fullscreen`, so only it can be tracked
    /// against the OS — see [`decide_fullscreen_sync`].
    fullscreen_is_native: bool,
    /// Whether the window currently sits above every other window. Set
    /// while borderless fullscreen has focus and cleared when it loses
    /// focus, so a background WireDesk never floats over another app's
    /// windows — that is what makes the display it covers reachable again
    /// with Cmd+Tab / Alt+Tab.
    above_menu_bar: bool,
    /// Keep-alive for the Windows tray icon. Dropping it removes the icon
    /// and joins its thread, so parking it in `App` means the icon
    /// disappears when the window closes instead of lingering in the
    /// notification area until the user waves the mouse over it. macOS
    /// keeps using the leak in `main.rs` — an `NSStatusItem` goes away with
    /// the process either way.
    #[cfg(target_os = "windows")]
    status_bar: Option<crate::status_bar::StatusBarHandle>,
    cached_monitors_at: Option<Instant>,
    // Sticky banner shown when an entered fullscreen fell back to "current
    // display" because the saved `preferred_monitor` name doesn't match any
    // live display. Carries its own TTL so it doesn't clobber `status_msg`
    // when a real disconnect message wants the same slot.
    monitor_fallback_msg: Option<(String, Instant)>,
    /// Queued window restore after leaving fullscreen. macOS Spaces
    /// transitions take ~500 ms and a position command sent during one is
    /// dropped, so the move waits out a settle delay and is then **retried
    /// until the window actually lands** — a single fire-and-forget command
    /// is silently lost whenever the transition runs long, and the window
    /// stays on the fullscreen display instead of going back where the user
    /// opened it.
    pending_position_restore: Option<PendingRestore>,
    /// Last time we re-applied the bundle's Dock icon. winit/eframe's
    /// NSApp init can overwrite the icon ~1s after creator runs, so we
    /// re-apply periodically until macOS settles on our icon. Three or
    /// four passes during the first 10 seconds is enough.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    last_dock_icon_apply: Option<Instant>,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    dock_icon_apply_count: u8,
    // Outer position + inner size captured just before entering fullscreen,
    // restored on the way out so the chrome window returns to the display
    // the user opened it on — fullscreen targets `preferred_monitor`, which
    // is usually a *different* screen, and macOS un-fullscreens onto the
    // screen it was on, not the one it came from. Recorded on every entry,
    // including the "fullscreen on current display" fallback: the window
    // still has to come back to its own spot afterwards.
    pre_fullscreen_geometry: Option<(egui::Pos2, egui::Vec2)>,
    /// Set when *we* issue a `Fullscreen` command, so `sync_fullscreen_state`
    /// doesn't mistake the frame or two before winit catches up for the user
    /// having toggled fullscreen behind our back.
    fullscreen_cmd_at: Option<Instant>,
    /// Windowed position and size, in logical points.
    geometry: GeometryTracker,
    /// One-shot guard for the off-screen rescue: it runs once, shortly
    /// after launch, when the restored position may point at a display that
    /// is no longer connected.
    offscreen_check: Option<OffscreenCheck>,
    // Snapshot of `preferred_monitor` taken once at startup. Used by
    // `toggle_fullscreen` so unsaved edits in the Settings panel don't
    // change live runtime behaviour — that contradicts the documented
    // "Save & Restart" contract for port/baud/etc. Stays fixed for the
    // process lifetime; user must restart to pick up a new value.
    runtime_preferred_monitor: Option<String>,
    // Clipboard transfer progress counters. Shared with the clipboard
    // poll thread (outgoing) and the reader thread's IncomingClipboard
    // (incoming). Zero means "no transfer in flight"; non-zero `total`
    // unlocks the "Sending/Receiving image — N/M KB (P%)" status line.
    // Reset to zero on `TransportEvent::Disconnected` so a half-finished
    // transfer doesn't leave the progress display stuck after the link
    // drops.
    outgoing_progress: Arc<AtomicU64>,
    outgoing_total: Arc<AtomicU64>,
    incoming_progress: Arc<AtomicU64>,
    incoming_total: Arc<AtomicU64>,
    /// Task 7d: filename for the in-flight outgoing FORMAT_FILE transfer.
    /// Empty string when idle or when the transfer is text/image — the
    /// status-line falls back to the generic "Sending clipboard" label.
    /// Set by the clipboard poll thread; cleared by
    /// `apply_outgoing_progress_with_label` on DONE (or by Disconnected).
    current_outgoing_label: Arc<std::sync::Mutex<String>>,
    /// Runtime image-clipboard toggles (Settings). Both flags share their
    /// `Arc` with the poll thread (`send_images`) and the reader thread's
    /// `IncomingClipboard` (`receive_images`) — toggling here takes effect on
    /// the next poll tick / next incoming offer, no restart required. Text
    /// clipboard sync is unaffected by either flag.
    send_images: Arc<AtomicBool>,
    receive_images: Arc<AtomicBool>,
    send_text: Arc<AtomicBool>,
    receive_text: Arc<AtomicBool>,
    /// Accept incoming files from Host → Mac. Shared with the reader thread's
    /// `IncomingClipboard.receive_files`; flipping the Settings checkbox
    /// takes effect on the next incoming `ClipOffer{format=FILE}` without a
    /// restart (matches `receive_images` pattern). Task 8 wired through from
    /// `ClientConfig.receive_files` at startup so a `false` in TOML disables
    /// the feature on boot.
    receive_files: Arc<AtomicBool>,
    /// Send files from Mac → Host. **Opt-in (default off).** Shared with the
    /// poll thread; when false the file-URL probe is skipped entirely so a
    /// Cmd+C on a file never leaves the Mac. Flipping the Settings checkbox
    /// takes effect on the next poll tick, no restart.
    send_files: Arc<AtomicBool>,
    /// Karabiner-Elements `left_command ↔ left_option` compensation. Shared
    /// with the keyboard tap thread; flipping the Settings checkbox takes
    /// effect on the next FlagsChanged / KeyDown the tap sees.
    ///
    /// macOS-only in practice: the Windows hook ignores the flag and the
    /// Settings checkbox is hidden there, but the field stays so the value
    /// survives a config round-trip on either platform.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    swap_option_command: Arc<AtomicBool>,
    /// User-pressed Cancel for the outgoing transfer. Shared with the
    /// writer thread, which drops queued ClipOffer/ClipChunk packets while
    /// the flag is set and re-arms it once the stale batch drains.
    outgoing_cancel: Arc<AtomicBool>,
    /// Same shape, for the incoming transfer. The reader thread drops
    /// further chunks of the current offer and resets reassembly state.
    incoming_cancel: Arc<AtomicBool>,
    /// Generic 3-second toast surfaced by `TransportEvent::Toast`. Currently
    /// used by the clipboard poll thread to warn the user when a copied image
    /// exceeds `MAX_IMAGE_BYTES` (Task 7b). Distinct from `save_toast`, which
    /// belongs to the Settings panel — this one is chrome-wide so it shows up
    /// regardless of whether the Settings collapse is open.
    transient_toast: Option<(String, Instant)>,
    /// Channel to the link supervisor: a `()` here asks it to reopen the
    /// transport. Sent once per disconnect episode (the supervisor drains
    /// duplicates after a successful reconnect). `None` only in unit tests
    /// that construct the app without a supervisor.
    reconnect_request_tx: Option<mpsc::Sender<()>>,
    #[cfg(target_os = "macos")]
    browser_service: Option<wiredesk_browser_cli::Service>,
    #[cfg(target_os = "macos")]
    desktop_view: Option<crate::desktop_view::DesktopView>,
    #[cfg(target_os = "macos")]
    desktop_fullscreen: bool,
    #[cfg(target_os = "macos")]
    desktop_capture_pending: bool,
    #[cfg(target_os = "macos")]
    browser_error: Option<String>,
    #[cfg(target_os = "macos")]
    browser_clipboard_state: Option<crate::clipboard::ClipboardState>,
}

// ---- UI palette / sizing constants ---------------------------------------
// Names for the values that appear in more than one place or carry
// non-obvious meaning. Single-use sizes stay inline at the call site.

/// Warning-orange — used by the permission-restart hint and the per-monitor
/// fullscreen-fallback banner. Same hue both times so the user perceives
/// "warning" as a single visual signal across screens.
const COLOR_WARNING: egui::Color32 = egui::Color32::from_rgb(220, 140, 60);

/// Capture / "release input" red — used as the capture-banner tint and the
/// `Release Input` button fill, so the visual cue follows the user from the
/// chrome panel into the capture/fullscreen banner.
const COLOR_CAPTURE_RED: egui::Color32 = egui::Color32::from_rgb(180, 60, 60);

/// Idle "Capture Input" button blue — paired with `COLOR_CAPTURE_RED` as a
/// state cue (blue idle → red capturing).
const COLOR_CAPTURE_BLUE: egui::Color32 = egui::Color32::from_rgb(60, 110, 180);

/// Capture banner font size — large enough to read across the room while
/// the user is interacting with the Host monitor, not the Mac.
const BANNER_FONT_SIZE: f32 = 20.0;

/// Connection-state glyph (●) size in the chrome status row. Larger than
/// egui's default so it visually matches the Win-side ImageFrame indicator.
const STATUS_GLYPH_SIZE: f32 = 18.0;

/// Heading icon (top-left WireDesk logo) edge length in the chrome panel.
const HEADING_ICON_SIZE: f32 = 28.0;

/// Minimum size of the primary capture toggle button, in egui points.
const CAPTURE_BTN_MIN_SIZE: egui::Vec2 = egui::vec2(200.0, 32.0);

/// Numbered-step glyph size on the Accessibility permission screen.
const STEP_NUMBER_SIZE: f32 = 20.0;

/// Pick the action prefix for the outgoing status-line based on whether
/// a filename has been stashed by the poll thread (Task 7d: FORMAT_FILE
/// branch sets it; text/image leave it empty).
///
/// Returns either the generic `"Sending clipboard"` or a file-specific
/// `"Sending file 'X.pdf'"`. The filename is rendered verbatim without
/// truncation — a giant base64 blob for a name would look ugly but is not
/// a security concern (we already sanitize the basename before write on
/// the receive side).
pub fn outgoing_action_label(label: &str) -> String {
    if label.is_empty() {
        "Sending clipboard".to_string()
    } else {
        format!("Sending file '{label}'")
    }
}

/// Render a clipboard-transfer progress fragment for the chrome status row.
///
/// Returns `None` when there's no active transfer (`total == 0`) so the
/// caller can skip rendering altogether — this is the common case once the
/// poll thread has zeroed counters after a finished send. When a transfer is
/// in flight, returns a string like `"Sending clipboard — 340/780 KB (43%)"` so
/// the user can see that something is moving across the wire.
///
/// `current` is clamped to `total` so a brief race (writer thread atomically
/// adding before total wraps in tests) never produces "1100%".
///
/// Codex iter3 E5: unit selection — sub-KB transfers (short Cmd+C of a few
/// dozen chars) used to render as "0/0 KB" because of integer division. Now
/// we switch to raw bytes when `total < 1024`, and KB otherwise.
pub fn format_progress(action: &str, current: u64, total: u64) -> Option<String> {
    if total == 0 {
        return None;
    }
    let cur = current.min(total);
    let pct = (cur * 100) / total;
    if total < 1024 {
        Some(format!("{action} — {cur}/{total} B ({pct}%)"))
    } else {
        let cur_kb = cur / 1024;
        let tot_kb = total / 1024;
        Some(format!("{action} — {cur_kb}/{tot_kb} KB ({pct}%)"))
    }
}

/// Stop labels in a Host-picture overlay from being selectable.
///
/// `Area::interactable(false)` is not enough, and `capture_progress_overlay`
/// does not even set it: that flag only softens the *area's* own sense and
/// makes `Areas::layer_id_at` skip the layer. Widget hit-testing
/// (`hit_test` in `Context::begin_pass`) walks every layer that registered
/// widgets, and `Area::content_ui` builds an ordinary `Ui` — only the
/// separate `enabled` flag disables one. So each `ui.label` still takes
/// `Sense::click_and_drag()` while `style.interaction.selectable_labels` is
/// on, which is the egui default, and a drag over the Host picture paints a
/// blue text selection instead of reaching the Host. Reported live
/// 2026-09-12. With selection off a `Label` falls back to `Sense::hover()`.
///
/// Buttons are unaffected — this is why the Cancel button in the progress
/// overlay keeps working.
fn disable_label_selection(ui: &mut egui::Ui) {
    ui.style_mut().interaction.selectable_labels = false;
}

/// Render a progress bar with an inline Cancel button on its right.
/// Clicking the button flips `cancel_flag` to true; the writer/reader
/// thread observes the flag and drops the in-flight clipboard packets,
/// then re-arms the flag itself once the stale batch is drained. The
/// caller decides whether the bar should appear at all (None ratio →
/// no row); we only render once we know there's something to show.
fn render_progress_row(
    ui: &mut egui::Ui,
    ratio: f32,
    text: &str,
    cancel_flag: &Arc<AtomicBool>,
    progress_atomic: &Arc<AtomicU64>,
    total_atomic: &Arc<AtomicU64>,
    // For the outgoing row only: the filename label slot. On cancel the
    // writer drops queued chunks without ever running the DONE path that
    // normally clears the label, so the next text/image transfer would
    // render as "Sending file 'old-name'" until it completes. Clearing it
    // here keeps the status-line honest (Codex review). `None` for the
    // incoming row (it has no filename label).
    cancel_label: Option<&Arc<std::sync::Mutex<String>>>,
) {
    ui.horizontal(|ui| {
        let bar_width = ui.available_width() - 70.0;
        ui.add_sized(
            [bar_width.max(120.0), 18.0],
            egui::ProgressBar::new(ratio).text(text),
        );
        if ui
            .small_button("✕ Cancel")
            .on_hover_text("Abort this transfer")
            .clicked()
        {
            cancel_flag.store(true, Ordering::Release);
            progress_atomic.store(0, Ordering::Relaxed);
            total_atomic.store(0, Ordering::Relaxed);
            if let Some(label) = cancel_label {
                if let Ok(mut g) = label.lock() {
                    g.clear();
                }
            }
        }
    });
}

/// Compute fill ratio for a clipboard progress bar.
///
/// Returns `Some(ratio)` in 0.0..=1.0 when a transfer is active (`total > 0`),
/// or `None` when idle. Overshoot is clamped to 1.0.
pub fn progress_ratio(current: u64, total: u64) -> Option<f32> {
    if total == 0 {
        return None;
    }
    let cur = current.min(total);
    Some(cur as f32 / total as f32)
}

/// Static list of macOS Accessibility-permission setup steps shown on the
/// permission screen. Pure helper so the texts can be unit-tested
/// independently of any UI rendering — a copy-paste typo in step 1 (the
/// one with "System Settings") would otherwise only surface during a live
/// run on macOS.
pub fn permission_steps() -> &'static [&'static str] {
    &[
        "Open System Settings → Privacy & Security → Accessibility.",
        "Click \"+\" and add the wiredesk-client binary.",
        "Toggle the switch ON for wiredesk-client.",
        "Restart WireDesk — required: the tap thread is created at startup.",
    ]
}

impl WireDeskApp {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        initial_config: ClientConfig,
        events_rx: mpsc::Receiver<TransportEvent>,
        outgoing_tx: mpsc::Sender<Packet>,
        tap_events_rx: mpsc::Receiver<TapEvent>,
        tap_handle: TapHandle,
        outgoing_progress: Arc<AtomicU64>,
        outgoing_total: Arc<AtomicU64>,
        incoming_progress: Arc<AtomicU64>,
        incoming_total: Arc<AtomicU64>,
        send_images: Arc<AtomicBool>,
        receive_images: Arc<AtomicBool>,
        send_text: Arc<AtomicBool>,
        receive_text: Arc<AtomicBool>,
        receive_files: Arc<AtomicBool>,
        send_files: Arc<AtomicBool>,
        swap_option_command: Arc<AtomicBool>,
        outgoing_cancel: Arc<AtomicBool>,
        incoming_cancel: Arc<AtomicBool>,
        current_outgoing_label: Arc<std::sync::Mutex<String>>,
    ) -> Self {
        let transport_labels = TransportLabels::new(&initial_config);
        let runtime_preferred_monitor = initial_config.preferred_monitor.clone();
        let initial_w = initial_config.width;
        let initial_h = initial_config.height;
        Self {
            state: ConnectionState::Disconnected,
            reconnect_attempt: 0,
            ever_connected: false,
            capturing: false,
            fullscreen: false,
            host_name: String::new(),
            screen_w: initial_w,
            screen_h: initial_h,
            clipboard_text: String::new(),
            status_msg: "ready".into(),
            transport_labels,
            using_serial: false,
            events_rx: Some(events_rx),
            outgoing_tx,
            tap_events_rx: Some(tap_events_rx),
            tap_handle: Some(tap_handle),
            mapper: InputMapper::new(initial_w, initial_h),
            seq: 0,
            permission_granted: keyboard_tap::is_permission_granted(),
            last_perm_check: Instant::now(),
            pending_config: initial_config,
            config_dirty: false,
            save_toast: None,
            available_ports: Vec::new(),
            cached_monitors: Vec::new(),
            cached_monitors_at: None,
            fullscreen_is_native: false,
            above_menu_bar: false,
            #[cfg(target_os = "windows")]
            status_bar: None,
            monitor_fallback_msg: None,
            pre_fullscreen_geometry: None,
            fullscreen_cmd_at: None,
            geometry: GeometryTracker::default(),
            offscreen_check: Some(OffscreenCheck::Armed(Instant::now())),
            pending_position_restore: None,
            last_dock_icon_apply: None,
            dock_icon_apply_count: 0,
            runtime_preferred_monitor,
            outgoing_progress,
            outgoing_total,
            incoming_progress,
            incoming_total,
            current_outgoing_label,
            send_images,
            receive_images,
            send_text,
            receive_text,
            receive_files,
            send_files,
            swap_option_command,
            outgoing_cancel,
            incoming_cancel,
            transient_toast: None,
            reconnect_request_tx: None,
            #[cfg(target_os = "macos")]
            browser_service: None,
            #[cfg(target_os = "macos")]
            desktop_view: None,
            #[cfg(target_os = "macos")]
            desktop_fullscreen: false,
            #[cfg(target_os = "macos")]
            desktop_capture_pending: false,
            #[cfg(target_os = "macos")]
            browser_error: None,
            #[cfg(target_os = "macos")]
            browser_clipboard_state: None,
        }
    }

    /// Wire the supervisor's reconnect-request channel into the app. Called
    /// once from `main` after the supervisor is spawned. Kept off `new()` to
    /// avoid growing its already-long signature and so unit tests can build
    /// the app without a live supervisor.
    pub fn set_reconnect_request_tx(&mut self, tx: mpsc::Sender<()>) {
        self.reconnect_request_tx = Some(tx);
    }

    #[cfg(target_os = "macos")]
    pub fn set_browser_service(
        &mut self,
        result: std::io::Result<wiredesk_browser_cli::Service>,
        clipboard_state: crate::clipboard::ClipboardState,
    ) {
        self.browser_clipboard_state = Some(clipboard_state);
        match result {
            Ok(service) => { self.desktop_view = Some(crate::desktop_view::DesktopView::new(service.desktop_client())); self.browser_service = Some(service); },
            Err(e) => self.browser_error = Some(format!("Браузерный доступ не запущен: {e}. Если работает отдельный wd-browser, закройте его и перезапустите WireDesk.")),
        }
    }

    /// Seed the geometry tracker with the rectangle `main()` handed to
    /// winit. Without it the first frame's sample differs from `None` and
    /// we'd rewrite a byte-identical config on every launch.
    pub fn set_restored_geometry(&mut self, geometry: Option<(f32, f32, f32, f32)>) {
        self.geometry.settled = geometry;
    }

    fn refresh_available_ports(&mut self) {
        if let Ok(ports) = serialport::available_ports() {
            self.available_ports = ports
                .into_iter()
                .map(|p| p.port_name)
                .filter(|name| visible_serial_port(name, cfg!(windows)))
                .collect();
        }
    }

    /// Refresh the cached monitor list if the cache is stale (older than
    /// `MONITOR_CACHE_TTL`) or empty. `NSScreen::screens()` walks an Obj-C
    /// array, so calling it 60×/s while the settings panel is open is wasteful;
    /// 1 Hz is plenty for a list that only changes when displays are
    /// hot-plugged.
    fn refresh_monitors_if_stale(&mut self) {
        const MONITOR_CACHE_TTL: Duration = Duration::from_secs(1);
        let stale = self
            .cached_monitors_at
            .map(|t| t.elapsed() >= MONITOR_CACHE_TTL)
            .unwrap_or(true);
        if stale {
            self.cached_monitors = monitor::list_monitors();
            self.cached_monitors_at = Some(Instant::now());
        }
    }

    /// Render the editable settings block — only shown in chrome mode.
    /// Mutating any field flips `config_dirty`; Save persists to TOML and
    /// flashes a 3-second toast. Changes don't affect the running session
    /// until the user restarts the binary (per Save+Restart design).
    fn render_settings_panel(&mut self, ui: &mut egui::Ui) {
        let mut dirty = false;
        let mut want_save = false;
        let mut want_save_and_restart = false;
        let mut want_reset = false;
        let mut want_refresh_ports = false;
        let available_ports = self.available_ports.clone();
        // Refresh cached monitors at most once a second — `NSScreen::screens()`
        // is a sync IPC call, no point re-querying it 60×/s while the panel
        // sits open (or at all unless something has changed).
        self.refresh_monitors_if_stale();
        let monitors = self.cached_monitors.clone();

        ui.collapsing("Settings", |ui| {
            let cfg = &mut self.pending_config;

            // ---- Connection group ----
            ui.group(|ui| {
                ui.label(egui::RichText::new("Connection").strong());

                // Transport selector — USB-Serial null-modem, Bluetooth LE
                // Central or Bluetooth Classic (RFCOMM). Changes take effect
                // after Save+Restart (no live transport switch — Save+Restart
                // pattern, matches the rest of the panel).
                ui.horizontal(|ui| {
                    ui.label("Transport:");
                    let choices = transport_choices(cfg!(windows));
                    egui::ComboBox::from_id_salt("settings_transport")
                        .selected_text(choices.iter().find(|(key, _)| *key == cfg.transport)
                            .map_or("USB-Serial", |(_, label)| *label))
                        .show_ui(ui, |ui| {
                            for &(key, label) in choices {
                                if ui.selectable_label(cfg.transport == key, label).clicked() {
                                    cfg.transport = key.to_owned();
                                    dirty = true;
                                }
                            }
                        });
                });

                if cfg.transport == "rfcomm" {
                    // Bluetooth Classic — host address (empty = any paired
                    // computer that publishes the WireDesk service) and the
                    // RFCOMM channel (0 = look it up over SDP). service_uuid
                    // and keepalive stay in the settings file.
                    ui.horizontal(|ui| {
                        ui.label("Host address:");
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut cfg.rfcomm.peer_address)
                                    .desired_width(220.0)
                                    .hint_text("empty = any paired computer"),
                            )
                            .changed()
                        {
                            dirty = true;
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("Channel (same on both, 0 = SDP):");
                        let mut ch_str = cfg.rfcomm.channel.to_string();
                        if ui
                            .add(egui::TextEdit::singleline(&mut ch_str).desired_width(60.0))
                            .changed()
                        {
                            if let Ok(v) = ch_str.parse::<u8>() {
                                if v <= 30 {
                                    cfg.rfcomm.channel = v;
                                    dirty = true;
                                }
                            }
                        }
                    });
                    ui.label(
                        egui::RichText::new(
                            if cfg!(windows) {
                                "Pair both PCs in Bluetooth settings. Choose Bluetooth Classic on the host and use the same channel on both PCs."
                            } else {
                                "Pair Mac↔Win11 once via System Settings → Bluetooth, and run the host with transport = \"rfcomm\". ~120 KB/s, ~10 ms round-trip. Channel 0 would ask the host SDP server for the number, which macOS cannot read, so keep the fixed default."
                            },
                        )
                        .small()
                        .color(egui::Color32::GRAY),
                    );
                } else if cfg.transport == "bluetooth" {
                    // Bluetooth LE — minimal UX: show peer name and
                    // connect timeout. service_uuid stays in config.toml
                    // for advanced setups (very rarely needs editing).
                    ui.horizontal(|ui| {
                        ui.label("Peer name:");
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut cfg.bluetooth.peer_name)
                                    .desired_width(220.0)
                                    .hint_text("WireDeskHost"),
                            )
                            .changed()
                        {
                            dirty = true;
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("Connect timeout (s):");
                        let mut t_str = cfg.bluetooth.connect_timeout_secs.to_string();
                        if ui
                            .add(egui::TextEdit::singleline(&mut t_str).desired_width(60.0))
                            .changed()
                        {
                            if let Ok(v) = t_str.parse::<u32>() {
                                cfg.bluetooth.connect_timeout_secs = v;
                                dirty = true;
                            }
                        }
                    });
                    ui.label(
                        egui::RichText::new(
                            "Pair Mac↔Win11 once via System Settings → Bluetooth before \
                             switching transport. Service UUID and MTU are advanced — \
                             edit in config.toml if needed.",
                        )
                        .small()
                        .color(egui::Color32::GRAY),
                    );
                } else {
                    // USB-Serial — port + baud as before.
                    ui.horizontal(|ui| {
                        ui.label("Port:");
                        let combo = egui::ComboBox::from_id_salt("settings_port")
                            .selected_text(cfg.port.clone())
                            .show_ui(ui, |ui| {
                                for p in &available_ports {
                                    if ui.selectable_value(&mut cfg.port, p.clone(), p).changed() {
                                        dirty = true;
                                    }
                                }
                            });
                        if combo.response.clicked() {
                            want_refresh_ports = true;
                        }
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut cfg.port)
                                    .desired_width(220.0)
                                    .hint_text(crate::config::DEFAULT_PORT),
                            )
                            .changed()
                        {
                            dirty = true;
                        }
                    });

                    ui.horizontal(|ui| {
                        ui.label("Baud:");
                        let mut baud_str = cfg.baud.to_string();
                        if ui
                            .add(egui::TextEdit::singleline(&mut baud_str).desired_width(120.0))
                            .changed()
                        {
                            if let Ok(v) = baud_str.parse::<u32>() {
                                cfg.baud = v;
                                dirty = true;
                            }
                        }
                    });
                }
            });

            // ---- Display group ----
            ui.group(|ui| {
                ui.label(egui::RichText::new("Display").strong());
                ui.horizontal(|ui| {
                    ui.label("Host screen:");
                    let mut w_str = cfg.width.to_string();
                    let mut h_str = cfg.height.to_string();
                    if ui
                        .add(egui::TextEdit::singleline(&mut w_str).desired_width(80.0))
                        .changed()
                    {
                        if let Ok(v) = w_str.parse::<u16>() {
                            cfg.width = v;
                            dirty = true;
                        }
                    }
                    ui.label("×");
                    if ui
                        .add(egui::TextEdit::singleline(&mut h_str).desired_width(80.0))
                        .changed()
                    {
                        if let Ok(v) = h_str.parse::<u16>() {
                            cfg.height = v;
                            dirty = true;
                        }
                    }
                });

                // Fullscreen target monitor. The ComboBox **displays** the
                // user-friendly `monitor_label(m)` ("Studio Display
                // (5120×2880)") while the **saved value** is the unique
                // `monitor_identity(m)` ("Studio Display (5120×2880 @ 0,0)").
                // Splitting display from storage lets two physically
                // identical displays — same name, same resolution — coexist
                // in a dual-monitor setup without one shadowing the other on
                // restart (origin disambiguates them, and NSScreen never
                // lets two displays overlap). Default `None` keeps the
                // legacy "fullscreen on whichever display the window sits
                // on" behaviour. Identity also survives reboot / dock /
                // hot-plug as long as the same physical layout returns.
                ui.horizontal(|ui| {
                    ui.label("Fullscreen monitor:");
                    let selected_text = match cfg.preferred_monitor.as_deref() {
                        None => "(active monitor — default)".to_string(),
                        Some(saved) => {
                            match monitors
                                .iter()
                                .find(|m| monitor::monitor_identity(m) == saved)
                            {
                                Some(m) => format!(
                                    "Display {} — {}",
                                    m.index + 1,
                                    monitor::monitor_label(m),
                                ),
                                // Saved identity doesn't match any live
                                // display (unplugged, renamed, resolution
                                // changed, or moved to a different physical
                                // position since last save). Show the saved
                                // identity with an "(unavailable)" hint so
                                // the user knows something stale is selected.
                                None => format!("{saved} (unavailable)"),
                            }
                        }
                    };
                    egui::ComboBox::from_id_salt("settings_preferred_monitor")
                        .selected_text(selected_text)
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_value(
                                    &mut cfg.preferred_monitor,
                                    None,
                                    "(active monitor — default)",
                                )
                                .changed()
                            {
                                dirty = true;
                            }
                            for m in &monitors {
                                // Friendly text for the dropdown row …
                                let display_text = format!(
                                    "Display {} — {}",
                                    m.index + 1,
                                    monitor::monitor_label(m),
                                );
                                // … but persist the unique identity so
                                // identical displays don't collide.
                                let identity = monitor::monitor_identity(m);
                                if ui
                                    .selectable_value(
                                        &mut cfg.preferred_monitor,
                                        Some(identity),
                                        display_text,
                                    )
                                    .changed()
                                {
                                    dirty = true;
                                }
                            }
                        });
                });
            });

            // ---- Clipboard group ----
            // Each direction takes effect immediately. Save persists the
            // values for the next launch.
            ui.group(|ui| {
                ui.label(egui::RichText::new("Clipboard").strong());
                let mut send_imgs = cfg.send_images;
                if ui
                    .checkbox(&mut send_imgs, "Send images to host")
                    .changed()
                {
                    cfg.send_images = send_imgs;
                    self.send_images.store(send_imgs, Ordering::Relaxed);
                    dirty = true;
                }
                let mut recv_imgs = cfg.receive_images;
                if ui
                    .checkbox(&mut recv_imgs, "Receive images from host")
                    .changed()
                {
                    cfg.receive_images = recv_imgs;
                    self.receive_images.store(recv_imgs, Ordering::Relaxed);
                    dirty = true;
                }
                // Task 8: "Receive files (Host → Mac)" — when off, incoming
                // `ClipOffer{format=FILE}` is declined on receipt (mirrors
                // receive_images shape). Lives in this Clipboard group so
                // the user can disable just the file channel without
                // touching text/image.
                let mut recv_files = cfg.receive_files;
                if ui
                    .checkbox(&mut recv_files, "Receive files from host")
                    .changed()
                {
                    cfg.receive_files = recv_files;
                    self.receive_files.store(recv_files, Ordering::Relaxed);
                    dirty = true;
                }
                // "Send files (Mac → Host)" — opt-in (default off). When off,
                // the poll thread skips the file-URL probe so a Cmd+C on a
                // file never leaves the Mac. Separate from text/image send so
                // the user can keep files local while still syncing text.
                let mut send_files = cfg.send_files;
                if ui
                    .checkbox(&mut send_files, "Send files to host")
                    .changed()
                {
                    cfg.send_files = send_files;
                    self.send_files.store(send_files, Ordering::Relaxed);
                    dirty = true;
                }
                let mut send_txt = cfg.send_text;
                if ui
                    .checkbox(&mut send_txt, "Send text to host")
                    .changed()
                {
                    cfg.send_text = send_txt;
                    self.send_text.store(send_txt, Ordering::Relaxed);
                    dirty = true;
                }
                let mut recv_txt = cfg.receive_text;
                if ui
                    .checkbox(&mut recv_txt, "Receive text from host")
                    .changed()
                {
                    cfg.receive_text = recv_txt;
                    self.receive_text.store(recv_txt, Ordering::Relaxed);
                    dirty = true;
                }
                ui.label(
                    egui::RichText::new(
                        "Toggle individual directions per content type. \
                         Useful when an app like Whispr Flow keeps writing \
                         transcribed text into the clipboard.",
                    )
                    .small()
                    .color(egui::Color32::GRAY),
                );
            });

            // ---- Browser group ----
            #[cfg(target_os = "macos")]
            ui.group(|ui| {
                ui.label(egui::RichText::new("Браузер через Windows").strong());
                ui.monospace(self.browser_service.as_ref().map_or(wiredesk_browser_cli::VIEWER_URL_WITH_PORT, |service| service.viewer_url()));
                if let Some(service) = &self.browser_service {
                    ui.label(service.status());
                    ui.horizontal(|ui| {
                        if ui.button("Открыть браузер").clicked() {
                            ui.ctx().open_url(egui::OpenUrl::new_tab(service.access_url()));
                        }
                        if ui.button("Скопировать ссылку").on_hover_text("Ссылка содержит ключ доступа. Не передавайте её другим людям.").clicked() {
                            let message = match crate::clipboard::locked_copy_local_text(service.access_url(), self.browser_clipboard_state.as_ref().unwrap()) {
                                Ok(()) => "Ссылка скопирована".to_owned(),
                                Err(e) => format!("Не удалось скопировать ссылку: {e}"),
                            };
                            self.save_toast = Some((message, Instant::now()));
                        }
                    });
                } else if let Some(error) = &self.browser_error {
                    ui.label(error);
                }
            });

            // ---- System group ----
            ui.group(|ui| {
                ui.label(egui::RichText::new("System").strong());
                ui.horizontal(|ui| {
                    ui.label("Client name:");
                    if ui
                        .add(egui::TextEdit::singleline(&mut cfg.client_name).desired_width(220.0))
                        .changed()
                    {
                        dirty = true;
                    }
                });
                // Karabiner-Elements is a macOS tool; on Windows nothing
                // remaps modifiers below the OS, so the toggle would be a
                // switch that does nothing.
                #[cfg(target_os = "macos")]
                {
                    let mut swap_oc = cfg.swap_option_command;
                    if ui
                        .checkbox(
                            &mut swap_oc,
                            "Swap ⌥/⌘ on Host (Karabiner-Elements compensation)",
                        )
                        .changed()
                    {
                        cfg.swap_option_command = swap_oc;
                        self.swap_option_command.store(swap_oc, Ordering::Relaxed);
                        dirty = true;
                    }
                    ui.label(
                        egui::RichText::new(
                            "Enable if you remap left_command ↔ left_option in \
                         Karabiner-Elements so the same physical keyboard \
                         works on macOS and Windows. Without this WireDesk \
                         forwards Cmd+V as Alt+V to Host. Cmd+Esc / Cmd+Enter \
                         keep firing on the same physical key you press today.",
                        )
                        .small()
                        .color(egui::Color32::GRAY),
                    );
                }
            });

            ui.horizontal(|ui| {
                let save_enabled = self.config_dirty || dirty;
                if ui
                    .add_enabled(save_enabled, egui::Button::new("Save && Restart"))
                    .clicked()
                {
                    want_save_and_restart = true;
                }
                if ui
                    .add_enabled(save_enabled, egui::Button::new("Save"))
                    .clicked()
                {
                    want_save = true;
                }
                if ui.button("Reset to defaults").clicked() {
                    want_reset = true;
                }
            });

            if let Some((msg, when)) = &self.save_toast {
                if when.elapsed() < Duration::from_secs(3) {
                    ui.colored_label(egui::Color32::LIGHT_GREEN, msg);
                }
            }
        });

        if dirty {
            self.config_dirty = true;
        }
        if want_refresh_ports {
            self.refresh_available_ports();
        }
        if want_reset {
            self.geometry.reset_settings(&mut self.pending_config);
            self.config_dirty = true;
        }
        if want_save || want_save_and_restart {
            // Restart exits the process before on_exit can flush a move.
            self.geometry.take_pending(&mut self.pending_config);
            match self.pending_config.save() {
                Ok(()) => {
                    self.config_dirty = false;
                    if want_save_and_restart {
                        crate::restart::restart_app();
                    }
                    self.save_toast = Some((
                        "Saved. Restart WireDesk to apply.".to_string(),
                        Instant::now(),
                    ));
                }
                Err(e) => {
                    self.save_toast = Some((format!("Save failed: {e}"), Instant::now()));
                }
            }
        }
    }

    fn next_seq(&mut self) -> u16 {
        let s = self.seq;
        self.seq = self.seq.wrapping_add(1);
        s
    }

    /// Send a sequence of key packets through the outgoing channel (used for special combos).
    fn send_key_sequence(&mut self, keys: &[(u16, u8, bool)]) {
        for &(scancode, modifiers, pressed) in keys {
            let seq = self.next_seq();
            let msg = if pressed {
                Message::KeyDown {
                    scancode,
                    modifiers,
                }
            } else {
                Message::KeyUp {
                    scancode,
                    modifiers,
                }
            };
            let _ = self.outgoing_tx.send(Packet::new(msg, seq));
        }
    }

    #[cfg(target_os = "macos")]
    fn toggle_desktop_fullscreen(&mut self, ctx: &egui::Context) {
        if self.desktop_fullscreen {
            self.stop_desktop_fullscreen();
            if self.fullscreen {
                self.toggle_fullscreen(ctx);
            }
            if self.capturing {
                self.toggle_capture();
            }
            return;
        }
        let Some(view) = &mut self.desktop_view else {
            return;
        };
        view.start();
        self.desktop_fullscreen = true;
        if !self.fullscreen {
            self.toggle_fullscreen(ctx);
        }
        // Wait for the first visible frame before sending input to Windows.
        if self.capturing {
            self.toggle_capture();
        }
        self.desktop_capture_pending = true;
    }

    #[cfg(target_os = "macos")]
    fn stop_desktop_fullscreen(&mut self) {
        self.desktop_fullscreen = false;
        self.desktop_capture_pending = false;
        if let Some(view) = &mut self.desktop_view {
            view.enabled = false;
        }
    }

    #[cfg(target_os = "macos")]
    fn reconcile_desktop_capture(&mut self, frame_ready: bool) {
        if frame_ready
            && self.desktop_capture_pending
            && self.permission_granted
            && self.state == ConnectionState::Connected
            && self.desktop_fullscreen
            && self.fullscreen
        {
            if !self.capturing {
                self.toggle_capture();
            }
            self.desktop_capture_pending = false;
        } else if !frame_ready && self.capturing {
            self.toggle_capture();
        }
    }

    fn toggle_capture(&mut self) {
        #[cfg(target_os = "macos")]
        {
            self.desktop_capture_pending = false;
        }
        self.capturing = !self.capturing;
        if self.capturing {
            self.status_msg = format!("input captured ({HOTKEY_MODIFIER}+Esc to release)");
        } else {
            self.status_msg = "input released".into();
        }
        // Actual tap activation is driven by sync_tap_to_focus() in update()
        // — that way clicking away to another Mac app pauses the tap so Mac
        // shortcuts (Cmd+V to paste etc.) work on the Mac side.
    }

    /// Reconcile the tap's active state with the current intent
    /// (`capturing` flag) AND window focus. Tap intercepts only when both
    /// are true; losing focus pauses the tap so Mac apps work normally
    /// without disturbing the user's `capturing` intent.
    /// Keep the window level in step with focus while in borderless
    /// fullscreen.
    ///
    /// Above the menu bar only while focused. Unfocused, the window drops to
    /// the normal level so it stops floating over everything else: without
    /// this, a fullscreen WireDesk on the second display buries whatever was
    /// already there with no way back to it. Native fullscreen used to give
    /// its own Space for that; borderless has none, so ordinary window
    /// ordering has to do the job.
    fn sync_fullscreen_level(&mut self, ctx: &egui::Context) {
        let focused = ctx.input(|i| i.viewport().focused).unwrap_or(true);
        let want = wants_above_menu_bar(self.fullscreen, self.fullscreen_is_native, focused);
        if want == self.above_menu_bar {
            return;
        }
        self.set_window_above(ctx, want);
    }

    /// Put the window above everything else, or back at the ordinary level.
    ///
    /// macOS goes through AppKit directly (`NSWindow.setLevel`) because the
    /// alternative — `setPresentationOptions(HideMenuBar | HideDock)` — is
    /// application-wide and takes the Dock off *every* display, not just the
    /// one we cover. Windows has no such trap, so winit's own command does.
    fn set_window_above(&mut self, ctx: &egui::Context, above: bool) {
        self.above_menu_bar = above;
        mac_window::set_above_menu_bar(above);
        #[cfg(target_os = "windows")]
        ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(if above {
            egui::viewport::WindowLevel::AlwaysOnTop
        } else {
            egui::viewport::WindowLevel::Normal
        }));
        #[cfg(not(target_os = "windows"))]
        let _ = ctx;
    }

    fn sync_tap_to_focus(&mut self, ctx: &egui::Context) {
        let focused = ctx.input(|i| i.viewport().focused).unwrap_or(true);
        let Some(h) = self.tap_handle.as_ref() else {
            return;
        };
        // Three states:
        // - focused && capturing → ACTIVE: tap intercepts every key, forwards
        //   to Host. Cmd+Esc inside emits ReleaseCapture; Cmd+Enter emits
        //   ToggleFullscreen.
        // - focused && !capturing → PASSIVE: tap watches Cmd+Esc / Cmd+Enter
        //   only. Cmd+Esc emits EngageCapture; Cmd+Enter emits
        //   ToggleFullscreen. Other keys pass through to macOS.
        // - !focused → IDLE: tap doesn't intercept anything. Mac shortcuts
        //   work normally regardless of capture state.
        match (focused, self.capturing) {
            (true, true) => h.enable(),
            (true, false) => h.enable_passive(),
            (false, _) => h.disable(),
        }
    }

    /// Toggle fullscreen with optional per-monitor targeting.
    ///
    /// On entering fullscreen: if `runtime_preferred_monitor` resolves to a
    /// valid `MonitorInfo`, save the current outer position, move the
    /// window onto that monitor's origin, then request `Fullscreen(true)` —
    /// egui-on-macOS treats fullscreen as "expand to the screen this window
    /// is currently on", so the move-then-fullscreen sequence is what
    /// targets a specific display. If `runtime_preferred_monitor` is None
    /// or its name no longer matches any live display, fall back to
    /// "fullscreen on current display" without moving and surface the
    /// fallback via a dedicated TTL'd banner (`monitor_fallback_msg`) so
    /// it doesn't clobber real disconnect reasons in `status_msg`.
    ///
    /// **Reads `runtime_preferred_monitor`, NOT `pending_config`.** Unsaved
    /// edits in the Settings panel must not change live runtime behaviour
    /// — that contradicts the documented "Save & Restart" contract used
    /// by every other Settings field (port, baud, etc.).
    ///
    /// **Known limitation (egui 0.31 + AppKit):** `OuterPosition` is processed
    /// asynchronously on macOS — there's a chance `Fullscreen(true)` fires
    /// before AppKit has actually moved the window, so on rare races the
    /// fullscreen lands on the original display. The two viewport commands
    /// arrive in order and AppKit usually flushes the move before the
    /// fullscreen transition; if this becomes a real problem we'd need a
    /// state machine that waits for the next `update()` after the move
    /// before issuing fullscreen.
    ///
    /// On exiting fullscreen: send `Fullscreen(false)`, then restore the
    /// saved outer position via `OuterPosition` (and clear it via `take()`).
    /// If no position was saved, leave the window where the OS placed it.
    fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        self.fullscreen = !self.fullscreen;
        self.fullscreen_cmd_at = Some(Instant::now());
        if self.fullscreen {
            // Record where we are *before* anything moves. Unconditional:
            // the old code only did this on the `Some(m)` branch, so any
            // fullscreen that fell back to "current display" came back with
            // nothing to restore and the window stayed wherever macOS left it.
            self.remember_pre_fullscreen_geometry(ctx);
            let monitors = monitor::list_monitors();
            let preferred = self.runtime_preferred_monitor.as_deref();
            let target = monitor::resolve_target_monitor(preferred, &monitors);
            match target {
                Some(m) => {
                    self.enter_borderless_fullscreen(ctx, m.frame.min, m.frame.size());
                }
                None => {
                    // runtime_preferred_monitor was Some(name) but no live
                    // display matches (unplugged or renamed) — surface the
                    // fallback via a dedicated TTL banner instead of
                    // overwriting status_msg, which is what disconnect
                    // reasons (e.g. "disconnected: serial: device busy")
                    // use as their home. Without a separate slot a
                    // fullscreen attempt while disconnected would erase
                    // the real reason.
                    if preferred.is_some() {
                        self.monitor_fallback_msg = Some((
                            "Selected monitor unavailable; fullscreen on current display"
                                .to_string(),
                            Instant::now(),
                        ));
                    }
                    // No resolvable monitor: cover whichever display currently
                    // holds the window, falling back to the primary.
                    let here = self
                        .pre_fullscreen_geometry
                        .map(|(pos, _)| pos)
                        .unwrap_or(egui::Pos2::ZERO);
                    let monitors = monitor::list_monitors();
                    let host = monitors
                        .iter()
                        .find(|m| m.frame.contains(here))
                        .or_else(|| monitors.first());
                    match host {
                        Some(m) => {
                            self.enter_borderless_fullscreen(ctx, m.frame.min, m.frame.size())
                        }
                        None => {
                            // No display could be resolved at all — fall back
                            // to the native fullscreen, which winit does
                            // report and which `sync_fullscreen_state` can
                            // therefore keep track of.
                            self.fullscreen_is_native = true;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
                        }
                    }
                }
            }
            // Going fullscreen implies "I want to drive the Host" — auto-engage
            // capture so the user doesn't need a second Cmd+Esc. If capture
            // was already on, this is a no-op.
            if !self.capturing {
                self.toggle_capture();
            }
        } else {
            // Pair with the auto-engage above: leaving fullscreen releases
            // capture so the Mac's keyboard works locally without a second
            // shortcut. If the user had toggled capture independently while
            // fullscreen, we still release it here — single-source-of-truth
            // is fullscreen state for this UX.
            if self.capturing {
                self.toggle_capture();
            }
            self.exit_borderless_fullscreen(ctx);
        }
    }

    /// Cover a monitor without asking macOS for a native fullscreen Space.
    ///
    /// Native fullscreen moves the window into its own Space, and when that
    /// Space collapses on exit the window can be left assigned to it: the
    /// WindowServer stops listing it, nothing paints, yet AppKit still
    /// reports `isVisible = true` at the right coordinates. Verified live on
    /// 2026-09-04 — the window was simply absent from `CGWindowListCopyWindowInfo`
    /// while `NSWindow` insisted it was fine. No amount of ordering or
    /// re-positioning fixes that from inside the app, because Space
    /// filtering happens after level sorting.
    ///
    /// Undecorated + monitor-sized sidesteps Spaces entirely. It also lets
    /// `HideMenuBar` work, which native fullscreen ignores.
    fn enter_borderless_fullscreen(
        &mut self,
        ctx: &egui::Context,
        origin: egui::Pos2,
        size: egui::Vec2,
    ) {
        self.fullscreen_is_native = false;
        log::info!(
            "fullscreen: entering borderless at {origin:?} size {size:?} \
             (winit will keep reporting fullscreen=false — that is expected)"
        );
        ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(origin));
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
        // Dropping the frame does NOT drop `NSWindowStyleMask::Resizable`,
        // and macOS keeps offering edge-drag resizing on a borderless window
        // — with no visible frame the only hint is the cursor turning into
        // an up-down arrow. So pushing the pointer to the top of the Host
        // screen grabs our own top edge instead of reaching the Host's first
        // row, and dragging down shrinks the window out of fullscreen; after
        // that the Host's top row sits behind the Mac menu bar and cannot be
        // reached at all. Reported live with photos on 2026-09-12.
        ctx.send_viewport_cmd(egui::ViewportCommand::Resizable(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        // Cover the menu bar (macOS) / taskbar (Windows) by sitting above
        // it. The shell keeps its bar over an ordinary window even when that
        // window covers the display, because a borderless one is not the
        // fullscreen it recognises.
        self.set_window_above(ctx, true);
    }

    /// Undo [`Self::enter_borderless_fullscreen`] and put the window back.
    fn exit_borderless_fullscreen(&mut self, ctx: &egui::Context) {
        log::info!("fullscreen: leaving borderless");
        self.fullscreen_is_native = false;
        self.set_window_above(ctx, false);
        // Pair with the resize lock in `enter_borderless_fullscreen` — the
        // frame comes back on the next line and has to be draggable again.
        ctx.send_viewport_cmd(egui::ViewportCommand::Resizable(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(true));
        // Belt and braces: a native fullscreen entered outside our control
        // (⌃⌘F, the green button while decorations were on) still has to be
        // cleared, and this is a no-op when we were borderless.
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        self.queue_position_restore(ctx);
    }

    /// Snapshot the current outer position + inner size as the place to
    /// return to after fullscreen. No-op while the reported rects are still
    /// missing (first frames) so we never store a bogus origin.
    fn remember_pre_fullscreen_geometry(&mut self, ctx: &egui::Context) {
        let snapshot = ctx.input(|i| {
            let vp = i.viewport();
            match (vp.outer_rect, vp.inner_rect) {
                (Some(outer), Some(inner)) => Some((outer.min, inner.size())),
                _ => None,
            }
        });
        if let Some(g) = snapshot {
            log::debug!("fullscreen: remembering window at {:?} size {:?}", g.0, g.1);
            self.pre_fullscreen_geometry = Some(g);
        }
    }

    /// Queue the move back to the pre-fullscreen spot.
    ///
    /// Falls back to the last settled window geometry when there's no
    /// in-process snapshot — that covers leaving a fullscreen the app never
    /// saw begin (the green button or ⌃⌘F while we weren't looking).
    fn queue_position_restore(&mut self, ctx: &egui::Context) {
        let target = self
            .pre_fullscreen_geometry
            .take()
            .or_else(|| self.geometry.restore_target());
        let Some((pos, size)) = target else {
            log::warn!(
                "leaving fullscreen with no saved geometry — window stays where macOS puts it"
            );
            return;
        };
        log::info!("fullscreen exit: restoring window to {pos:?} size {size:?}");
        self.pending_position_restore = Some(PendingRestore {
            pos,
            size,
            // Wait out the Spaces animation before the first attempt —
            // commands sent mid-transition are dropped on the floor.
            next_at: Instant::now() + FULLSCREEN_SETTLE,
            attempts: 0,
        });
        ctx.request_repaint_after(FULLSCREEN_SETTLE);
    }

    /// Follow fullscreen changes the app didn't make: the green traffic-light
    /// button, ⌃⌘F, and Mission Control all leave `self.fullscreen` stale.
    /// Without this the exit path never runs at all and the window is simply
    /// abandoned on whichever display the fullscreen was on.
    fn sync_fullscreen_state(&mut self, ctx: &egui::Context) {
        let Some(reported) = ctx.input(|i| i.viewport().fullscreen) else {
            return;
        };
        let Some(actual) =
            decide_fullscreen_sync(self.fullscreen, reported, self.fullscreen_is_native)
        else {
            // Either the states agree, or the disagreement is the expected
            // one for borderless. Both mean our own command (if any) has
            // landed as far as we can tell.
            self.fullscreen_cmd_at = None;
            return;
        };
        // A command of ours may still be in flight; winit reports the old
        // state for a frame or two. Only believe a lasting mismatch.
        if let Some(sent) = self.fullscreen_cmd_at {
            if sent.elapsed() < FULLSCREEN_CONFIRM_TIMEOUT {
                return;
            }
            log::warn!("fullscreen command not confirmed in time; following reported state");
            self.fullscreen_cmd_at = None;
        }
        log::info!(
            "fullscreen changed outside the app: {} -> {actual}",
            self.fullscreen
        );
        self.fullscreen = actual;
        self.fullscreen_is_native = actual;
        if actual {
            // Entered fullscreen without us: the outer rect is already the
            // whole screen, so the in-process snapshot would be useless.
            // `queue_position_restore` falls back to the settled geometry,
            // which `track_window_geometry` kept current until this moment.
            self.pre_fullscreen_geometry = None;
        } else {
            // Mirror the exit half of `toggle_fullscreen`.
            if self.capturing {
                self.toggle_capture();
            }
            self.queue_position_restore(ctx);
        }
    }

    /// Re-apply the Dock icon a few times during startup. winit's NSApp
    /// init (and possibly TCC re-registration after Accessibility prompt)
    /// overwrites whatever was set in the creator callback ~1s in. Two
    /// or three re-applies at 1s / 3s / 6s after launch beat that race
    /// without permanently spinning the AppKit message pump.
    #[cfg(target_os = "macos")]
    fn reapply_dock_icon_if_needed(&mut self) {
        if self.dock_icon_apply_count >= 4 {
            return;
        }
        let due = match self.last_dock_icon_apply {
            None => true,
            Some(t) => {
                let elapsed = t.elapsed();
                let next_delay = match self.dock_icon_apply_count {
                    1 => Duration::from_millis(1_500),
                    2 => Duration::from_secs(3),
                    _ => Duration::from_secs(5),
                };
                elapsed >= next_delay
            }
        };
        if due {
            unsafe {
                crate::force_dock_icon_from_bundle();
            }
            self.last_dock_icon_apply = Some(Instant::now());
            self.dock_icon_apply_count += 1;
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn reapply_dock_icon_if_needed(&mut self) {}

    /// Hand the tray-icon keep-alive to the app so the icon lives exactly as
    /// long as the window does. Called once, from the eframe creator.
    #[cfg(target_os = "windows")]
    pub fn attach_status_bar(&mut self, handle: Option<crate::status_bar::StatusBarHandle>) {
        self.status_bar = handle;
    }

    /// Sample the window rectangle and persist it once it settles.
    ///
    /// Fixes "the window reopens on a random display": with no saved
    /// position, AppKit places the window wherever it likes on every launch.
    ///
    /// Skipped while fullscreen — there the outer rect *is* the screen, and
    /// persisting it would restore a screen-sized window on the next cold
    /// start. The same reason keeps this out of the fullscreen-exit path:
    /// `drain_pending_position_restore` is still moving the window then, and
    /// sampling mid-transition would capture the intermediate spot.
    fn track_window_geometry(&mut self, ctx: &egui::Context) {
        if self.fullscreen || self.pending_position_restore.is_some() {
            return;
        }
        let Some(sampled) = self.sample_window_geometry(ctx) else {
            return;
        };
        if let Some(delay) = self.geometry.observe(sampled, Instant::now()) {
            if delay.is_zero() {
                self.flush_window_geometry();
            } else {
                ctx.request_repaint_after(delay);
            }
        }
    }

    /// Read the current outer position + inner size in logical points, or
    /// `None` when the backend hasn't reported both rects yet (first frames)
    /// or the values fail the sanity filter.
    fn sample_window_geometry(&self, ctx: &egui::Context) -> Option<(f32, f32, f32, f32)> {
        let (outer, inner) = ctx.input(|i| {
            let vp = i.viewport();
            (vp.outer_rect, vp.inner_rect)
        });
        let (outer, inner) = (outer?, inner?);
        // `with_position` takes the outer origin and `with_inner_size` the
        // inner extent, so persist exactly that pair — mixing the two would
        // walk the window down by the title-bar height on every restart.
        crate::config::sane_window_geometry(outer.min.x, outer.min.y, inner.width(), inner.height())
    }

    /// Also called from `on_exit` in case the user quits during a move.
    fn flush_window_geometry(&mut self) {
        self.geometry.flush(
            &mut self.pending_config,
            crate::config::save_window_geometry,
        );
    }

    /// One-shot rescue for a restored position pointing at a display that is
    /// no longer connected: if no part of the window overlaps a live monitor,
    /// move it to the primary display's top-left corner.
    ///
    /// Runs once, `GEOMETRY_SETTLE` after launch — early enough that the user
    /// doesn't sit staring at an empty desktop, late enough that winit has
    /// actually placed the window and the display list has settled.
    fn rescue_offscreen_window(&mut self, ctx: &egui::Context) {
        let Some(OffscreenCheck::Armed(since)) = self.offscreen_check else {
            return;
        };
        if since.elapsed() < GEOMETRY_SETTLE {
            ctx.request_repaint_after(GEOMETRY_SETTLE.saturating_sub(since.elapsed()));
            return;
        }
        self.offscreen_check = None;
        self.move_onto_primary_if_offscreen(ctx);
    }

    /// Move the window onto the primary display if it currently overlaps no
    /// connected one. Returns true when a move was issued.
    ///
    /// Shared by the startup check and the fullscreen-restore fallback: both
    /// can leave the window on coordinates belonging to a display that isn't
    /// there any more.
    fn move_onto_primary_if_offscreen(&mut self, ctx: &egui::Context) -> bool {
        if self.fullscreen {
            return false;
        }
        let Some(outer) = ctx.input(|i| i.viewport().outer_rect) else {
            return false;
        };
        let monitors = monitor::list_monitors();
        if !window_is_offscreen(outer, &monitors) {
            return false;
        }
        let Some(primary) = monitors.first() else {
            return false;
        };
        // Inset from the very corner so the window doesn't hide under the
        // menu bar on the primary display.
        let target = primary.frame.min + egui::vec2(80.0, 80.0);
        log::warn!(
            "window position {:?} is off every connected display; \
             moving to primary at {:?}",
            outer.min,
            target
        );
        ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(target));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        true
    }

    /// Drive the queued fullscreen-exit restore: wait out the settle delay,
    /// move the window, then **verify it landed** and retry if it didn't.
    ///
    /// The verify-and-retry loop is the whole point. A single `OuterPosition`
    /// after a fixed delay is silently dropped whenever the Spaces transition
    /// runs longer than the delay, and the symptom is the window staying on
    /// the fullscreen display instead of returning to the one it was opened
    /// on. Retrying until the reported origin matches (or the attempts run
    /// out) makes the restore independent of how long macOS takes.
    fn drain_pending_position_restore(&mut self, ctx: &egui::Context) {
        let Some(mut pending) = self.pending_position_restore else {
            return;
        };
        let now = Instant::now();
        if now < pending.next_at {
            ctx.request_repaint_after(pending.next_at - now);
            return;
        }

        // Did the previous attempt take effect?
        //
        // Verified against AppKit, not against `viewport().outer_rect`. The
        // winit-side report echoes the position we asked for, so checking it
        // only proves we sent the command — the loop then declares success
        // on the first retry while the window is elsewhere. That is what
        // produced "restored to [1375, 823] after 1 attempt" in the log for
        // a window the user could not find on any display.
        if pending.attempts > 0 {
            let winit_pos = ctx.input(|i| i.viewport().outer_rect).map(|r| r.min);
            let real = mac_window::real_outer_rect();

            if let Some((rx, ry, _, _)) = real {
                let actual = egui::pos2(rx, ry);
                if restore_landed(actual, pending.pos) {
                    log::info!(
                        "fullscreen exit: window restored to {actual:?} after {} attempt(s)",
                        pending.attempts
                    );
                    if let Some(d) = mac_window::diagnostics() {
                        // RUST_LOG=debug to get this back — it was what
                        // finally localised the lost-window bug (WindowServer
                        // dropping the window while AppKit reported it fine).
                        log::debug!("fullscreen exit: window state after restore — {d}");
                    }
                    // Re-home it on the Space the user is actually looking at.
                    // Coming out of native fullscreen the window can stay tied
                    // to the Space that just collapsed: Mission Control lists
                    // it, it answers as the active window, and nothing paints.
                    mac_window::bring_to_current_space();
                    self.pending_position_restore = None;
                    return;
                }
                log::debug!(
                    "fullscreen exit: attempt {} — AppKit says {actual:?}, winit says \
                     {winit_pos:?}, target {:?}",
                    pending.attempts,
                    pending.pos
                );
            } else if let Some(pos) = winit_pos {
                // No AppKit answer (non-macOS, or no window yet) — fall back to
                // the winit report rather than retrying forever.
                if restore_landed(pos, pending.pos) {
                    log::info!(
                        "fullscreen exit: window restored to {pos:?} after {} attempt(s) \
                         (winit-reported)",
                        pending.attempts
                    );
                    self.pending_position_restore = None;
                    return;
                }
            }
        }

        if pending.attempts >= RESTORE_MAX_ATTEMPTS {
            log::warn!(
                "fullscreen exit: window did not move to {:?} after {} attempts; \
                 placing it through AppKit",
                pending.pos,
                pending.attempts
            );
            self.pending_position_restore = None;
            // Straight to setFrame:display: — the same call a window manager
            // makes when the user nudges the window and it reappears.
            let placed = mac_window::set_outer_rect(
                pending.pos.x,
                pending.pos.y,
                pending.size.x,
                pending.size.y,
            );
            if placed {
                mac_window::bring_to_current_space();
            } else {
                // Last resort: if it also ended up on no display at all, at
                // least make it reachable.
                self.move_onto_primary_if_offscreen(ctx);
            }
            return;
        }

        if let Some(d) = mac_window::diagnostics() {
            log::debug!(
                "fullscreen exit: attempt {} — window state before nudge: {d}",
                pending.attempts + 1
            );
        }
        pending.attempts += 1;
        pending.next_at = now + RESTORE_RETRY;
        self.pending_position_restore = Some(pending);
        ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(pending.pos));
        // Fullscreen resizes the window; without this it comes back
        // screen-sized on the target display.
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(pending.size));
        // Raise it — after a Spaces transition the window can end up behind
        // whatever else is on the destination display.
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        mac_window::bring_to_current_space();
        ctx.request_repaint_after(RESTORE_RETRY);
    }

    /// True when WireDesk should render the full chrome (status, buttons,
    /// settings panel). False in capture or fullscreen mode — when the user is
    /// "in" Windows via the HDMI capture monitor and a stray click on a
    /// WireDesk button would be disruptive.
    fn should_show_chrome(&self) -> bool {
        !self.capturing && !self.fullscreen
    }

    /// Permission instruction screen shown when macOS Accessibility
    /// permission is missing. Without it the keyboard tap silently never
    /// fires, so we block the chrome until the user grants it.
    fn render_permission_screen(&self, ui: &mut egui::Ui) {
        ui.add_space(20.0);
        ui.vertical_centered(|ui| {
            ui.heading("Accessibility permission required");
        });
        ui.add_space(12.0);

        ui.label(
            "WireDesk needs macOS Accessibility permission to intercept \
             keyboard shortcuts (Cmd+Space, Cmd+C, etc.) and forward them \
             to the Host. Without it the capture-mode would only receive a \
             subset of keys, and clipboard syncs would be useless.",
        );
        ui.add_space(8.0);

        ui.label("To grant it:");
        ui.add_space(4.0);

        // Each step in its own group with a large numbered glyph on the
        // left. The "Open System Settings" button lives inside step 1 so
        // the action is co-located with the instruction that requires it.
        for (i, step) in permission_steps().iter().enumerate() {
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new((i + 1).to_string())
                            .size(STEP_NUMBER_SIZE)
                            .strong(),
                    );
                    ui.vertical(|ui| {
                        ui.label(*step);
                        if i == 0 && ui.button("Open System Settings").clicked() {
                            #[cfg(target_os = "macos")]
                            {
                                let _ = std::process::Command::new("open")
                                    .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
                                    .spawn();
                            }
                        }
                    });
                });
            });
        }

        ui.add_space(12.0);
        ui.label(
            egui::RichText::new(
                "\u{2139} Once the permission is granted this screen goes \
                 away by itself within a couple of seconds — no relaunch \
                 needed. Rebuilding the app with ad-hoc signing resets the \
                 grant; see scripts/make-dev-signing-cert.sh to keep it.",
            )
            .color(COLOR_WARNING),
        );
    }

    /// Info-only screen shown when capture or fullscreen is active. No
    /// clickable elements — just a description of what the app is doing
    /// and the relevant hotkeys.
    /// Render banner + progress bars as **overlays** (egui::Area), not
    /// inside the CentralPanel. Without this the banner Frame eats the
    /// top ~50px of CentralPanel layout — and since `mouse_pos` is
    /// normalised against the full `screen_rect`, the top of the Host
    /// display gets squashed into those pixels (Host top 3-5% mapped
    /// into Mac top 50px). Net effect: tab close-buttons / menu items
    /// in the very first row become almost unreachable. Overlays don't
    /// participate in CentralPanel layout, so coordinate mapping stays
    /// 1:1 across the full window.
    ///
    /// Banner is non-interactable (just a label, no clicks). Progress
    /// bars must stay interactable (cancel button), so they live in a
    /// separate Area pinned to the BOTTOM of the screen — Host's bottom
    /// row is less click-critical than the top.
    fn render_capture_overlays(&self, ctx: &egui::Context) {
        // Only ordinary capture uses these overlays. Desktop mode renders
        // the remote image alone; its frame errors appear in DesktopView.
        let screen_rect = ctx.screen_rect();
        // When the link is down the user is still in capture/fullscreen but
        // input goes nowhere — surface that loudly with a yellow banner so the
        // (now-frozen) Host view isn't mistaken for a live session.
        let link_lost = self.state != ConnectionState::Connected;
        let (banner_fill, banner_text) = if link_lost {
            (
                egui::Color32::from_rgb(180, 140, 0).linear_multiply(0.35),
                "HOST LINK LOST — reconnecting…".to_owned(),
            )
        } else {
            (
                COLOR_CAPTURE_RED.linear_multiply(0.3),
                format!("CAPTURING — {HOTKEY_MODIFIER}+Esc to release"),
            )
        };

        egui::Area::new(egui::Id::new("capture_banner_overlay"))
            .order(egui::Order::Foreground)
            .interactable(false)
            .fixed_pos(screen_rect.min)
            .show(ctx, |ui| {
                disable_label_selection(ui);
                ui.set_width(screen_rect.width());
                egui::Frame::group(ui.style())
                    .fill(banner_fill)
                    .show(ui, |ui| {
                        ui.with_layout(egui::Layout::top_down(egui::Align::Center), |ui| {
                            ui.label(
                                egui::RichText::new(banner_text)
                                    .size(BANNER_FONT_SIZE)
                                    .strong()
                                    .color(egui::Color32::WHITE),
                            );
                        });
                    });
            });

        // Clipboard transfer progress — visible inside capture / fullscreen
        // because the macOS menu bar is hidden in fullscreen and chrome panel
        // is collapsed. Render only when a transfer is in flight.
        let out_cur = self.outgoing_progress.load(Ordering::Relaxed);
        let out_tot = self.outgoing_total.load(Ordering::Relaxed);
        let inc_cur = self.incoming_progress.load(Ordering::Relaxed);
        let inc_tot = self.incoming_total.load(Ordering::Relaxed);
        let any_active = out_tot > 0 || inc_tot > 0;
        if !any_active {
            return;
        }

        // Anchor at bottom-center so progress rows don't occlude Host
        // top row (the area users click most). LeftBottom anchor +
        // full width via set_width works around `Area::default_width`
        // not respecting `set_width` after layout starts.
        let out_label_action = outgoing_action_label(
            &self
                .current_outgoing_label
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default(),
        );
        egui::Area::new(egui::Id::new("capture_progress_overlay"))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -8.0))
            .show(ctx, |ui| {
                disable_label_selection(ui);
                ui.set_max_width((screen_rect.width() - 32.0).max(200.0));
                if let (Some(ratio), Some(text)) = (
                    progress_ratio(out_cur, out_tot),
                    format_progress(&out_label_action, out_cur, out_tot),
                ) {
                    render_progress_row(
                        ui,
                        ratio,
                        &text,
                        &self.outgoing_cancel,
                        &self.outgoing_progress,
                        &self.outgoing_total,
                        Some(&self.current_outgoing_label),
                    );
                }
                if let (Some(ratio), Some(text)) = (
                    progress_ratio(inc_cur, inc_tot),
                    format_progress("Receiving clipboard", inc_cur, inc_tot),
                ) {
                    render_progress_row(
                        ui,
                        ratio,
                        &text,
                        &self.incoming_cancel,
                        &self.incoming_progress,
                        &self.incoming_total,
                        None,
                    );
                }
            });
    }

    /// Info-text inside CentralPanel: connection status + hotkey
    /// cheatsheet. Only shown when **not** in fullscreen — in fullscreen
    /// the user is looking at the Host monitor and this Mac-side info
    /// is invisible anyway, while keeping it in CentralPanel would
    /// reintroduce the layout-squash problem for Host top row.
    /// Info-text rendered as a non-interactable overlay so it stays
    /// visible in BOTH windowed and fullscreen capture without eating
    /// CentralPanel layout (which would reintroduce the top-row
    /// squash). Anchored center-vertical so it doesn't compete with
    /// banner (top) or progress overlay (bottom).
    ///
    /// `interactable(false)` is the key: cursor passes straight
    /// through, so mouse_pos.y in this region maps to Host as if the
    /// text wasn't there. Visually present, mechanically transparent.
    fn render_capture_info_text(&self, ctx: &egui::Context) {
        egui::Area::new(egui::Id::new("capture_info_overlay"))
            .order(egui::Order::Background)
            .interactable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                disable_label_selection(ui);
                ui.set_max_width(560.0);
                ui.vertical_centered(|ui| {
                    ui.heading("WireDesk — input forwarded to Host");
                    ui.add_space(8.0);
                    if self.state == ConnectionState::Connected {
                        ui.label(format!(
                            "Connected to {} ({}×{})",
                            self.host_name, self.screen_w, self.screen_h
                        ));
                    } else {
                        ui.label("Not connected");
                    }
                });
                ui.add_space(20.0);

                ui.label("Local shortcuts");
                ui.indent("local_hotkeys", |ui| {
                    ui.label(format!("• {HOTKEY_MODIFIER}+Esc — release capture"));
                    ui.label(format!("• {HOTKEY_MODIFIER}+Enter — toggle fullscreen"));
                });
                ui.add_space(8.0);

                ui.label("Forwarded to host");
                ui.indent("forwarded", |ui| {
                    if cfg!(windows) {
                        ui.label("• Win+Space — switch the input language");
                        ui.label("• Ctrl+C / Ctrl+V — copy and paste");
                        ui.label("• Alt+Tab — switch windows on the host");
                    } else {
                        ui.label("• Cmd+Space → Win+Space (input language toggle)");
                        ui.label("• Cmd+C / Cmd+V → Ctrl+C / Ctrl+V");
                        ui.label("• Cmd+Tab, Cmd+Q, etc. — all Cmd-combos go to Host");
                    }
                    ui.label("• Letters, digits, function keys, arrows — direct");
                });
                ui.add_space(12.0);

                ui.label("Choose which clipboard items to sync in Settings.");
                ui.add_space(8.0);
                ui.weak("Capture pauses when this window loses focus.");
            });
    }

    /// Human-readable status string for the chrome status row. Pure helper
    /// (no UI/IO) so it's unit-tested separately. `Disconnected` includes
    /// the reason from `status_msg` when one is present, so the user sees
    /// "Disconnected: serial: device busy" instead of just "Not connected".
    fn status_text(&self) -> String {
        match self.state {
            ConnectionState::Connected => format!(
                "Connected to {} ({}×{})",
                self.host_name, self.screen_w, self.screen_h
            ),
            ConnectionState::Connecting => "Connecting…".to_string(),
            ConnectionState::Reconnecting => {
                format!("Reconnecting… (attempt {})", self.reconnect_attempt)
            }
            ConnectionState::Disconnected => {
                // Echo the most recent status message when it carries a
                // disconnect reason ("disconnected: …"). Otherwise fall
                // back to a plain "Not connected".
                if let Some(rest) = self.status_msg.strip_prefix("disconnected: ") {
                    format!("Disconnected: {rest}")
                } else {
                    "Not connected".to_string()
                }
            }
        }
    }
}

impl WireDeskApp {
    fn repaint_interval(&self, focused: Option<bool>, desktop_active: bool) -> Duration {
        if desktop_active
            || self.fullscreen_cmd_at.is_some()
            || self.pending_position_restore.is_some()
        {
            return Duration::from_millis(16);
        }
        // Losing focus pauses the tap but keeps capture and fullscreen intent.
        // egui 0.31 subtracts one predicted frame (~17 ms) from the delay.
        // A 16 ms idle timer therefore continuously redraws a static window.
        Duration::from_millis(match focused {
            Some(false) => 100,
            Some(true) if !self.capturing && !self.fullscreen => 50,
            _ => 16,
        })
    }
}

impl eframe::App for WireDeskApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let capturing_at_start = self.capturing;
        // Process transport events. Drain into a local Vec first so we can
        // call &mut self helpers without conflicting with the rx borrow.
        let mut pending: Vec<TransportEvent> = Vec::new();
        if let Some(ref rx) = self.events_rx {
            while let Ok(event) = rx.try_recv() {
                pending.push(event);
            }
        }
        for event in pending {
            match event {
                TransportEvent::Connected {
                    using_serial,
                    host_name,
                    screen_w,
                    screen_h,
                } => {
                    self.state = ConnectionState::Connected;
                    self.using_serial = using_serial;
                    self.ever_connected = true;
                    self.host_name = host_name;
                    self.screen_w = screen_w;
                    self.screen_h = screen_h;
                    self.mapper.set_screen_size(screen_w, screen_h);
                    self.status_msg = format!("connected to {}", self.host_name);
                    // Counter reset for re-handshake-without-prior-Disconnect
                    // is owned by `reader_thread` now (Codex iter5): clearing
                    // counters from the UI thread on Connected raced with a
                    // peer ClipOffer arriving in the same frame and wiped the
                    // freshly stored `incoming_total` mid-transfer. The reader
                    // already zeroes both directions at HelloAck before
                    // emitting this event, so the status row starts clean.
                }
                TransportEvent::Disconnected(reason) => {
                    #[cfg(target_os = "macos")]
                    {
                        self.desktop_capture_pending = false;
                    }
                    self.state = ConnectionState::Disconnected;
                    self.using_serial = false;
                    self.capturing = false;
                    self.status_msg = format!("disconnected: {reason}");
                    // Drop any in-flight clipboard progress — the wire is
                    // gone, the receiver will reset its IncomingClipboard
                    // separately, and a stale "Sending image — 30%" line in
                    // the status row would mislead the user.
                    self.outgoing_progress.store(0, Ordering::Relaxed);
                    self.outgoing_total.store(0, Ordering::Relaxed);
                    self.incoming_progress.store(0, Ordering::Relaxed);
                    self.incoming_total.store(0, Ordering::Relaxed);
                    // Task 7d: drop in-flight file-label too — without this
                    // a reconnect would show "Sending file 'X.pdf'" until
                    // the next FORMAT_FILE transfer's DONE clears it.
                    if let Ok(mut g) = self.current_outgoing_label.lock() {
                        g.clear();
                    }
                    // Ask the supervisor to reopen the transport. Once per
                    // episode is enough — the supervisor drains any duplicate
                    // requests that pile up while it's reconnecting, so even
                    // if several Disconnected events arrive (storm + host
                    // Disconnect racing) we don't tear down the fresh link.
                    if let Some(ref tx) = self.reconnect_request_tx {
                        let _ = tx.send(());
                    }
                }
                TransportEvent::Reconnecting { attempt } => {
                    // Cold start (never connected yet) is a first connect, not
                    // a RE-connect — show "Connecting…" instead of the
                    // misleading "Reconnecting… (attempt 1)". This also keeps
                    // the `Connecting` variant alive (review minor).
                    self.state = reconnect_state(self.ever_connected);
                    self.reconnect_attempt = attempt;
                    self.status_msg = if self.ever_connected {
                        format!("reconnecting (attempt {attempt})")
                    } else {
                        format!("connecting (attempt {attempt})")
                    };
                }
                TransportEvent::ClipboardFromHost(text) => {
                    self.clipboard_text = text;
                }
                TransportEvent::Heartbeat => {}
                TransportEvent::Toast(msg) => {
                    self.transient_toast = Some((msg, Instant::now()));
                }
            }
        }

        // Re-check Accessibility permission once every 2s so the UI reacts
        // when the user grants permission via System Settings without
        // hammering the (potentially slow) sync IPC call to SystemServices.
        if self.last_perm_check.elapsed() >= Duration::from_secs(2) {
            self.permission_granted = keyboard_tap::is_permission_granted();
            // The grant applies to the running process at once; a tap that
            // was deferred at launch starts here, no relaunch needed.
            #[cfg(target_os = "macos")]
            if self.permission_granted {
                if let Some(tap) = self.tap_handle.as_mut() {
                    tap.try_start_late();
                }
            }
            self.last_perm_check = Instant::now();
        }

        // Reconcile tap state with capture intent + window focus. When the
        // WireDesk window loses focus (user clicks another Mac app), pause
        // the tap so Mac shortcuts (Cmd+V to paste etc.) work normally on
        // the Mac side. Resumes when window gets focus back.
        self.sync_tap_to_focus(ctx);
        let capture_at_focus_sync = self.capturing;
        self.sync_fullscreen_level(ctx);
        self.sync_fullscreen_state(ctx);
        #[cfg(target_os = "macos")]
        if self.desktop_fullscreen && !self.fullscreen {
            self.stop_desktop_fullscreen();
        }
        self.drain_pending_position_restore(ctx);
        self.reapply_dock_icon_if_needed();
        self.rescue_offscreen_window(ctx);
        self.track_window_geometry(ctx);

        // Drain TapEvents from the keyboard tap thread.
        let mut pending_tap_events: Vec<TapEvent> = Vec::new();
        if let Some(ref rx) = self.tap_events_rx {
            while let Ok(ev) = rx.try_recv() {
                pending_tap_events.push(ev);
            }
        }
        for ev in pending_tap_events {
            match ev {
                TapEvent::ReleaseCapture => {
                    #[cfg(target_os = "macos")]
                    {
                        self.desktop_capture_pending = false;
                    }
                    if self.capturing {
                        self.toggle_capture();
                    }
                }
                TapEvent::EngageCapture => {
                    if !self.capturing {
                        self.toggle_capture();
                    }
                }
                TapEvent::ToggleFullscreen => {
                    self.toggle_fullscreen(ctx);
                }
                TapEvent::ToggleDesktopFullscreen => {
                    #[cfg(target_os = "macos")]
                    self.toggle_desktop_fullscreen(ctx);
                }
            }
        }

        let show_chrome = self.should_show_chrome();
        let permission_granted = self.permission_granted;
        #[cfg(target_os = "macos")]
        let desktop_enabled = self.desktop_view.as_ref().is_some_and(|v| v.enabled);
        #[cfg(not(target_os = "macos"))]
        let desktop_enabled = false;

        // In capture mode banner / progress / info-text all live in
        // overlays so they don't occlude Host's top row coordinate-
        // mapping. Render BEFORE CentralPanel so they sit on top.
        // Ordinary capture keeps CentralPanel empty; desktop mode draws
        // its frame without overlays and uses the frame's aspect ratio.
        if !show_chrome && !desktop_enabled {
            self.render_capture_overlays(ctx);
            self.render_capture_info_text(ctx);
        }

        let mut panel = egui::CentralPanel::default();
        if desktop_enabled {
            panel = panel.frame(egui::Frame::NONE);
        }
        panel.show(ctx, |ui| {
            #[cfg(target_os = "macos")]
            if desktop_enabled {
                if let Some(view) = &mut self.desktop_view {
                    view.draw(ui);
                }
                return;
            }
            if !show_chrome {
                return;
            }

            if !permission_granted {
                self.render_permission_screen(ui);
                return;
            }

            // Wrap chrome content in a ScrollArea so the Settings panel
            // can grow past the window's initial height — the user can
            // either resize the window or scroll without losing buttons
            // (Save / Save & Restart / Reset) below the fold.
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        // 28px icon next to the heading — branding consistency with
                        // the Win host title-bar icon. egui downscales the 1024×1024
                        // source on the fly; no separate small asset needed.
                        ui.add(
                            egui::Image::new(egui::include_image!(
                                "../../../assets/icon-source.png"
                            ))
                            .fit_to_exact_size(egui::vec2(HEADING_ICON_SIZE, HEADING_ICON_SIZE)),
                        );
                        ui.heading("WireDesk");
                    });
                    ui.separator();

                    // Connection status — large coloured circle + human-friendly
                    // text. The circle is painted directly via `ui.painter()`
                    // instead of a Unicode glyph because egui's default font lacks
                    // U+25CF (BLACK CIRCLE) on some macOS configurations and falls
                    // back to an empty tofu box (observed live, ui-redesign branch).
                    let status_color = match self.state {
                        ConnectionState::Connected => egui::Color32::GREEN,
                        ConnectionState::Connecting => egui::Color32::YELLOW,
                        ConnectionState::Reconnecting => egui::Color32::YELLOW,
                        ConnectionState::Disconnected => egui::Color32::RED,
                    };
                    let status_text = self.status_text();
                    ui.horizontal(|ui| {
                        let (rect, _) = ui.allocate_exact_size(
                            egui::vec2(STATUS_GLYPH_SIZE, STATUS_GLYPH_SIZE),
                            egui::Sense::hover(),
                        );
                        ui.painter().circle_filled(
                            rect.center(),
                            STATUS_GLYPH_SIZE * 0.45,
                            status_color,
                        );
                        ui.label(status_text);
                    });

                    ui.label(self.transport_labels.current(self.using_serial));

                    // Clipboard progress line — only renders when a transfer is
                    // active. Outgoing and incoming are both possible at the same
                    // time (peer copies an image while we copy text); show both in
                    // a single row so the chrome layout stays compact.
                    // Codex C4: labels are intentionally generic ("clipboard", not
                    // "image") — the same counters track text and image transfers
                    // and a text Cmd+C briefly flashed "Sending image — 0/512 B"
                    // before being dropped. The status-line consumer only knows
                    // bytes/total, not the format (which lives one layer down in
                    // the Message::ClipOffer that's already long-since enqueued).
                    // Visual progress bars per direction. ProgressBar fills from
                    // left as bytes hit the wire; text inside the bar shows
                    // "Sending/Receiving clipboard — N/M KB (P%)". Bars only render
                    // when their respective transfer is active (total > 0).
                    let out_cur = self.outgoing_progress.load(Ordering::Relaxed);
                    let out_tot = self.outgoing_total.load(Ordering::Relaxed);
                    let inc_cur = self.incoming_progress.load(Ordering::Relaxed);
                    let inc_tot = self.incoming_total.load(Ordering::Relaxed);
                    let out_label_action = outgoing_action_label(
                        &self
                            .current_outgoing_label
                            .lock()
                            .map(|g| g.clone())
                            .unwrap_or_default(),
                    );
                    if let (Some(ratio), Some(text)) = (
                        progress_ratio(out_cur, out_tot),
                        format_progress(&out_label_action, out_cur, out_tot),
                    ) {
                        render_progress_row(
                            ui,
                            ratio,
                            &text,
                            &self.outgoing_cancel,
                            &self.outgoing_progress,
                            &self.outgoing_total,
                            Some(&self.current_outgoing_label),
                        );
                        ctx.request_repaint_after(Duration::from_millis(250));
                    }
                    if let (Some(ratio), Some(text)) = (
                        progress_ratio(inc_cur, inc_tot),
                        format_progress("Receiving clipboard", inc_cur, inc_tot),
                    ) {
                        render_progress_row(
                            ui,
                            ratio,
                            &text,
                            &self.incoming_cancel,
                            &self.incoming_progress,
                            &self.incoming_total,
                            None,
                        );
                        ctx.request_repaint_after(Duration::from_millis(250));
                    }

                    ui.separator();

                    // Capture toggle — primary action, prominent. RichText size
                    // 16pt strong + colored fill + min_size [200, 32] makes it the
                    // visual anchor of the chrome panel. Color flips between blue
                    // (idle) and red (capturing) as a state cue, matching the
                    // capture-banner palette in `render_capture_info`.
                    let (btn_text, btn_fill) = if self.capturing {
                        ("Release Input", COLOR_CAPTURE_RED)
                    } else {
                        ("Capture Input", COLOR_CAPTURE_BLUE)
                    };
                    let capture_btn =
                        egui::Button::new(egui::RichText::new(btn_text).size(16.0).strong())
                            .fill(btn_fill)
                            .min_size(CAPTURE_BTN_MIN_SIZE);
                    ui.horizontal(|ui| {
                        if ui.add(capture_btn).clicked() {
                            self.toggle_capture();
                        }
                        #[cfg(target_os = "macos")]
                        if self.desktop_view.is_some()
                            && ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new("Экран Windows").size(16.0).strong(),
                                    )
                                    .fill(COLOR_CAPTURE_BLUE)
                                    .min_size(CAPTURE_BTN_MIN_SIZE),
                                )
                                .on_hover_text("Control+Command+Enter — открыть / закрыть")
                                .clicked()
                        {
                            self.toggle_desktop_fullscreen(ctx);
                        }
                    });
                    if self.capturing {
                        ui.label(format!(
                            "Input: CAPTURED ({HOTKEY_MODIFIER}+Esc to release)"
                        ));
                    } else {
                        ui.label("Input: released");
                    }

                    ui.separator();

                    // Clipboard
                    if !self.clipboard_text.is_empty() {
                        ui.label("Clipboard from Host:");
                        let preview = if self.clipboard_text.chars().count() > 200 {
                            let truncated: String = self.clipboard_text.chars().take(200).collect();
                            format!("{truncated}...")
                        } else {
                            self.clipboard_text.clone()
                        };
                        ui.code(preview);
                        if ui.button("Copy to local clipboard").clicked() {
                            ctx.copy_text(self.clipboard_text.clone());
                        }
                    }

                    ui.separator();

                    // Special keys buttons
                    let mut send_cad = false;
                    let mut send_win = false;
                    let mut send_lang = false;
                    if self.state == ConnectionState::Connected {
                        ui.horizontal(|ui| {
                            if ui.button("Ctrl+Alt+Del").clicked() {
                                send_cad = true;
                            }
                            if ui.button("Win key").clicked() {
                                send_win = true;
                            }
                            if ui.button("Lang (Win+Space)").clicked() {
                                send_lang = true;
                            }
                        });
                    }
                    if send_cad {
                        self.send_key_sequence(&[
                            (0x1D, 0x01, true),   // Ctrl down
                            (0x38, 0x05, true),   // Alt down
                            (0xE053, 0x05, true), // Del down
                            (0xE053, 0x00, false),
                            (0x38, 0x00, false),
                            (0x1D, 0x00, false),
                        ]);
                    }
                    if send_win {
                        self.send_key_sequence(&[
                            (0xE05B, 0x00, true),  // Win down
                            (0xE05B, 0x00, false), // Win up
                        ]);
                    }
                    if send_lang {
                        // Win+Space — стандартный шорткат смены языка в Windows 11.
                        self.send_key_sequence(&[
                            (0xE05B, 0x08, true),  // Win down (META=0x08)
                            (0x39, 0x08, true),    // Space down
                            (0x39, 0x00, false),   // Space up
                            (0xE05B, 0x00, false), // Win up
                        ]);
                    }

                    ui.separator();
                    self.render_settings_panel(ui);

                    ui.separator();
                    ui.small(&self.status_msg);
                    // Inline TTL banner for the per-monitor fullscreen fallback —
                    // separate from `status_msg` so it doesn't overwrite a real
                    // disconnect reason when both happen at once. Shows for 5 s
                    // then disappears on its own.
                    if let Some((msg, when)) = &self.monitor_fallback_msg {
                        if when.elapsed() < Duration::from_secs(5) {
                            ui.colored_label(COLOR_WARNING, msg);
                        }
                    }
                    // Generic transient toast (Task 7b) — currently the
                    // "image too large" warning from the clipboard poll thread.
                    // Rendered in warning-orange to match the other inline alert
                    // hue. After the 3-second TTL elapses, drop the value so the
                    // chrome doesn't keep allocating layout space for an empty row.
                    if self
                        .transient_toast
                        .as_ref()
                        .is_some_and(|(_, when)| when.elapsed() >= Duration::from_secs(3))
                    {
                        self.transient_toast = None;
                    }
                    if let Some((msg, _)) = &self.transient_toast {
                        ui.colored_label(COLOR_WARNING, msg);
                    }
                }); // ScrollArea
        });

        // Handle captured input — push to outgoing channel (non-blocking).
        #[cfg(target_os = "macos")]
        {
            let size = if desktop_enabled {
                self.desktop_view.as_ref().and_then(|v| v.frame_size())
            } else {
                Some([self.screen_w, self.screen_h])
            };
            if let Some([w, h]) = size {
                self.mapper.set_screen_size(w, h);
            }
            if desktop_enabled {
                self.reconcile_desktop_capture(size.is_some());
            }
        }
        // Hotkeys, fullscreen and the capture button can change the intent
        // later in this frame. In particular, never wait for an idle repaint
        // to release the system keyboard hook.
        if self.capturing != capture_at_focus_sync {
            self.sync_tap_to_focus(ctx);
        }
        if self.capturing
            && self.state == ConnectionState::Connected
            && (!desktop_enabled || capturing_at_start)
        {
            // When the OS-level keyboard hijack is running (a CGEventTap on
            // macOS, a low-level hook on Windows) it is the sole source of
            // key events — skip egui forwarding to avoid double KeyDown.
            // Mouse always goes through egui: neither platform's keyboard
            // interception touches pointer events.
            let tap_owns_keys = self
                .tap_handle
                .as_ref()
                .map(|h| h.is_active())
                .unwrap_or(false);

            let events: Vec<egui::Event> =
                ctx.input(|input: &egui::InputState| input.events.clone());
            let mouse_pos = ctx.input(|input: &egui::InputState| input.pointer.hover_pos());
            let screen_rect = ctx.screen_rect();

            // Position must reach the host before a click in this frame.
            if let Some(pos) = mouse_pos {
                self.mapper.send_mouse_move(
                    &self.outgoing_tx,
                    pos.x,
                    pos.y,
                    screen_rect.width(),
                    screen_rect.height(),
                );
            }

            for event in &events {
                match event {
                    egui::Event::Key {
                        key,
                        pressed,
                        modifiers,
                        ..
                    } => {
                        if tap_owns_keys {
                            continue;
                        }
                        // Don't forward the capture-toggle combo to Host
                        if *key == egui::Key::Escape && modifiers.command {
                            continue;
                        }
                        // Don't forward the fullscreen toggle either
                        if *key == egui::Key::Enter && modifiers.command {
                            continue;
                        }
                        self.mapper
                            .send_key(&self.outgoing_tx, key, modifiers, *pressed);
                    }
                    egui::Event::PointerButton {
                        button, pressed, ..
                    } => {
                        let btn = crate::input::mapper::pointer_button_to_proto(*button);
                        self.mapper
                            .send_mouse_button(&self.outgoing_tx, btn, *pressed);
                    }
                    egui::Event::MouseWheel { delta, .. } => {
                        self.mapper.send_mouse_scroll(
                            &self.outgoing_tx,
                            (delta.x * 120.0) as i16,
                            (delta.y * 120.0) as i16,
                        );
                    }
                    _ => {}
                }
            }
        }

        // Input and link transitions wake the window independently. Only the
        // idle fallback timer (progress counters, permissions) can slow down.
        #[cfg(target_os = "macos")]
        let desktop_enabled = desktop_enabled || self.desktop_capture_pending;
        let focused = ctx.input(|i| i.viewport().focused);
        ctx.request_repaint_after(self.repaint_interval(focused, desktop_enabled));
    }

    /// Last chance to persist the window rectangle: a move followed straight
    /// away by Cmd+Q quits before the settle timer fires, and without this
    /// the next launch would restore the *previous* position.
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.flush_window_geometry();
        // Tell the host we are leaving. Without this it only notices the
        // missing heartbeats 6 s later — until then it keeps whatever
        // modifiers capture left pressed and shows "connected" in the tray.
        // On `Disconnect` it releases all keys, kills a leftover shell and
        // goes back to waiting for HELLO at once.
        if self.state == ConnectionState::Connected {
            let _ = self.outgoing_tx.send(Packet::new(Message::Disconnect, 0));
            // The writer thread drains the channel on its own; give it a
            // moment before process exit tears the threads down.
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_app() -> WireDeskApp {
        let (out_tx, _out_rx) = mpsc::channel();
        let (_ev_tx, ev_rx) = mpsc::channel();
        let (_tap_tx, tap_rx) = mpsc::channel();
        let swap_flag = Arc::new(AtomicBool::new(false));
        let tap_handle = TapHandle::for_test(out_tx.clone(), swap_flag.clone());
        let outgoing_cancel = Arc::new(AtomicBool::new(false));
        let incoming_cancel = Arc::new(AtomicBool::new(false));
        let cfg = ClientConfig {
            port: "/dev/null".into(),
            ..ClientConfig::default()
        };
        WireDeskApp::new(
            cfg,
            ev_rx,
            out_tx,
            tap_rx,
            tap_handle,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(true)),
            // receive_files (Task 8)
            Arc::new(AtomicBool::new(true)),
            // send_files (opt-in, default off — test uses off)
            Arc::new(AtomicBool::new(false)),
            swap_flag,
            outgoing_cancel,
            incoming_cancel,
            Arc::new(std::sync::Mutex::new(String::new())),
        )
    }

    #[test]
    fn chrome_shown_by_default() {
        let app = make_app();
        assert!(app.should_show_chrome());
    }

    #[test]
    fn port_picker_accepts_windows_com_ports_and_excludes_mac_tty_aliases() {
        assert!(visible_serial_port("COM3", true));
        assert!(visible_serial_port("COM19", true));
        assert!(visible_serial_port("/dev/cu.usbserial-140", false));
        assert!(!visible_serial_port("/dev/tty.usbserial-140", false));
    }

    #[test]
    fn transport_picker_only_offers_supported_transports() {
        for windows in [false, true] {
            let choices = transport_choices(windows);
            for key in ["serial", "bluetooth", "rfcomm"] {
                let (resolved, _) = crate::config::resolve_transport(key, windows);
                assert_eq!(choices.iter().any(|(id, _)| *id == key), key == resolved);
            }
        }
    }

    #[test]
    fn capture_hint_and_transport_status_match_the_running_client() {
        let mut app = make_app();
        let original = app.transport_labels.current(app.using_serial).to_owned();
        app.pending_config.transport = "rfcomm".into();
        assert_eq!(app.transport_labels.current(app.using_serial), original);
        assert_ne!(transport_label(&app.pending_config), original);
        app.toggle_capture();
        let shortcut = if cfg!(windows) { "Ctrl+Esc" } else { "Cmd+Esc" };
        assert!(app.status_msg.contains(shortcut));
    }

    #[test]
    fn serial_fallback_and_reconnect_use_the_ports_and_peers_from_startup() {
        for transport in ["rfcomm", "bluetooth"] {
            let mut cfg = ClientConfig {
                transport: transport.into(),
                port: "COM7".into(),
                ..ClientConfig::default()
            };
            let labels = TransportLabels::new(&cfg);
            let original = transport_label(&cfg);
            cfg.port = "COM8".into();
            cfg.transport = "serial".into();
            assert_eq!(labels.current(false), original);
            assert_eq!(labels.current(true), "Serial: COM7");
            assert_ne!(labels.current(true), transport_label(&cfg));
            assert_eq!(labels.current(false), original);
        }
    }

    #[test]
    fn release_hotkey_switches_hook_to_passive_in_the_same_frame() {
        let mut app = make_app();
        let (tx, rx) = mpsc::channel();
        app.tap_events_rx = Some(rx);
        app.capturing = true;
        app.state = ConnectionState::Connected;
        app.tap_handle.as_ref().unwrap().enable();
        app.dock_icon_apply_count = 4;
        app.offscreen_check = None;
        app.permission_granted = false; // no native settings UI in this headless frame
        tx.send(TapEvent::ReleaseCapture).unwrap();
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let mut input = egui::RawInput::default();
        input
            .viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap()
            .focused = Some(true);
        let _ = ctx.run(input, |ctx| {
            eframe::App::update(&mut app, ctx, &mut frame);
            assert!(!app.capturing);
            let tap = app.tap_handle.as_ref().unwrap();
            assert!(!tap.is_enabled());
            assert!(tap.is_passive());
        });
    }

    #[test]
    fn static_window_leaves_a_nonzero_pause_after_egui_frame_prediction() {
        let app = make_app();
        for focused in [true, false] {
            let ctx = egui::Context::default();
            let mut delay = Duration::ZERO;
            // egui deliberately repaints the first frames immediately.
            for _ in 0..5 {
                let output = ctx.run(egui::RawInput::default(), |ctx| {
                    ctx.request_repaint_after(app.repaint_interval(Some(focused), false));
                });
                delay = output.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
            }
            assert!(
                delay > Duration::ZERO,
                "continuous repaint, focused={focused}"
            );
            assert!(delay <= Duration::from_millis(100));
        }
    }

    #[test]
    fn background_fullscreen_pauses_redraw_and_resumes_capture_on_focus() {
        let mut app = make_app();
        app.state = ConnectionState::Connected;
        app.capturing = true;
        app.fullscreen = true;
        app.dock_icon_apply_count = 4;
        app.offscreen_check = None;
        app.permission_granted = false;
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let mut time = 0.0;
        for focused in [true, false, true] {
            // Let egui's startup repaints and animations settle.
            let mut delay = Duration::ZERO;
            for _ in 0..12 {
                time += 0.1;
                let mut input = egui::RawInput {
                    focused,
                    time: Some(time),
                    ..Default::default()
                };
                let viewport = input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap();
                viewport.focused = Some(focused);
                // Borderless windows aren't reported as native fullscreen.
                viewport.fullscreen = Some(false);
                // Avoid changing the native window level or polling permissions.
                app.above_menu_bar = focused;
                app.last_perm_check = Instant::now();
                let output = ctx.run(input, |ctx| {
                    eframe::App::update(&mut app, ctx, &mut frame);
                });
                delay = output.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
                assert!(app.capturing && app.fullscreen);
                let tap = app.tap_handle.as_ref().unwrap();
                assert_eq!(tap.is_enabled(), focused);
                assert!(!tap.is_passive());
            }
            if !focused {
                assert!(delay > Duration::ZERO, "continuous background redraw");
                assert!(delay <= Duration::from_millis(100));
            }
        }
    }

    #[test]
    fn background_timer_respects_desktop_and_window_transitions() {
        let mut app = make_app();
        let fast = Duration::from_millis(16);
        for (capturing, fullscreen) in [(false, false), (true, false), (false, true), (true, true)]
        {
            app.capturing = capturing;
            app.fullscreen = fullscreen;
            assert_eq!(app.repaint_interval(None, false), fast);
            let active = if capturing || fullscreen {
                fast
            } else {
                Duration::from_millis(50)
            };
            assert_eq!(app.repaint_interval(Some(true), false), active);
            assert_eq!(
                app.repaint_interval(Some(false), false),
                Duration::from_millis(100)
            );
            assert_eq!(app.repaint_interval(Some(false), true), fast);
            app.fullscreen_cmd_at = Some(Instant::now());
            assert_eq!(app.repaint_interval(Some(false), false), fast);
            app.fullscreen_cmd_at = None;
            app.pending_position_restore = Some(PendingRestore {
                pos: egui::Pos2::ZERO,
                size: egui::vec2(640.0, 480.0),
                next_at: Instant::now(),
                attempts: 0,
            });
            assert_eq!(app.repaint_interval(Some(false), false), fast);
            app.pending_position_restore = None;
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn desktop_capture_waits_for_visible_frame_and_never_reengages_after_release() {
        let mut app = make_app();
        app.fullscreen = true;
        app.desktop_fullscreen = true;
        app.desktop_capture_pending = true;
        app.permission_granted = true;
        app.state = ConnectionState::Connected;
        app.reconcile_desktop_capture(false);
        assert!(!app.capturing);
        assert!(app.desktop_capture_pending);
        app.reconcile_desktop_capture(true);
        assert!(app.capturing);
        app.toggle_capture();
        app.reconcile_desktop_capture(true);
        assert!(!app.capturing);
        app.desktop_capture_pending = true;
        app.stop_desktop_fullscreen();
        app.reconcile_desktop_capture(true);
        assert!(!app.capturing);
        assert!(!app.desktop_capture_pending);
    }

    #[test]
    fn capturing_hides_chrome() {
        let mut app = make_app();
        app.capturing = true;
        assert!(!app.should_show_chrome());
    }

    #[test]
    fn app_constructs_without_shell_panel_state() {
        // The GUI shell-panel was removed (interactive `wd` now runs over the
        // socket relay). This guards that the app still constructs and renders
        // its chrome without any shell-panel fields — the update loop no longer
        // references shell_open/shell_output/shell_input/shell_kind, and the
        // reduced `TransportEvent` set (no Shell* variants) compiles.
        let app = make_app();
        assert!(app.should_show_chrome());
    }

    #[test]
    fn fullscreen_hides_chrome() {
        let mut app = make_app();
        app.fullscreen = true;
        assert!(!app.should_show_chrome());
    }

    #[test]
    fn permission_state_initialized() {
        // Construct app — permission_granted reflects current TCC state.
        // We don't assert true/false (depends on tester's permission), just
        // that the field exists and is a bool.
        let app = make_app();
        let _: bool = app.permission_granted;
    }

    #[test]
    fn connection_state_display_human_readable() {
        // Display impl is shown in the UI; assert exact strings to catch
        // accidental changes (e.g. translator regressions, copy-paste typos).
        let cases = [
            (ConnectionState::Disconnected, "Not connected"),
            (ConnectionState::Connecting, "Connecting…"),
            (ConnectionState::Connected, "Connected"),
            (ConnectionState::Reconnecting, "Reconnecting…"),
        ];
        for (state, expected) in cases {
            assert_eq!(format!("{state}"), expected, "Display for {state:?}");
        }
    }

    #[test]
    fn status_text_for_each_state() {
        // Pure helper — no UI/IO. Asserts the exact human-readable strings
        // shown in the chrome status row so accidental copy-paste / format
        // drift fails fast.
        let mut app = make_app();

        // Disconnected without a reason — generic fallback.
        app.state = ConnectionState::Disconnected;
        app.status_msg = "ready".into();
        assert_eq!(app.status_text(), "Not connected");

        // Disconnected with a transport reason — propagates to the user.
        app.status_msg = "disconnected: serial: device busy".into();
        assert_eq!(app.status_text(), "Disconnected: serial: device busy");

        // Connecting — current spec uses ellipsis (…).
        app.state = ConnectionState::Connecting;
        assert_eq!(app.status_text(), "Connecting…");

        // Reconnecting — embeds the 1-based attempt counter.
        app.state = ConnectionState::Reconnecting;
        app.reconnect_attempt = 3;
        assert_eq!(app.status_text(), "Reconnecting… (attempt 3)");

        // Wording rule: cold start (never connected) shows Connecting,
        // any later supervisor cycle is a true Reconnecting.
        assert_eq!(reconnect_state(false), ConnectionState::Connecting);
        assert_eq!(reconnect_state(true), ConnectionState::Reconnecting);

        // Connected — embeds host name and resolution.
        app.state = ConnectionState::Connected;
        app.host_name = "win-host".into();
        app.screen_w = 2560;
        app.screen_h = 1440;
        assert_eq!(app.status_text(), "Connected to win-host (2560×1440)");
    }

    #[test]
    fn permission_steps_has_four_steps() {
        assert_eq!(permission_steps().len(), 4);
    }

    #[test]
    fn borderless_fullscreen_is_not_dropped_by_a_false_report() {
        // The regression this guards: winit reports `false` for the whole
        // time we are in a borderless fullscreen, because we never asked it
        // for a native one. Following that report exits fullscreen — which
        // is what happened ~2 s after every Cmd+Enter.
        assert_eq!(decide_fullscreen_sync(true, false, false), None);
    }

    #[test]
    fn native_fullscreen_still_follows_the_os() {
        // Green button / ⌃⌘F / Mission Control leaving a *native*
        // fullscreen must still be noticed.
        assert_eq!(decide_fullscreen_sync(true, false, true), Some(false));
    }

    #[test]
    fn fullscreen_entered_outside_the_app_is_adopted() {
        // Whichever kind we think we are in, a reported `true` while we
        // believe we are windowed means someone else put us there.
        assert_eq!(decide_fullscreen_sync(false, true, false), Some(true));
        assert_eq!(decide_fullscreen_sync(false, true, true), Some(true));
    }

    #[test]
    fn agreeing_states_are_never_events() {
        for native in [false, true] {
            assert_eq!(decide_fullscreen_sync(true, true, native), None);
            assert_eq!(decide_fullscreen_sync(false, false, native), None);
        }
    }

    #[test]
    fn only_focused_borderless_fullscreen_sits_above_the_menu_bar() {
        assert!(wants_above_menu_bar(true, false, true));
        // Unfocused: drop back so Cmd+Tab reveals what the window covers.
        assert!(!wants_above_menu_bar(true, false, false));
    }

    #[test]
    fn windowed_or_native_never_raises_the_level() {
        for focused in [false, true] {
            // Windowed — an ordinary window, whatever the focus.
            assert!(!wants_above_menu_bar(false, false, focused));
            assert!(!wants_above_menu_bar(false, true, focused));
            // Native fullscreen manages its own Space and menu bar.
            assert!(!wants_above_menu_bar(true, true, focused));
        }
    }

    fn mon(x: f32, y: f32, w: f32, h: f32) -> monitor::MonitorInfo {
        monitor::MonitorInfo {
            index: 0,
            name: "Test".to_string(),
            frame: egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(w, h)),
        }
    }

    #[test]
    fn restore_landed_accepts_exact_match() {
        assert!(restore_landed(
            egui::pos2(1375.0, 823.0),
            egui::pos2(1375.0, 823.0)
        ));
    }

    #[test]
    fn restore_landed_tolerates_appkit_clamping() {
        // AppKit nudges windows out from under the menu bar, so the origin
        // we asked for and the one we get back differ by a few points on a
        // perfectly successful restore.
        assert!(restore_landed(
            egui::pos2(1375.0, 838.0),
            egui::pos2(1375.0, 823.0)
        ));
    }

    #[test]
    fn restore_landed_rejects_wrong_display() {
        // The bug this guards: the window comes back on the fullscreen
        // display instead of the one it was opened on. Thousands of points
        // away must never read as "landed".
        assert!(!restore_landed(
            egui::pos2(2560.0, 146.0),
            egui::pos2(1375.0, 823.0)
        ));
    }

    #[test]
    fn restore_landed_rejects_vertical_miss() {
        assert!(!restore_landed(
            egui::pos2(1375.0, 1200.0),
            egui::pos2(1375.0, 823.0)
        ));
    }

    #[test]
    fn geometry_invalid_config_does_not_rearm_timer_without_a_move() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client.toml");
        std::fs::write(&path, "port = [").unwrap();
        let mut tracker = GeometryTracker::default();
        let mut edits = ClientConfig {
            port: "COM19".into(),
            ..Default::default()
        };
        let start = Instant::now();
        let rect = (10., 20., 520., 760.);
        let save = |x, y, w, h| crate::config::save_window_geometry_to(&path, x, y, w, h);
        assert_eq!(tracker.observe(rect, start), Some(GEOMETRY_SETTLE));
        let end = start + GEOMETRY_SETTLE;
        assert_eq!(tracker.observe(rect, end), Some(Duration::ZERO));
        tracker.flush(&mut edits, save);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "port = [");
        assert_eq!(tracker.observe(rect, end + GEOMETRY_SETTLE), None);
        assert_eq!(
            tracker.restore_target(),
            Some((egui::pos2(10., 20.), egui::vec2(520., 760.)))
        );
        assert_eq!(crate::config::restore_window_geometry(&edits), Some(rect));

        // Once the file is repaired, a move can save again. Pending Settings
        // edits stay local until the user actually presses Save.
        std::fs::write(&path, "port = 'COM7'").unwrap();
        let moved = (-35., 40., 520., 760.);
        let later = end + GEOMETRY_SETTLE * 2;
        assert_eq!(tracker.observe(moved, later), Some(GEOMETRY_SETTLE));
        assert_eq!(
            tracker.observe(moved, later + GEOMETRY_SETTLE),
            Some(Duration::ZERO)
        );
        tracker.flush(&mut edits, save);
        let saved = ClientConfig::load_from(&path);
        assert_eq!(saved.port, "COM7");
        assert_eq!(crate::config::restore_window_geometry(&saved), Some(moved));
        edits.save_to(&path).unwrap();
        let saved = ClientConfig::load_from(&path);
        assert_eq!(saved.port, "COM19");
        assert_eq!(crate::config::restore_window_geometry(&saved), Some(moved));
    }

    #[test]
    fn geometry_explicit_save_includes_move_before_settle_timer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client.toml");
        let mut tracker = GeometryTracker::default();
        let mut edits = ClientConfig::default();
        let rect = (-37., 20., 520., 760.);
        let start = Instant::now();
        tracker.observe(rect, start);
        tracker.take_pending(&mut edits);
        edits.save_to(&path).unwrap();
        let saved = ClientConfig::load_from(&path);
        assert_eq!(crate::config::restore_window_geometry(&saved), Some(rect));
        assert_eq!(tracker.observe(rect, start + GEOMETRY_SETTLE), None);
        tracker.flush(&mut edits, |_, _, _, _| panic!("already saved"));
    }

    #[test]
    fn geometry_reset_cancels_an_earlier_move_even_before_the_timer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client.toml");
        let rect = (10., 20., 520., 760.);
        let start = Instant::now();
        for already_saved in [true, false] {
            let mut tracker = GeometryTracker::default();
            let mut edits = ClientConfig::default();
            tracker.observe(rect, start);
            if already_saved {
                tracker.take_pending(&mut edits);
            }
            tracker.reset_settings(&mut edits);
            tracker.take_pending(&mut edits);
            edits.save_to(&path).unwrap();
            let saved = ClientConfig::load_from(&path);
            assert_eq!(crate::config::restore_window_geometry(&saved), None);
            assert_eq!(tracker.observe(rect, start + GEOMETRY_SETTLE), None);
            tracker.flush(&mut edits, |_, _, _, _| panic!("reset was undone"));
            assert_eq!(
                tracker.observe((44., 55., 520., 760.), start + GEOMETRY_SETTLE),
                Some(GEOMETRY_SETTLE)
            );
        }
    }

    #[test]
    fn geometry_exit_flushes_only_the_last_pending_move_once() {
        let mut tracker = GeometryTracker::default();
        let mut edits = ClientConfig::default();
        let start = Instant::now();
        let rect = (10., 20., 520., 760.);
        let moved = (50., 60., 520., 760.);
        tracker.observe(rect, start);
        tracker.observe(moved, start);
        let mut writes = Vec::new();
        let mut save = |x, y, w, h| {
            writes.push((x, y, w, h));
            Ok(())
        };
        tracker.flush(&mut edits, &mut save);
        tracker.flush(&mut edits, &mut save);
        assert_eq!(writes, [moved]);
        assert_eq!(tracker.observe(rect, start), Some(GEOMETRY_SETTLE));
        assert_eq!(tracker.observe(moved, start), None);
        tracker.flush(&mut edits, |_, _, _, _| panic!("cancelled move"));
    }

    #[test]
    fn geometry_changed_treats_missing_as_changed() {
        assert!(geometry_changed(None, (0.0, 0.0, 520.0, 760.0)));
    }

    #[test]
    fn geometry_changed_ignores_subpixel_jitter() {
        // AppKit reports fractional points on scaled displays; a 0.4pt
        // drift must not trigger a config write.
        let prev = Some((100.0, 200.0, 520.0, 760.0));
        assert!(!geometry_changed(prev, (100.4, 199.7, 520.0, 760.2)));
    }

    #[test]
    fn geometry_changed_detects_real_move() {
        let prev = Some((100.0, 200.0, 520.0, 760.0));
        assert!(geometry_changed(prev, (900.0, 200.0, 520.0, 760.0)));
    }

    #[test]
    fn geometry_changed_detects_resize() {
        let prev = Some((100.0, 200.0, 520.0, 760.0));
        assert!(geometry_changed(prev, (100.0, 200.0, 680.0, 760.0)));
    }

    #[test]
    fn window_on_a_monitor_is_not_offscreen() {
        let monitors = vec![mon(0.0, 0.0, 1920.0, 1080.0)];
        let rect = egui::Rect::from_min_size(egui::pos2(200.0, 100.0), egui::vec2(520.0, 760.0));
        assert!(!window_is_offscreen(rect, &monitors));
    }

    #[test]
    fn window_on_unplugged_second_monitor_is_offscreen() {
        // Closed on a display at x=1920; came back with only the built-in.
        let monitors = vec![mon(0.0, 0.0, 1920.0, 1080.0)];
        let rect = egui::Rect::from_min_size(egui::pos2(2400.0, 300.0), egui::vec2(520.0, 760.0));
        assert!(window_is_offscreen(rect, &monitors));
    }

    #[test]
    fn window_mostly_off_but_grabbable_is_not_offscreen() {
        // A window hanging off the right edge with a title-bar-sized sliver
        // still visible is reachable — leave it where the user put it.
        let monitors = vec![mon(0.0, 0.0, 1920.0, 1080.0)];
        let rect = egui::Rect::from_min_size(egui::pos2(1700.0, 300.0), egui::vec2(520.0, 760.0));
        assert!(!window_is_offscreen(rect, &monitors));
    }

    #[test]
    fn window_with_hairline_overlap_is_offscreen() {
        // 20pt of the window peeking in is not enough to grab.
        let monitors = vec![mon(0.0, 0.0, 1920.0, 1080.0)];
        let rect = egui::Rect::from_min_size(egui::pos2(1900.0, 300.0), egui::vec2(520.0, 760.0));
        assert!(window_is_offscreen(rect, &monitors));
    }

    #[test]
    fn empty_monitor_list_never_reports_offscreen() {
        // No display info (non-macOS build, or enumerated too early) — never
        // teleport a window on the strength of no data.
        let rect = egui::Rect::from_min_size(egui::pos2(9000.0, 9000.0), egui::vec2(520.0, 760.0));
        assert!(!window_is_offscreen(rect, &[]));
    }

    #[test]
    fn window_spanning_two_monitors_is_not_offscreen() {
        let monitors = vec![
            mon(0.0, 0.0, 1920.0, 1080.0),
            mon(1920.0, 0.0, 2560.0, 1440.0),
        ];
        let rect = egui::Rect::from_min_size(egui::pos2(1800.0, 200.0), egui::vec2(520.0, 760.0));
        assert!(!window_is_offscreen(rect, &monitors));
    }

    #[test]
    fn permission_steps_first_mentions_system_settings() {
        assert!(permission_steps()[0].contains("System Settings"));
    }

    #[test]
    fn format_progress_active() {
        // Mid-transfer. KB rounding via integer division, percentage as
        // floor((cur*100)/total). 340 KiB / 780 KiB ≈ 43.5% → 43%.
        // Codex C4: label is "Sending clipboard" (generic) — "image" was
        // wrong for text transfers and confused users.
        let s = format_progress("Sending clipboard", 340 * 1024, 780 * 1024).expect("active");
        assert!(
            s.contains("Sending clipboard"),
            "action prefix missing: {s}"
        );
        assert!(s.contains("340"), "current KB missing: {s}");
        assert!(s.contains("780"), "total KB missing: {s}");
        assert!(s.contains("43%"), "percentage missing: {s}");
    }

    #[test]
    fn format_progress_idle() {
        // total == 0 → no progress to show.
        assert!(format_progress("Sending clipboard", 0, 0).is_none());
        // total == 0 with stale `current` from a prior transfer should also
        // hide — the writer thread should already have zeroed both, but
        // belt-and-braces against ordering races.
        assert!(format_progress("Sending clipboard", 256, 0).is_none());
    }

    #[test]
    fn format_progress_complete() {
        // Boundary: cur == total exactly → 100%.
        let s = format_progress("Receiving clipboard", 1024, 1024).expect("active");
        assert!(s.contains("100%"), "expected 100% at boundary: {s}");
    }

    #[test]
    fn format_progress_clamps_overshoot() {
        // Defensive: if `current` somehow exceeds `total` (atomic ordering
        // race in tests), don't render >100%.
        let s = format_progress("Sending clipboard", 2048, 1024).expect("active");
        assert!(s.contains("100%"), "overshoot must clamp to 100%: {s}");
    }

    #[test]
    fn format_progress_sub_kb_uses_bytes() {
        // Codex iter3 E5: a short Cmd+C (e.g. 50-byte string) used to
        // render as "0/0 KB" because of integer division. Now totals
        // under 1 KiB render in raw bytes.
        let s = format_progress("Sending clipboard", 25, 50).expect("active");
        assert!(s.contains("25/50 B"), "expected raw bytes for sub-KB: {s}");
        assert!(s.contains("50%"), "percentage missing: {s}");
        assert!(!s.contains("KB"), "must not say KB for sub-KB total: {s}");
    }

    #[test]
    fn format_progress_exactly_1kb_uses_kb() {
        // Boundary: total == 1024 → KB units (the `< 1024` predicate).
        let s = format_progress("Sending clipboard", 512, 1024).expect("active");
        assert!(s.contains("KB"), "1 KiB total must use KB units: {s}");
        assert!(s.contains("0/1 KB"), "expected 0/1 KB at 512/1024: {s}");
    }

    #[test]
    fn progress_ratio_idle_returns_none() {
        assert!(progress_ratio(0, 0).is_none());
        assert!(progress_ratio(256, 0).is_none());
    }

    #[test]
    fn progress_ratio_active_in_unit_range() {
        let r = progress_ratio(256, 1024).expect("active");
        assert!((r - 0.25).abs() < f32::EPSILON, "expected 0.25, got {r}");
    }

    #[test]
    fn progress_ratio_complete_is_one() {
        let r = progress_ratio(1024, 1024).expect("active");
        assert!((r - 1.0).abs() < f32::EPSILON, "expected 1.0, got {r}");
    }

    #[test]
    fn progress_ratio_overshoot_clamped() {
        let r = progress_ratio(2048, 1024).expect("active");
        assert!(
            (r - 1.0).abs() < f32::EPSILON,
            "overshoot must clamp to 1.0, got {r}"
        );
    }

    #[test]
    fn capture_or_fullscreen_each_hides() {
        let mut app = make_app();
        app.capturing = true;
        app.fullscreen = false;
        assert!(!app.should_show_chrome());
        app.capturing = false;
        app.fullscreen = true;
        assert!(!app.should_show_chrome());
        app.capturing = true;
        app.fullscreen = true;
        assert!(!app.should_show_chrome());
        app.capturing = false;
        app.fullscreen = false;
        assert!(app.should_show_chrome());
    }

    #[test]
    fn outgoing_action_label_empty_falls_back_to_generic() {
        // Task 7d: idle slot → generic "Sending clipboard" label is
        // unchanged from text/image transfers. Backward-compat for
        // existing UI screenshots and the test suite.
        assert_eq!(outgoing_action_label(""), "Sending clipboard");
    }

    #[test]
    fn status_line_renders_filename() {
        // Task 7d (status_line_renders_filename): non-empty slot →
        // "Sending file 'X.pdf' — N/M bytes (P%)" verbatim with the brief's
        // single-quote wrapping.
        let action = outgoing_action_label("contract.pdf");
        assert_eq!(action, "Sending file 'contract.pdf'");
        let line = format_progress(&action, 340 * 1024, 780 * 1024).expect("active");
        assert!(
            line.contains("Sending file 'contract.pdf'"),
            "label: {line}"
        );
        assert!(line.contains("340"), "current KB: {line}");
        assert!(line.contains("780"), "total KB: {line}");
        assert!(line.contains("43%"), "percent: {line}");
    }
}
