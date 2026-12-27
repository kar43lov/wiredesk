//! Tray icon + popup menu for the Windows host.
//!
//! Three embedded PNG variants (`assets/tray-{green,yellow,gray}.png`) map
//! to the three `SessionStatus` colors. Right-click pops up Show Settings
//! / Open Logs / Quit.

use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;
use std::sync::Mutex;

use native_windows_gui as nwg;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Shell::{Shell_NotifyIconGetRect, NOTIFYICONIDENTIFIER};
use windows::Win32::UI::WindowsAndMessaging::SetTimer;

use crate::session_thread::SessionStatus;
use crate::ui::icons::{self, ICON_GRAY_BYTES, ICON_GREEN_BYTES, ICON_YELLOW_BYTES};
use crate::ui::status_bridge::StatusState;

const TRAY_CHECK_TIMER: u32 = 0x5744_5449;
const TRAY_CHECK_MS: u32 = 5_000;
// Explorer can retain the first tooltip as the accessible name of the
// application. A connection status here would outlive the session.
const TRAY_NAME: &str = "WireDesk Host";

fn registered(owner: HWND) -> bool {
    // nwg 1.0.13 identifies the icon by the parent HWND and uID 0.
    // A hidden icon also counts. Its position is up to Explorer.
    let id = NOTIFYICONIDENTIFIER {
        cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: owner,
        ..Default::default()
    };
    // SAFETY: the owner lives on this thread and the identifier is valid for the call.
    unsafe { Shell_NotifyIconGetRect(&id) }.is_ok()
}

#[derive(Default)]
pub struct TrayUi {
    pub tray: nwg::TrayNotification,
    // Drop the icon before destroying its owner (which also destroys the timer).
    pub window: nwg::MessageWindow,
    pub menu: nwg::Menu,
    pub menu_show_settings: nwg::MenuItem,
    pub menu_open_logs: nwg::MenuItem,
    pub menu_restart: nwg::MenuItem,
    pub menu_separator: nwg::MenuSeparator,
    pub menu_quit: nwg::MenuItem,

    pub icon_green: nwg::Bitmap,
    pub icon_yellow: nwg::Bitmap,
    pub icon_gray: nwg::Bitmap,

    log_dir: PathBuf,
}

impl TrayUi {
    pub fn build(log_dir: PathBuf) -> Result<Rc<Self>, nwg::NwgError> {
        let mut me = Self {
            log_dir,
            ..Default::default()
        };
        {
            let s = &mut me;

            nwg::MessageWindow::builder().build(&mut s.window)?;

            // Build all three icons up front so update_status() is a quick
            // pointer swap. The PNGs are tiny (≤ 500 B each).
            nwg::Bitmap::builder()
                .source_bin(Some(ICON_GREEN_BYTES))
                .strict(true)
                .build(&mut s.icon_green)?;
            nwg::Bitmap::builder()
                .source_bin(Some(ICON_YELLOW_BYTES))
                .strict(true)
                .build(&mut s.icon_yellow)?;
            nwg::Bitmap::builder()
                .source_bin(Some(ICON_GRAY_BYTES))
                .strict(true)
                .build(&mut s.icon_gray)?;

            // Initial state: gray (disconnected).
            // TrayNotification needs an Icon, but Bitmap suffices for the
            // tip image; we read the Icon from the bitmap via reinterpret.
            // Easier: use nwg::Icon directly built from the PNG bytes.
            let mut icon_gray = nwg::Icon::default();
            nwg::Icon::builder()
                .source_bin(Some(ICON_GRAY_BYTES))
                .strict(true)
                .build(&mut icon_gray)?;

            nwg::TrayNotification::builder()
                .parent(&s.window)
                .icon(Some(&icon_gray))
                .tip(Some(TRAY_NAME))
                .build(&mut s.tray)?;

            nwg::Menu::builder()
                .popup(true)
                .parent(&s.window)
                .build(&mut s.menu)?;

            nwg::MenuItem::builder()
                .text("Show Settings…")
                .parent(&s.menu)
                .build(&mut s.menu_show_settings)?;
            nwg::MenuItem::builder()
                .text("Open Logs")
                .parent(&s.menu)
                .build(&mut s.menu_open_logs)?;
            nwg::MenuItem::builder()
                .text("Restart")
                .parent(&s.menu)
                .build(&mut s.menu_restart)?;
            nwg::MenuSeparator::builder()
                .parent(&s.menu)
                .build(&mut s.menu_separator)?;
            nwg::MenuItem::builder()
                .text("Quit")
                .parent(&s.menu)
                .build(&mut s.menu_quit)?;
        }
        // Explorer may start after us or restart later. Message-only windows
        // miss TaskbarCreated broadcasts. A window timer needs no worker thread.
        let hwnd = HWND(me.window.handle.hwnd().unwrap().cast());
        if !registered(hwnd) {
            log::warn!("host tray icon missing at startup, will retry");
        }
        // SAFETY: our live window receives WM_TIMER on this UI thread, no callback.
        if unsafe { SetTimer(hwnd, TRAY_CHECK_TIMER as usize, TRAY_CHECK_MS, None) } == 0 {
            log::warn!("could not start host tray icon checks");
        }
        Ok(Rc::new(me))
    }

