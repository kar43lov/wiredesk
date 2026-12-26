//! Windows autostart for the host.
//!
//! Two mechanisms, deliberately: a **logon task** in Task Scheduler with
//! "run with highest privileges", and the plain `HKCU\…\Run` value as a
//! fallback.
//!
//! The Run key alone is not enough, and that is why autostart went unused
//! for so long. Windows starts a `Run` entry with the *filtered* token, so
//! the host comes up unelevated — and an unelevated process cannot inject
//! input into a window that belongs to an elevated one (UIPI blocks
//! `SendInput` upward). The symptom is exactly what it looks like from the
//! Mac: most of the desktop reacts, and some windows quietly ignore every
//! click. A logon task registered with `HighestAvailable` starts the host
//! with the full token and no UAC prompt, which is the only way to get an
//! always-on host that can click everything.
//!
//! Creating that task needs elevation itself, so `enable` falls back to the
//! Run key when it cannot register one — better a host that starts
//! unelevated than one that does not start at all.
//!
//! On non-Windows targets everything here is a no-op so the rest of the
//! host code can call it unconditionally.

const APP_REG_NAME: &str = "WireDesk Host";
/// Task Scheduler name. Lives at the root of the task library, next to the
/// other third-party logon tasks.
#[cfg_attr(not(windows), allow(dead_code))]
const TASK_NAME: &str = "WireDesk Host";

/// Path of the running executable, unquoted — the form the scheduled task
/// stores and the form every comparison here uses.
pub fn expected_command() -> std::io::Result<String> {
    Ok(std::env::current_exe()?.display().to_string())
}

/// Strip one layer of surrounding double quotes, so a Run value
/// (`"C:\…\wiredesk-host.exe"`) compares equal to the same path taken out
/// of a scheduled task (`C:\…\wiredesk-host.exe`).
#[cfg_attr(not(windows), allow(dead_code))]
fn unquote(s: &str) -> String {
    let t = s.trim();
    t.strip_prefix('"')
        .and_then(|r| r.strip_suffix('"'))
        .unwrap_or(t)
        .to_string()
}

/// Startup only reconciles an opt-in. Removing an externally configured task
/// requires an explicit change to the checkbox.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Request {
    Startup,
    SaveChecked,
    Enable,
    Disable,
}

#[derive(Debug)]
struct LogonTask {
    command: String,
    installed: bool,
    enabled: bool,
    ready: bool,
}

#[derive(Debug, Eq, PartialEq)]
enum Change {
    Keep,
    EnableTask,
    Create,
    Replace,
    DeleteTask,
    DeleteRun,
}

fn same_command(left: &str, right: &str) -> bool {
    fn normalized(path: &str) -> String {
        let path = unquote(path).replace('/', r"\");
        path.strip_prefix(r"\\?\").unwrap_or(&path).to_lowercase()
    }
    normalized(left) == normalized(right)
}

/// An unreadable task must never be treated as a missing one. In particular
/// this prevents a second startup mechanism after a failed task query.
fn decide(
    request: Request,
    task: std::io::Result<Option<LogonTask>>,
    run: Option<&str>,
    expected: &str,
) -> std::io::Result<Change> {
    let task = task?;
    if request == Request::Disable {
        return Ok(if task.is_some() {
            Change::DeleteTask
        } else {
            Change::DeleteRun
        });
    }
    let Some(task) = task else {
        return Ok(
            if request == Request::Startup && run.is_some_and(|path| same_command(path, expected)) {
                Change::Keep
            } else {
                Change::Create
            },
        );
    };
    let same = same_command(&task.command, expected);
    if !task.enabled {
        // Respect a deliberate disable in Task Scheduler. Only an explicit
        // opt-in from the registered binary may re-enable this definition.
        if request == Request::Startup {
            return Ok(Change::Keep);
        }
        if request == Request::Enable && same && task.ready {
            return Ok(Change::EnableTask);
        }
        return Err(std::io::Error::other(
            "check the disabled WireDesk Host task in Task Scheduler",
        ));
    }
    if task.ready && (task.installed || same) {
        // Preserve the registered action, time limit and principal, including
        // when a developer happens to run another copy of this host.
        return Ok(if request != Request::Startup && run.is_some() {
            Change::DeleteRun
        } else {
            Change::Keep
        });
    }
    if task.installed {
        return Err(std::io::Error::other(
            "check the installed WireDesk Host logon task in Task Scheduler",
        ));
    }
    Ok(Change::Replace)
}

// --- Windows ---------------------------------------------------------------

#[cfg(windows)]
pub fn apply(request: Request) -> std::io::Result<()> {
    let expected = expected_command()?;
    let change = decide(
        request,
        registered_task(),
        run_value().as_deref(),
        &expected,
    )?;
    match change {
        Change::Keep => return Ok(()),
        Change::EnableTask => {
            // /Change /Enable keeps the principal, triggers and time limit.
            let out = schtasks(&["/Change", "/TN", TASK_NAME, "/Enable"])?;
            if !out.status.success() {
                return Err(std::io::Error::other(format!(
                    "schtasks /Change: {}",
                    console_text(&out.stderr, &out.stdout)
                )));
            }
            if !registered_task()?.is_some_and(|task| {
                task.enabled && task.ready && same_command(&task.command, &expected)
            }) {
                return Err(std::io::Error::other(
                    "could not verify the enabled logon task",
                ));
            }
            return delete_run_value();
        }
        Change::DeleteRun => return delete_run_value(),
        Change::DeleteTask => {
            delete_logon_task()?;
            return delete_run_value();
        }
        Change::Create | Change::Replace => {}
    }
    match create_logon_task(change == Change::Replace) {
        Ok(()) => {
            log::info!("autostart: elevated logon task '{TASK_NAME}' registered");
            if let Err(e) = delete_run_value() {
                log::warn!("autostart: logon task created but Run value lingers: {e}");
            }
            Ok(())
        }
        Err(e) => {
            // A task could appear between the first query and the failed create.
            if change != Change::Create || !can_fall_back(registered_task())? {
                return Err(std::io::Error::other(format!(
                    "could not update the existing WireDesk Host task ({e}). \
                     Check Task Scheduler or save again as administrator."
                )));
            }
            log::warn!(
                "autostart: no elevated logon task ({e}); falling back to the Run key. \
                 The host will start unelevated and will not be able to click \
                 windows of elevated applications."
            );
            set_run_value()
        }
    }
}

fn can_fall_back(task: std::io::Result<Option<LogonTask>>) -> std::io::Result<bool> {
    Ok(task?.is_none())
}

#[cfg(windows)]
pub fn initially_checked(configured: bool) -> std::io::Result<bool> {
    Ok(initial_selection(
        registered_task()?,
        configured,
        run_value().is_some(),
    ))
}

fn initial_selection(task: Option<LogonTask>, configured: bool, run: bool) -> bool {
    // A non-elevated task may still launch the host. It must remain visible
    // and removable even when it fails the requirements for a healthy task.
    run || task.map_or(configured, |t| t.enabled)
}

pub fn settings_request(previous: bool, desired: bool) -> Option<Request> {
    match (previous, desired) {
        (true, true) => Some(Request::SaveChecked),
        (false, true) => Some(Request::Enable),
        (true, false) => Some(Request::Disable),
        (false, false) => None,
    }
}

/// Run `schtasks.exe` with no console window flashing on the user's screen.
#[cfg(windows)]
fn schtasks(args: &[&str]) -> std::io::Result<std::process::Output> {
    use std::os::windows::process::CommandExt;
    /// `CREATE_NO_WINDOW`
    const NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("schtasks.exe")
        .args(args)
        .creation_flags(NO_WINDOW)
        .output()
}

#[cfg(windows)]
fn create_logon_task(replace: bool) -> std::io::Result<()> {
    // The path is quoted *inside* the `/TR` value, not just passed as one
    // argument. `schtasks` splits that value into a command and its
    // arguments at the first space, so an install under
    // `C:\Program Files\WireDesk\` would register `C:\Program` with
    // `Files\WireDesk\wiredesk-host.exe` as its argument - and that is
    // precisely where this belongs, since a build directory the user can
    // write to must not be the source of an elevated logon task.
    let exe = format!("\"{}\"", expected_command()?);
    // `/RL HIGHEST` is the whole point: the task runs with the full
    // administrator token, so input injection reaches elevated windows.
    // `/SC ONLOGON` + the default interactive-token principal means it
    // starts in the user's own desktop session, with no UAC prompt.
    // Never force-overwrite a task that appeared after a negative lookup.
    let mut args = vec![
        "/Create", "/TN", TASK_NAME, "/TR", &exe, "/SC", "ONLOGON", "/RL", "HIGHEST",
    ];
    if replace {
        args.push("/F");
    }
    let out = schtasks(&args)?;
    if out.status.success() {
        return Ok(());
    }
    Err(std::io::Error::other(format!(
        "schtasks /Create: {}",
        console_text(&out.stderr, &out.stdout)
    )))
}

#[cfg(windows)]
fn delete_logon_task() -> std::io::Result<()> {
    let out = schtasks(&["/Delete", "/TN", TASK_NAME, "/F"])?;
    if out.status.success() {
        return Ok(());
    }
    Err(std::io::Error::other(format!(
        "schtasks /Delete: {}",
        console_text(&out.stderr, &out.stdout)
    )))
}

/// GetTask reports a missing task by HRESULT, independent of the OS language.
/// A failure anywhere else (including Connect/GetFolder) is not evidence that
/// the name is free. Read typed properties instead of parsing schtasks XML.
#[cfg(windows)]
fn registered_task() -> std::io::Result<Option<LogonTask>> {
    use windows::core::{Interface, BSTR, HRESULT, VARIANT};
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, RPC_E_CHANGED_MODE, VARIANT_BOOL};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::System::TaskScheduler::{
        IExecAction, ITaskService, TaskScheduler, TASK_LOGON_INTERACTIVE_TOKEN,
        TASK_RUNLEVEL_HIGHEST, TASK_TRIGGER_LOGON,
    };

    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    // SAFETY: local COM pointers drop before the apartment guard. Pair both
    // S_OK and S_FALSE, but never uninitialize another caller's apartment.
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let _apartment = if init == RPC_E_CHANGED_MODE {
            None
        } else {
            init.ok()?;
            Some(Apartment)
        };
        let service: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
        let empty = VARIANT::default();
        service.Connect(&empty, &empty, &empty, &empty)?;
        let folder = service.GetFolder(&BSTR::from(r"\"))?;
        let task = match folder.GetTask(&BSTR::from(TASK_NAME)) {
            Ok(task) => task,
            Err(e) if e.code() == HRESULT::from_win32(ERROR_FILE_NOT_FOUND.0) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let definition = task.Definition()?;
        let actions = definition.Actions()?;
        let mut count = 0;
        actions.Count(&mut count)?;
        if count != 1 {
            return Err(std::io::Error::other("expected one WireDesk Host action"));
        }
        let exec: IExecAction = actions.get_Item(1)?.cast()?;
        let mut path = BSTR::new();
        exec.Path(&mut path)?;
        let command = String::try_from(path).map_err(std::io::Error::other)?;

        let principal = definition.Principal()?;
        let mut level = Default::default();
        let mut logon = Default::default();
        principal.RunLevel(&mut level)?;
        principal.LogonType(&mut logon)?;
        let triggers = definition.Triggers()?;
        triggers.Count(&mut count)?;
        let mut at_logon = false;
        for i in 1..=count {
            let trigger = triggers.get_Item(i)?;
            let mut kind = Default::default();
            let mut enabled = VARIANT_BOOL::default();
            trigger.Type(&mut kind)?;
            trigger.Enabled(&mut enabled)?;
            if kind == TASK_TRIGGER_LOGON && enabled.as_bool() {
                at_logon = true;
                break;
            }
        }
        let ready =
            at_logon && level == TASK_RUNLEVEL_HIGHEST && logon == TASK_LOGON_INTERACTIVE_TOKEN;
        checked_task(
            &command,
            &installed_command()?,
            task.Enabled()?.as_bool(),
            ready,
        )
        .map(Some)
    }
}

/// A system path is used only to veto a registration change, never to launch
/// a command obtained from the task or to select a new executable.
#[cfg(windows)]
fn installed_command() -> std::io::Result<String> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath, KF_FLAG_DEFAULT};

    // SAFETY: copy the system-owned NUL-terminated buffer and free it exactly once.
    let folder = unsafe {
        let raw = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None)?;
        let text = raw.to_string();
        CoTaskMemFree(Some(raw.0.cast()));
        text.map_err(std::io::Error::other)?
    };
    Ok(format!(r"{folder}\WireDesk\wiredesk-host.exe"))
}