    pub fn on_timer(
        &self,
        handle: nwg::ControlHandle,
        last: &Mutex<StatusState>,
    ) -> Result<bool, nwg::NwgError> {
        let Some((owner, TRAY_CHECK_TIMER)) = handle.timer() else {
            return Ok(false);
        };
        let hwnd = HWND(owner.cast());
        if self.window.handle.hwnd() != Some(owner) || registered(hwnd) {
            return Ok(false);
        }
        let status = match last.lock() {
            Ok(state) => state.persistent.to_session_status(),
            Err(_) => return Ok(false),
        };
        let icon = icons::build_status_icon(&status)?;
        let mut retry = nwg::TrayNotification::default();
        nwg::TrayNotification::builder()
            .parent(&self.window)
            .icon(Some(&icon))
            .tip(Some(TRAY_NAME))
            .build(&mut retry)?;
        // Both wrappers refer to the SAME (HWND, uID). Keep self.tray as
        // the sole owner. Dropping a bound retry would send NIM_DELETE
        // even if the original icon only failed a transient lookup.
        retry.handle = nwg::ControlHandle::NoHandle;
        self.set_status_tip(&status);
        // nwg ignores the result of NIM_ADD. Retry on future ticks if needed.
        Ok(registered(hwnd))
    }

    fn set_status_tip(&self, status: &SessionStatus) {
        self.tray
            .set_tip(&format!("{TRAY_NAME} — {}", status.label()));
    }

    pub fn update_status(&self, status: &SessionStatus) -> Result<(), nwg::NwgError> {
        // `Notification` is transient — surface as a balloon and don't touch
        // the persistent icon/tooltip. Today only fires on "image too large".
        if let SessionStatus::Notification(msg) = status {
            self.tray.show(
                msg,
                Some("WireDesk"),
                Some(
                    nwg::TrayNotificationFlags::WARNING_ICON
                        | nwg::TrayNotificationFlags::LARGE_ICON,
                ),
                None,
            );
            return Ok(());
        }
        let icon = icons::build_status_icon(status)?;
        self.tray.set_icon(&icon);
        self.set_status_tip(status);
        Ok(())
    }

    /// Show the popup menu at the current cursor position. Hook this up to
    /// the `OnContextMenu` event for the tray.
    pub fn show_popup(&self) {
        let (x, y) = nwg::GlobalCursor::position();
        self.menu.popup(x, y);
    }

    /// Open the host log folder in Explorer. No-op (logs warning) if the
    /// directory cannot be opened.
    pub fn open_logs(&self) {
        if let Err(e) = Command::new("explorer").arg(&self.log_dir).spawn() {
            log::warn!("failed to spawn explorer for logs: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::status_bridge::PersistentStatus;
    use std::cell::Cell;
    use std::time::{Duration, Instant};
    use windows::Win32::UI::Shell::{Shell_NotifyIconW, NIM_DELETE, NOTIFYICONDATAW};

    #[test]
    #[ignore = "requires an interactive Windows desktop with Explorer"]
    fn restores_lost_icon_without_a_status_event() {
        nwg::init().unwrap();
        let tray = TrayUi::build(PathBuf::new()).unwrap();
        let owner = tray.window.handle.hwnd().unwrap();
        let hwnd = HWND(owner.cast());
        let timer = nwg::ControlHandle::Timer(owner, TRAY_CHECK_TIMER);
        let last = Rc::new(Mutex::new(StatusState {
            persistent: PersistentStatus::Connected("test".into()),
            pending_notification: Some("pending".into()),
        }));
        let restored = Rc::new(Cell::new(0));
        let handler = nwg::full_bind_event_handler(&tray.window.handle, {
            let tray = tray.clone();
            let last = last.clone();
            let restored = restored.clone();
            move |event, _, handle| {
                if event == nwg::Event::OnTimerTick && tray.on_timer(handle, &last).unwrap_or(false)
                {
                    restored.set(restored.get() + 1);
                }
            }
        });

        for expected in 1..=2 {
            assert!(registered(hwnd));
            assert!(!tray.on_timer(timer, &last).unwrap());
            let data = NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                ..Default::default()
            };
            // SAFETY: this test owns the message window and its single icon.
            assert!(unsafe { Shell_NotifyIconW(NIM_DELETE, &data) }.as_bool());
            assert!(!registered(hwnd));
            let other = nwg::ControlHandle::Timer(owner, TRAY_CHECK_TIMER + 1);
            assert!(!tray.on_timer(other, &last).unwrap());
            assert!(!registered(hwnd));

            let deadline = Instant::now() + Duration::from_millis(TRAY_CHECK_MS as u64 + 3_000);
            let count = restored.clone();
            let mut stopping = false;
            nwg::dispatch_thread_events_with_callback(move || {
                // nwg calls us once more after consuming WM_QUIT. Don't
                // leave a second quit message for the next recovery cycle.
                if !stopping && (count.get() == expected || Instant::now() >= deadline) {
                    stopping = true;
                    nwg::stop_thread_dispatch();
                }
                std::thread::sleep(Duration::from_millis(10));
            });
            assert_eq!(restored.get(), expected);
            assert!(registered(hwnd));
            assert_eq!(tray.tray.handle, nwg::ControlHandle::SystemTray(owner));
            assert_eq!(
                last.lock().unwrap().pending_notification.as_deref(),
                Some("pending")
            );
        }
        nwg::unbind_event_handler(&handler);
    }
}