fn checked_task(
    command: &str,
    installed: &str,
    enabled: bool,
    ready: bool,
) -> std::io::Result<LogonTask> {
    let command = unquote(command);
    if command.contains(['"', '\0'])
        || !command
            .rsplit(['\\', '/'])
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case("wiredesk-host.exe"))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "unexpected WireDesk Host task command",
        ));
    }
    Ok(LogonTask {
        installed: same_command(&command, installed),
        command,
        enabled,
        ready,
    })
}

/// Pick the message a failed `schtasks` run left behind — it writes to
/// stderr normally and to stdout in some locales.
#[cfg(windows)]
fn console_text(stderr: &[u8], stdout: &[u8]) -> String {
    let e = decode_console(stderr);
    if e.trim().is_empty() {
        decode_console(stdout).trim().to_string()
    } else {
        e.trim().to_string()
    }
}

/// Decode schtasks diagnostics. They are never used to detect a missing task.
#[cfg_attr(not(windows), allow(dead_code))]
fn decode_console(bytes: &[u8]) -> String {
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(windows)]
fn set_run_value() -> std::io::Result<()> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ,
    };

    // Quote the path so spaces in the path don't break parsing on launch.
    let value = format!("\"{}\"", expected_command()?);

    let subkey = encode_utf16(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let name = encode_utf16(APP_REG_NAME);
    let data = encode_utf16(&value);

    unsafe {
        let mut hkey = HKEY::default();
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        )
        .ok()
        .map_err(|e| std::io::Error::other(format!("RegOpenKeyExW: {e}")))?;

        let bytes = std::slice::from_raw_parts(
            data.as_ptr() as *const u8,
            data.len() * std::mem::size_of::<u16>(),
        );

        let result = RegSetValueExW(hkey, PCWSTR(name.as_ptr()), 0, REG_SZ, Some(bytes));
        let _ = RegCloseKey(hkey);
        result
            .ok()
            .map_err(|e| std::io::Error::other(format!("RegSetValueExW: {e}")))?;
    }
    Ok(())
}

#[cfg(windows)]
fn delete_run_value() -> std::io::Result<()> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE,
    };

    let subkey = encode_utf16(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let name = encode_utf16(APP_REG_NAME);

    unsafe {
        let mut hkey = HKEY::default();
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        )
        .ok()
        .map_err(|e| std::io::Error::other(format!("RegOpenKeyExW: {e}")))?;

        let result = RegDeleteValueW(hkey, PCWSTR(name.as_ptr()));
        let _ = RegCloseKey(hkey);

        match result {
            r if r.is_ok() => Ok(()),
            r if r == ERROR_FILE_NOT_FOUND => Ok(()), // already absent
            r => Err(std::io::Error::other(format!(
                "RegDeleteValueW: {:?}",
                r.to_hresult()
            ))),
        }
    }
}

#[cfg(windows)]
fn run_value() -> Option<String> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE,
        REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE,
    };

    let subkey = encode_utf16(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let name = encode_utf16(APP_REG_NAME);

    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_QUERY_VALUE,
            &mut hkey,
        )
        .is_err()
        {
            return None;
        }

        // First call sizes the buffer, second fills it.
        let mut kind = REG_VALUE_TYPE::default();
        let mut len: u32 = 0;
        let sized = RegQueryValueExW(
            hkey,
            PCWSTR(name.as_ptr()),
            None,
            Some(&mut kind),
            None,
            Some(&mut len),
        );
        if sized.is_err() || (kind != REG_SZ && kind != REG_EXPAND_SZ) || len == 0 {
            let _ = RegCloseKey(hkey);
            return None;
        }

        let mut buf = vec![0u8; len as usize];
        let read = RegQueryValueExW(
            hkey,
            PCWSTR(name.as_ptr()),
            None,
            Some(&mut kind),
            Some(buf.as_mut_ptr()),
            Some(&mut len),
        );
        let _ = RegCloseKey(hkey);
        if read.is_err() {
            return None;
        }
        buf.truncate(len as usize);
        Some(unquote(&decode_reg_sz(&buf)))
    }
}

/// Decode a `REG_SZ` payload: little-endian UTF-16 with an optional
/// trailing NUL, and possibly an odd trailing byte if the value was
/// written by something careless.
#[cfg_attr(not(windows), allow(dead_code))]
fn decode_reg_sz(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .take_while(|&u| u != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

#[cfg(windows)]
fn encode_utf16(s: &str) -> Vec<u16> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

// --- Non-Windows stubs ------------------------------------------------------

#[cfg(not(windows))]
pub fn apply(_request: Request) -> std::io::Result<()> {
    Ok(())
}

#[cfg(not(windows))]
pub fn initially_checked(_configured: bool) -> std::io::Result<bool> {
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    const INSTALLED: &str = r"C:\Program Files\WireDesk\wiredesk-host.exe";
    const LOCAL: &str = r"C:\dev\wiredesk-host.exe";

    fn task(path: &str, ready: bool) -> std::io::Result<Option<LogonTask>> {
        checked_task(path, INSTALLED, true, ready).map(Some)
    }

    /// Explicit, read-only check. Never overwrite or remove a real user's task,
    /// even if someone runs the entire ignored test suite.
    #[cfg(windows)]
    #[test]
    #[ignore = "requires a Windows host with an installed logon task"]
    fn windows_installed_task_is_readable() {
        let task = registered_task()
            .unwrap()
            .expect("expected a registered task");
        assert!(task.installed && task.ready && task.enabled);
        assert!(initially_checked(false).unwrap());
        assert_eq!(
            decide(Request::Startup, Ok(Some(task)), None, LOCAL).unwrap(),
            Change::Keep
        );
    }

    #[test]
    fn refresh_only_when_wanted_and_out_of_date() {
        use Request::Startup;
        assert_eq!(
            decide(Startup, Ok(None), None, LOCAL).unwrap(),
            Change::Create
        );
        assert_eq!(
            decide(Startup, task(LOCAL, true), None, LOCAL).unwrap(),
            Change::Keep
        );
        assert_eq!(
            decide(Startup, task(LOCAL, false), None, LOCAL).unwrap(),
            Change::Replace
        );
        assert_eq!(
            decide(Startup, task(LOCAL, true), None, INSTALLED).unwrap(),
            Change::Replace
        );
        assert_eq!(
            decide(Startup, Ok(None), Some(LOCAL), LOCAL).unwrap(),
            Change::Keep
        );
        assert_eq!(
            decide(Startup, Ok(None), Some(LOCAL), INSTALLED).unwrap(),
            Change::Create
        );
        // An explicit Save as admin can upgrade the Run fallback to a task.
        assert_eq!(
            decide(Request::Enable, Ok(None), Some(LOCAL), LOCAL).unwrap(),
            Change::Create
        );
    }

    #[test]
    fn startup_save_and_restart_keep_installed_task_from_other_copies() {
        for path in [
            INSTALLED,
            r#""c:\PROGRAM FILES\WireDesk\wiredesk-host.EXE""#,
            r"\\?\C:\Program Files\WireDesk\wiredesk-host.exe",
            "C:/Program Files/WireDesk/wiredesk-host.exe",
        ] {
            for request in [Request::Startup, Request::SaveChecked, Request::Enable] {
                for expected in [LOCAL, INSTALLED] {
                    assert_eq!(
                        decide(request, task(path, true), None, expected).unwrap(),
                        Change::Keep
                    );
                }
                assert!(decide(request, task(path, false), None, LOCAL).is_err());
            }
        }
        let other = r"C:\dev\Program Files\WireDesk\wiredesk-host.exe";
        assert_eq!(
            decide(Request::Startup, task(other, true), None, LOCAL).unwrap(),
            Change::Replace
        );
    }

    #[test]
    fn only_explicit_opt_in_from_the_installed_host_reenables_an_existing_task() {
        let disabled = || checked_task(INSTALLED, INSTALLED, false, true).map(Some);
        assert!(!initial_selection(disabled().unwrap(), true, false));
        assert!(initial_selection(
            task(INSTALLED, true).unwrap(),
            false,
            false
        ));
        assert!(initial_selection(None, true, false));
        assert!(initial_selection(None, false, true));
        assert_eq!(
            decide(Request::Startup, disabled(), None, INSTALLED).unwrap(),
            Change::Keep
        );
        assert!(decide(Request::SaveChecked, disabled(), None, INSTALLED).is_err());
        assert!(decide(Request::Enable, disabled(), None, LOCAL).is_err());
        assert_eq!(
            decide(Request::Enable, disabled(), None, INSTALLED).unwrap(),
            Change::EnableTask
        );
        let invalid = checked_task(INSTALLED, INSTALLED, false, false).map(Some);
        assert!(decide(Request::Enable, invalid, None, INSTALLED).is_err());
    }

    #[test]
    fn active_tasks_can_always_be_unchecked_even_without_highest_privileges() {
        for configured in [false, true] {
            for ready in [false, true] {
                for run in [false, true] {
                    let active = task(INSTALLED, ready).unwrap();
                    let checked = initial_selection(active, configured, run);
                    assert!(checked);
                    let request = settings_request(checked, false).unwrap();
                    assert_eq!(request, Request::Disable);
                    assert_eq!(
                        decide(request, task(INSTALLED, ready), run.then_some(LOCAL), LOCAL)
                            .unwrap(),
                        Change::DeleteTask
                    );
                }
            }
        }
        assert_eq!(settings_request(false, false), None);
        assert_eq!(settings_request(false, true), Some(Request::Enable));
        assert_eq!(settings_request(true, true), Some(Request::SaveChecked));
    }

    #[test]
    fn explicit_disable_and_duplicate_cleanup_are_distinct() {
        assert_eq!(
            decide(Request::Enable, task(INSTALLED, true), Some(LOCAL), LOCAL).unwrap(),
            Change::DeleteRun
        );
        assert_eq!(
            decide(Request::Disable, task(INSTALLED, true), None, LOCAL).unwrap(),
            Change::DeleteTask
        );
        assert_eq!(
            decide(Request::Disable, Ok(None), Some(LOCAL), LOCAL).unwrap(),
            Change::DeleteRun
        );
    }

    #[test]
    fn no_mutations_or_run_fallback_when_query_is_inconclusive() {
        use std::io::ErrorKind;
        for kind in [
            ErrorKind::PermissionDenied,
            ErrorKind::Other,
            ErrorKind::InvalidData,
        ] {
            for request in [
                Request::Startup,
                Request::SaveChecked,
                Request::Enable,
                Request::Disable,
            ] {
                assert_eq!(
                    decide(request, Err(kind.into()), None, LOCAL)
                        .unwrap_err()
                        .kind(),
                    kind
                );
            }
            assert!(can_fall_back(Err(kind.into())).is_err());
        }
        assert!(can_fall_back(Ok(None)).unwrap());
        assert!(!can_fall_back(task(INSTALLED, true)).unwrap());
        for command in ["", "  ", r#""C:\invalid"#, r"C:\other.exe", "bad\0path"] {
            assert!(decide(Request::Enable, task(command, true), None, LOCAL).is_err());
        }
    }

    #[test]
    fn quotes_are_stripped_so_both_mechanisms_compare_equal() {
        assert_eq!(unquote(r#""C:\a\b.exe""#), r"C:\a\b.exe");
        assert_eq!(unquote(r"C:\a\b.exe"), r"C:\a\b.exe");
        assert_eq!(unquote(r#"  "C:\a b\c.exe"  "#), r"C:\a b\c.exe");
        // A lone quote is not a pair — leave it be rather than mangle it.
        assert_eq!(unquote(r#""C:\a\b.exe"#), r#""C:\a\b.exe"#);
    }

    #[test]
    fn reg_sz_decodes_utf16_and_stops_at_nul() {
        let mut bytes: Vec<u8> = r"C:\a\b.exe"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        bytes.extend_from_slice(&[0, 0]); // trailing NUL
        bytes.extend_from_slice(&[0x41, 0x00]); // garbage past the NUL
        assert_eq!(decode_reg_sz(&bytes), r"C:\a\b.exe");
        assert_eq!(decode_reg_sz(&[]), "");
        // Odd trailing byte must not panic.
        assert_eq!(decode_reg_sz(&[0x41, 0x00, 0x42]), "A");
    }

    #[test]
    fn task_diagnostics_decode_utf16_and_plain_text() {
        let mut bytes = vec![0xFF, 0xFE];
        let text = "Задача не найдена";
        bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(decode_console(&bytes), text);
        assert_eq!(decode_console(b"task error"), "task error");
    }

    #[cfg(not(windows))]
    #[test]
    fn non_windows_stubs_dont_panic() {
        for request in [
            Request::Startup,
            Request::SaveChecked,
            Request::Enable,
            Request::Disable,
        ] {
            assert!(apply(request).is_ok());
        }
        assert!(!initially_checked(false).unwrap());
    }
}
