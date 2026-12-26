//! WireDesk Terminal — CLI shell-over-serial client.
//!
//! Opens a serial connection to a WireDesk Host, requests a shell, and bridges
//! the local terminal (stdin/stdout) with the remote shell. Designed to run
//! inside a real terminal emulator (Ghostty, iTerm, Terminal.app) where you
//! get scrollback, history, copy/paste, etc.
//!
//! Local hotkey: Ctrl+] — quit and restore terminal.

use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use clap::{CommandFactory, FromArgMatches, Parser};
use crossterm::terminal;
#[cfg(target_os = "macos")]
use std::path::Path;
use wiredesk_core::error::{Result, WireDeskError};
use wiredesk_exec_core::format_timeout_diagnostic;
#[cfg(target_os = "macos")]
use wiredesk_exec_core::ipc::{
    default_socket_path, read_response, write_connect, IpcConnect, IpcInteractiveOpen, IpcRequest,
    IpcResponse,
};
use wiredesk_protocol::message::{Message, VERSION};
use wiredesk_protocol::packet::Packet;
use wiredesk_transport::serial::SerialTransport;
use wiredesk_transport::transport::Transport;

mod resolve;
use resolve::ValueSource;

// Interactive `wd` over the GUI's Unix socket. Mac-only (the GUI + its
// `wd-exec.sock` live on macOS), mirroring the cfg-gated exec IPC above.
// Wired into `run()` via `try_interactive_socket` (Task 8).
#[cfg(target_os = "macos")]
mod ipc_transport;

const ESCAPE_BYTE: u8 = 0x1D; // Ctrl+]
/// Send Heartbeat once every two seconds while connected so the host
/// session loop's idle-timeout (6 s, see Session::HEARTBEAT_TIMEOUT_IDLE)
/// doesn't kick us off the moment the user pauses typing.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);
/// Wake-up granularity for the heartbeat thread's sleep loop. We need to
/// react to `stop=true` quickly on shutdown without busy-looping.
const HEARTBEAT_TICK: Duration = Duration::from_millis(100);

#[derive(Parser)]
#[command(
    name = "wiredesk-term",
    about = "WireDesk terminal — shell on Host over serial. Press Ctrl+] to quit."
)]
struct Args {
    /// Serial port (e.g., /dev/cu.usbserial-XXX on macOS, COM3 on Windows)
    #[arg(short, long, default_value = "/dev/cu.usbserial-120")]
    port: String,

    /// Baud rate
    #[arg(short, long, default_value = "115200")]
    baud: u32,

    /// Shell to launch on Host: "" (default), "powershell", "cmd", "bash"
    #[arg(short, long, default_value = "")]
    shell: String,

    /// Client display name
    #[arg(long, default_value = "wiredesk-term")]
    name: String,

    /// Run a single command non-interactively on the host shell,
    /// print clean stdout, exit with the command's exit code. When
    /// set, all the interactive bridge machinery (raw mode, stdin
    /// pump, cooked-mode line discipline) is skipped. The command
    /// itself comes as the *positional* COMMAND argument so the
    /// natural shape `wd --exec --ssh ALIAS "docker ps"` works
    /// without clap eating the next flag as `--exec`'s value.
    #[arg(long)]
    exec: bool,

    /// When --exec is set, first chain `ssh -tt ALIAS` on the host
    /// shell, wait for the remote prompt, and run COMMAND there.
    /// Strip remote MOTD / SSH banner from stdout so the agent sees
    /// only the command's output. Use OpenSSH ControlMaster in
    /// `~/.ssh/config` on the host for sub-second persistent SSH.
    #[arg(long, value_name = "ALIAS")]
    ssh: Option<String>,

    /// Seconds to wait for the sentinel before giving up and
    /// returning exit code 124 (the same convention as `timeout(1)`).
    /// Default 90 s covers worst-case 1 MB clipboard image transfer
    /// (~80 s on 11 KB/s wire) when running in IPC mode through a
    /// busy GUI client.
    #[arg(long, default_value = "90")]
    timeout: u64,

    /// Compress stdout via gzip+base64 (5-10x speedup for large text
    /// output). Opt-in: skip for binary output (no ratio gain) or
    /// short outputs (~0.5 s overhead). Both --ssh bash and host
    /// PowerShell paths are supported.
    #[arg(long)]
    compress: bool,

    /// Command to run when --exec is set. Ignored otherwise.
    #[arg(value_name = "COMMAND")]
    command: Option<String>,
}

/// `--port`/`--baud` count as "from the user" only when they came from the
/// command line or an env var — clap's own default value is a `ValueSource`
/// too (`DefaultValue`), and we don't want that to shadow auto-detection or
/// config.toml (see `resolve` module docs for the full priority order).
fn from_user(src: Option<clap::parser::ValueSource>) -> bool {
    matches!(
        src,
        Some(clap::parser::ValueSource::CommandLine) | Some(clap::parser::ValueSource::EnvVariable)
    )
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();

    let matches = Args::command().get_matches();
    let mut args = Args::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());

    let cli_port = from_user(matches.value_source("port")).then(|| args.port.clone());
    let cli_baud = from_user(matches.value_source("baud")).then_some(args.baud);

    let (toml_port, toml_baud) = resolve::load_toml_port_baud(&resolve::config_path());
    let detected = resolve::detect_target_ports();

    let (port, port_source) = resolve::resolve_port(cli_port, &detected, toml_port, &args.port);
    let (baud, baud_source) = resolve::resolve_baud(cli_baud, toml_baud, args.baud);
    args.port = port;
    args.baud = baud;

    match run(&args, port_source, baud_source) {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            // Make sure we always restore the terminal before printing the error.
            let _ = terminal::disable_raw_mode();
            eprintln!("\nwiredesk-term error: {e}");
            std::process::exit(1);
        }
    }
}

fn run(args: &Args, port_source: ValueSource, baud_source: ValueSource) -> Result<i32> {
    // Validate --exec / COMMAND coupling before opening serial — fast
    // fail with a clear message, no half-opened state.
    if args.exec && args.command.is_none() {
        return Err(WireDeskError::Input(
            "--exec requires a COMMAND positional argument, e.g. `wd --exec \"echo hello\"`".into(),
        ));
    }
    if !args.exec && args.command.is_some() {
        return Err(WireDeskError::Input(
            "COMMAND is only valid together with --exec".into(),
        ));
    }
    if args.ssh.is_some() && !args.exec {
        return Err(WireDeskError::Input(
            "--ssh is only valid together with --exec".into(),
        ));
    }

    // Mac-only: try the GUI's IPC socket first for `--exec` mode so
    // we can run in parallel with an active WireDesk.app instead of
    // contending for the serial port. Direct serial is safe only while
    // no part of the command has been submitted to the GUI.
    #[cfg(target_os = "macos")]
    if args.exec {
        let cmd = args.command.as_deref().expect("validated above");
        if let Some(code) = try_socket_first(
            &default_socket_path(),
            cmd,
            args.ssh.as_deref(),
            args.timeout,
            args.compress,
        ) {
            return Ok(code);
        }
        // Else: fall through to direct serial.
    }

    // Mac-only: interactive `wd` tries the GUI IPC socket first too, so a
    // streaming PTY can run in parallel with a live WireDesk.app (even during
    // active capture) instead of contending for the serial port. With no GUI it falls through to
    // the direct-serial path below. On the
    // IPC path the GUI relay originates the single `ShellOpenPty`, so this
    // returns before the shared `ShellOpenPty` send below ever runs.
    #[cfg(target_os = "macos")]
    if !args.exec {
        if let Some(code) = try_interactive_socket(&args.shell, &args.name)? {
            return Ok(code);
        }
    }

    if !args.exec {
        // Only call out where port/baud came from when at least one wasn't
        // explicit on the command line — if the user typed both flags
        // there's nothing to explain.
        if port_source != ValueSource::Cli || baud_source != ValueSource::Cli {
            eprintln!(
                "wiredesk-term: port via {}, baud via {}",
                port_source.label(),
                baud_source.label()
            );
        }
        eprintln!("wiredesk-term: interactive via direct serial");
        eprintln!(
            "wiredesk-term: connecting to {} @ {} baud (Ctrl+] to quit)",
            args.port, args.baud
        );
    }

    let writer = SerialTransport::open(&args.port, args.baud)?;
    // Split the port into independent reader/writer handles so a
    // blocking `recv()` on the reader thread doesn't gate every
    // keystroke on the writer side. Without this split, raw-mode
    // typing is gated by the serial recv timeout and feels frozen.
    let reader = writer
        .try_clone()
        .map_err(|e| WireDeskError::Transport(format!("port split: {e}")))?;
    let writer: Arc<Mutex<Box<dyn Transport>>> = Arc::new(Mutex::new(Box::new(writer)));
    let mut reader: Box<dyn Transport> = reader;

    // Send Hello on the writer, drain HelloAck on the reader.
    // In --exec mode keep the banner + cheatsheet quiet — that
    // output is for interactive users, not for AI agents reading
    // stderr.
    if handshake(&writer, &mut reader, &args.name, args.exec)?.is_none() {
        // Direct serial: no HelloAck in time is fatal (no socket to fall back
        // to — we already own the port exclusively).
        return Err(WireDeskError::Transport(
            "handshake: no HelloAck within 5 seconds".into(),
        ));
    }

    // Open shell on Host. Pipe-mode for `--exec` (PR #9 sentinel
    // detection requires clean stdout, no PSReadLine/ANSI). PTY-mode
    // for the interactive bridge so vim/htop/ssh-without-`-tt`/
    // PSReadLine all work as in a native shell.
    let (cols, rows) = if !args.exec {
        // Initial PTY size from the local terminal. Default 100×40
        // matches the legacy hardcoded value if size() fails (no tty
        // / pre-raw-mode quirk).
        terminal::size().unwrap_or((100, 40))
    } else {
        (0, 0) // ignored in pipe-mode
    };
    let open_msg = build_shell_open_message(&args.shell, args.exec, cols, rows);
    {
        let mut t = writer
            .lock()
            .map_err(|_| WireDeskError::Transport("mutex poisoned".into()))?;
        t.send(&Packet::new(open_msg, 0))?;
    }

    // Branch: --exec runs the non-interactive sentinel-driven path
    // (no raw mode, no stdin, return command's exit code). Default
    // path is the interactive bridge.
    let result_code = if args.exec {
        // Validation above guarantees command is Some().
        let cmd = args.command.as_deref().expect("validated above");
        run_exec_oneshot(
            writer.clone(),
            reader,
            cmd,
            args.ssh.as_deref(),
            args.timeout,
            args.compress,
        )
    } else {
        // Switch local terminal to raw mode so we can forward keystrokes byte-by-byte.
        terminal::enable_raw_mode().map_err(|e| WireDeskError::Input(format!("raw mode: {e}")))?;
        let r = bridge_loop(writer.clone(), reader).map(|_| 0);
        // Restore terminal regardless of how the loop exited.
        let _ = terminal::disable_raw_mode();
        eprintln!("\nwiredesk-term: disconnected");
        r
    };

    // Best-effort: tell the host to close the shell AND that we're
    // disconnecting. ShellClose alone wouldn't reliably free the host's
    // shell slot if the remote process ignores stdin EOF (PowerShell
    // -NoExit), and without Disconnect the host only notices we're
    // gone via the 6 s heartbeat timeout — long enough that a fast
    // relaunch hits "shell already open".
    if let Ok(mut t) = writer.lock() {
        let _ = t.send(&Packet::new(Message::ShellClose, 0));
        let _ = t.send(&Packet::new(Message::Disconnect, 0));
    }

    result_code
}

/// Pick the right shell-open packet for the chosen mode. Pipe-mode
/// (`exec=true`) keeps the legacy `ShellOpen` message — `wd --exec`
/// relies on stdin/stdout being plain pipes for sentinel detection
/// (no PSReadLine echoes, no ANSI in output). PTY-mode (`exec=false`)
/// asks the host to allocate a real PTY at `cols × rows` so the
/// interactive bridge gets vim/htop/ssh-without-`-tt`/PSReadLine.
///
/// Pure helper so the choice is unit-tested without spinning serial.
fn build_shell_open_message(shell: &str, exec: bool, cols: u16, rows: u16) -> Message {
    if exec {
        Message::ShellOpen {
            shell: shell.to_owned(),
        }
    } else {
        Message::ShellOpenPty {
            shell: shell.to_owned(),
            cols,
            rows,
        }
    }
}

/// Format the post-handshake banner. Pure helper so the format is unit-tested
/// independently of any live transport — typo regressions in the user-visible
/// "connected" line otherwise only surface during a hardware run.
fn format_connected_banner(host_name: &str, screen_w: u16, screen_h: u16) -> String {
    format!(
        "wiredesk-term: connected to '{host_name}' ({screen_w}×{screen_h}). Press Ctrl+] to quit."
    )
}

/// Inline cheat sheet printed once after the connection banner. Lists
/// every key combo the local terminal interprets specially so the user
/// doesn't have to dig through docs to learn that Ctrl+] is the exit
/// hotkey (telnet/nc convention) and that Ctrl+C / Ctrl+D pass through
/// to the remote shell. Pure helper so it can be unit-tested.
fn format_hotkey_cheatsheet() -> String {
    let mut s = String::new();
    s.push_str("\r\n");
    s.push_str("  Hotkeys (handled locally):\r\n");
    s.push_str("    Ctrl+]   exit wiredesk-term and restore your terminal\r\n");
    s.push_str("\r\n");
    s.push_str("  Forwarded to host shell:\r\n");
    s.push_str("    Ctrl+C   interrupt the running command on host\r\n");
    s.push_str("    Ctrl+D   send EOF to host stdin (closes the shell)\r\n");
    s.push_str("    others   pass through to host as typed\r\n");
    s
}

/// Before submitting any bytes the caller can still choose direct serial.
/// Once an IPC write starts, the GUI may execute the command even if we
/// never see its first reply. Never resubmit it on another transport.
#[cfg(target_os = "macos")]
fn try_socket_first(
    path: &Path,
    cmd: &str,
    ssh: Option<&str>,
    timeout_secs: u64,
    compress: bool,
) -> Option<i32> {
    let stream = std::os::unix::net::UnixStream::connect(path).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    let req = IpcRequest {
        cmd: cmd.into(),
        ssh: ssh.map(|s| s.into()),
        timeout_secs,
        compress,
    };
    let (code, diagnostic) = submitted_exec(stream, req, &mut io::stdout().lock());
    if let Some(message) = diagnostic {
        eprintln!("{message}");
    }
    Some(code)
}

#[cfg(target_os = "macos")]
fn submitted_exec(
    mut stream: std::os::unix::net::UnixStream,
    req: IpcRequest,
    out: &mut impl Write,
) -> (i32, Option<String>) {
    let terminal = exchange_exec(&mut stream, req, out).unwrap_or_else(|_| {
        IpcResponse::TransportUnavailable(
            "IPC reply incomplete; command may have run and was not retried".into(),
        )
    });
    let _ = out.flush();
    classify_terminal_response(&terminal).expect("only stdout is non-terminal")
}

#[cfg(target_os = "macos")]
fn exchange_exec(
    stream: &mut std::os::unix::net::UnixStream,
    req: IpcRequest,
    out: &mut impl Write,
) -> io::Result<IpcResponse> {
    write_connect(stream, &IpcConnect::Exec(req))?;
    let mut reply = read_response(stream)?;
    // The GUI acknowledges before queueing. Slow commands keep their
    // normal deadline after the first frame.
    stream.set_read_timeout(None)?;
    while let IpcResponse::Stdout(bytes) = reply {
        let _ = out.write_all(&bytes);
        reply = read_response(stream)?;
    }
    Ok(reply)
}

/// Map a *terminal* `IpcResponse` to the exit code `wd` should return
/// plus an optional stderr diagnostic line. Returns `None` for the
/// non-terminal `Stdout` variant (the caller streams those to stdout
/// instead).
///
/// `TransportUnavailable` covers an unavailable link and unreliable output
/// (125), distinct from exit 1 for a host error.
#[cfg(target_os = "macos")]
fn classify_terminal_response(resp: &IpcResponse) -> Option<(i32, Option<String>)> {
    match resp {
        IpcResponse::Stdout(_) => None,
        IpcResponse::Exit(code) => Some((*code, None)),
        IpcResponse::Error(msg) => Some((1, Some(format!("wd: host error: {msg}")))),
        IpcResponse::TransportUnavailable(msg) => Some((125, Some(format!("wd: {msg}")))),
    }
}

/// Try the GUI's IPC socket for an **interactive** `wd` session (streaming
/// PTY over the socket). Returns `Ok(Some(code))` when the session ran over
/// the socket (caller exits with that code), `Ok(None)` when the socket is
/// absent/refused (caller falls back to direct serial — backward-compatible).
/// Path-parameterised for testability; the thin `try_interactive_socket`
/// wrapper pins `default_socket_path()`. Mac-only.
///
/// Unlike the exec path, the term originates **no** `ShellOpenPty` here — the
/// GUI relay does that from the `IpcConnect::Interactive` payload we send below
/// (plan-review Important #2). The term only handshakes (answered by the relay's
/// synth `HelloAck` from its cached host-info) and runs the standard
/// `bridge_loop` over the socket transport. A relay refusal (shell busy / link
/// not ready) arrives as a `Message::Error`, which `handshake` surfaces as an
/// `Err` — correct, since the direct-serial path would fail too (the GUI holds
/// the port).
#[cfg(target_os = "macos")]
fn try_interactive_socket_at(path: &Path, shell: &str, client_name: &str) -> Result<Option<i32>> {
    use ipc_transport::IpcStreamTransport;

    // Connect: `Ok(None)` on ENOENT/ECONNREFUSED → fall back to direct serial.
    let mut transport = match IpcStreamTransport::connect_at(path)? {
        Some(t) => t,
        None => return Ok(None),
    };

    // Initial PTY size from the local terminal. Default 100×40 matches the
    // direct-serial path if `size()` fails (no tty / pre-raw-mode quirk).
    let (cols, rows) = terminal::size().unwrap_or((100, 40));

    // First frame: the IpcConnect dispatch discriminator. The GUI relay reads
    // it, claims the shell channel, and originates the single ShellOpenPty to
    // the host — the term sends none of its own. A write failure here means the
    // socket died between connect and now; fall back to serial.
    if transport
        .send_connect(&IpcConnect::Interactive(IpcInteractiveOpen {
            shell: shell.into(),
            cols,
            rows,
        }))
        .is_err()
    {
        return Ok(None);
    }

    eprintln!("wiredesk-term: interactive via GUI IPC (Ctrl+] to quit)");

    // Split the socket into independent reader/writer halves so `bridge_loop`
    // runs byte-for-byte unchanged (mirrors the serial split). `try_clone`
    // dups the fd; both halves carry their own read timeout.
    let reader: Box<dyn Transport> = transport
        .try_clone()
        .map_err(|e| WireDeskError::Transport(format!("ipc split: {e}")))?;
    let writer: Arc<Mutex<Box<dyn Transport>>> = Arc::new(Mutex::new(Box::new(transport)));
    let mut reader = reader;

    // Hello/HelloAck over the socket. `quiet=false` so the connected banner +
    // cheatsheet print exactly as on the direct-serial path.
    //
    // `Ok(None)` = the GUI accepted the connection but never sent a HelloAck
    // within the deadline. No terminal input has been sent yet, so the
    // interactive bridge can still fall back to direct serial.
    // A relay *refusal* ("shell busy" / "host link not ready")
    // arrives as a `Message::Error` → `Err` here, which is correct: the
    // direct-serial path would fail too (the GUI holds the port), so we surface
    // it rather than silently retrying.
    if handshake(&writer, &mut reader, client_name, false)?.is_none() {
        eprintln!(
            "wiredesk-term: GUI IPC unresponsive (no HelloAck in 5s), falling back to direct serial"
        );
        return Ok(None);
    }

    // NO ShellOpenPty here — the GUI relay already originated it (see above).

    // Switch local terminal to raw mode and run the standard interactive bridge.
    terminal::enable_raw_mode().map_err(|e| WireDeskError::Input(format!("raw mode: {e}")))?;
    let r = bridge_loop(writer.clone(), reader).map(|_| 0);
    let _ = terminal::disable_raw_mode();
    eprintln!("\nwiredesk-term: disconnected");

    // Best-effort teardown: ShellClose frees the host slot, Disconnect makes
    // the GUI relay tear down promptly (same as the direct-serial path).
    if let Ok(mut t) = writer.lock() {
        let _ = t.send(&Packet::new(Message::ShellClose, 0));
        let _ = t.send(&Packet::new(Message::Disconnect, 0));
    }

    r.map(Some)
}

/// Thin wrapper pinning `default_socket_path()`. See `try_interactive_socket_at`.
#[cfg(target_os = "macos")]
fn try_interactive_socket(shell: &str, client_name: &str) -> Result<Option<i32>> {
    try_interactive_socket_at(&default_socket_path(), shell, client_name)
}

/// `ExecTransport` impl that bridges the shared crate's runner to the
/// term's split serial-port halves. The writer side is locked behind
/// `Arc<Mutex>` because the heartbeat thread shares it; the reader
/// side is owned exclusively here (no concurrent recv).
struct SerialExecTransport {
    writer: Arc<Mutex<Box<dyn Transport>>>,
    reader: Box<dyn Transport>,
}

impl wiredesk_exec_core::ExecTransport for SerialExecTransport {
    fn send_input(
        &mut self,
        data: &[u8],
    ) -> std::result::Result<(), wiredesk_exec_core::ExecError> {
        let mut t = self
            .writer
            .lock()
            .map_err(|_| wiredesk_exec_core::ExecError::Transport("mutex poisoned".into()))?;
        // Wire-sized pieces under one lock so nothing interleaves — a single
        // oversize packet is refused by `to_bytes` and the run hangs to
        // timeout (see `shell_input_packets`).
        for packet in wiredesk_exec_core::transport::shell_input_packets(data) {
            t.send(&packet)
                .map_err(|e| wiredesk_exec_core::ExecError::Transport(e.to_string()))?;
        }
        Ok(())
    }

    fn recv_event(
        &mut self,
        _timeout: Duration,
    ) -> std::result::Result<wiredesk_exec_core::ExecEvent, wiredesk_exec_core::ExecError> {
        // Underlying SerialTransport already implements its own per-recv
        // timeout window — caller's `_timeout` parameter is informational.
        // We honour it implicitly: the runner re-checks its overall
        // budget on every Idle, and Idle is what we return when the
        // serial layer reports a timeout without discarding a frame.
        match self.reader.recv() {
            Ok(p) => match p.message {
                Message::ShellOutput { data } => {
                    Ok(wiredesk_exec_core::ExecEvent::ShellOutput(data))
                }
                Message::ShellExit { code } => Ok(wiredesk_exec_core::ExecEvent::ShellExit(code)),
                Message::Error { code, msg } => Ok(wiredesk_exec_core::ExecEvent::HostError(
                    format!("{code}: {msg}"),
                )),
                _ => Ok(wiredesk_exec_core::ExecEvent::Idle),
            },
            Err(ref e) if wiredesk_transport::transport::discarded_frame(e) => {
                Ok(wiredesk_exec_core::ExecEvent::FrameLost)
            }
            Err(WireDeskError::Transport(ref m)) if m.contains("timeout") => {
                Ok(wiredesk_exec_core::ExecEvent::Idle)
            }
            Err(e) => Err(wiredesk_exec_core::ExecError::Transport(e.to_string())),
        }
    }
}

/// Drive a single `--exec` run end to end through the shared runner.
/// Owns the writer (for sending the payload), takes the reader by
/// value (synchronous polling — no separate reader thread, since we
/// don't also pump stdin like `bridge_loop` does). Heartbeat thread
/// shares the writer mutex so the host's idle timeout doesn't kick
/// us off during a slow command.
///
/// Returns the exit code that should propagate to `process::exit`:
/// - `Ok(N)` where N is the command's exit code (0–255 typical).
/// - `Ok(124)` on timeout (matches `timeout(1)` convention) — also
///   prints `format_timeout_diagnostic(...)` to stderr.
/// - `Ok(125)` if a frame was lost or the compressed response was invalid.
/// - `Err(...)` on a transport / handshake error (caller turns into exit 1).
fn run_exec_oneshot(
    writer: Arc<Mutex<Box<dyn Transport>>>,
    reader: Box<dyn Transport>,
    cmd: &str,
    ssh: Option<&str>,
    timeout_secs: u64,
    compress: bool,
) -> Result<i32> {
    let stop = Arc::new(AtomicBool::new(false));
    let hb_stop = stop.clone();
    let hb_writer = writer.clone();
    let heartbeat = thread::spawn(move || heartbeat_thread(hb_writer, hb_stop));

    let mut transport = SerialExecTransport { writer, reader };

    // Streaming callback: write each emitted chunk straight to stdout.
    // The runner already attaches a trailing `\n` to every line it
    // emits, so the caller can be a dumb pipe — no extra newline
    // bookkeeping needed. AC3 byte-equality preserved: the bundled
    // path used to write `clean_stdout(...)` + a single `\n`; the
    // streaming path emits the same content split across line-aligned
    // chunks, total bytes identical.
    let result = wiredesk_exec_core::run_oneshot(
        &mut transport,
        cmd,
        ssh,
        timeout_secs,
        compress,
        |chunk| {
            use std::io::Write;
            let stdout = std::io::stdout();
            let mut out = stdout.lock();
            let _ = out.write_all(chunk);
        },
    );

    stop.store(true, Ordering::Relaxed);
    let _ = heartbeat.join();

    match result {
        Ok(code) => Ok(code),
        Err(e @ wiredesk_exec_core::ExecError::FrameLost) => {
            let _ = io::stdout().flush();
            eprintln!("wd: {e}");
            Ok(125)
        }
        Err(wiredesk_exec_core::ExecError::Timeout(buf)) => {
            eprintln!("{}", format_timeout_diagnostic(&buf, timeout_secs));
            Ok(124)
        }
        Err(wiredesk_exec_core::ExecError::Transport(m)) => Err(WireDeskError::Transport(m)),
        Err(wiredesk_exec_core::ExecError::Closed) => {
            Err(WireDeskError::Transport("transport closed".into()))
        }
        Err(wiredesk_exec_core::ExecError::CompressionFailed(m)) => {
            // Decode failure post-sentinel — host's gzip+base64 wrapper
            // produced a payload we couldn't unpack. Surface as exit
            // 125 (transport-class error) with a diagnostic on stderr.
            eprintln!("wiredesk-term: --compress decode failed: {m}");
            Ok(125)
        }
    }
}

/// Send Hello on the writer, drain HelloAck on the reader. Reader is
/// taken `&mut` because `recv()` needs `&mut self` to update its frame
/// buffer; the caller keeps ownership and hands the reader off to
/// `bridge_loop` afterward.
///
/// Return contract distinguishes the two non-fatal outcomes so callers
/// can decide policy:
/// - `Ok(Some(()))` — HelloAck received, connected.
/// - `Ok(None)` — **no first frame within the 5 s deadline** (peer accepted
///   the connection but never answered). The interactive-IPC path treats this
///   as "GUI socket present but unresponsive" and falls back to direct serial.
///   On direct serial it is a hard error (there is no further fallback).
/// - `Err(_)` — a host/relay `Message::Error` (e.g. "shell busy") or a real
///   transport failure. Terminal for every caller: falling back to serial
///   would just fail too (the GUI holds the port), so the error is surfaced.
fn handshake(
    writer: &Arc<Mutex<Box<dyn Transport>>>,
    reader: &mut Box<dyn Transport>,
    client_name: &str,
    quiet: bool,
) -> Result<Option<()>> {
    // Send Hello. Capture the result instead of `?`-ing it: on the IPC path a
    // write failure can be the relay's *fail-fast refusal* — it wrote a
    // `Message::Error` ("shell busy" / "host link not ready") and closed the
    // socket before our Hello landed, which on a Unix socket surfaces as
    // BrokenPipe. The refusal Error is still buffered on the reader fd, so
    // instead of bailing with a generic broken-pipe we fall through to the read
    // loop and surface the real refusal message. Only IPC-transport write errors
    // (prefix "ipc write", produced solely by `IpcStreamTransport::send`) get
    // this treatment; a serial-path (or any other) write error returns
    // immediately, preserving the direct-serial handshake behaviour byte-for-byte.
    let hello_send = {
        let mut t = writer
            .lock()
            .map_err(|_| WireDeskError::Transport("mutex poisoned".into()))?;
        t.send(&Packet::new(
            Message::Hello {
                version: VERSION,
                client_name: client_name.into(),
            },
            0,
        ))
    };
    let hello_err: Option<WireDeskError> = match hello_send {
        Ok(()) => None,
        Err(e) => {
            let is_ipc_write = matches!(&e, WireDeskError::Transport(m) if m.contains("ipc write"));
            if is_ipc_write {
                Some(e) // fall through to read the buffered refusal Error
            } else {
                return Err(e); // serial / other — fail immediately, as before
            }
        }
    };

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if std::time::Instant::now() >= deadline {
            // No first frame in time. If our Hello write had failed (IPC
            // BrokenPipe), surface that write error — nothing was buffered.
            // Otherwise let the caller choose fallback vs error.
            return match hello_err {
                Some(e) => Err(e),
                None => Ok(None),
            };
        }
        match reader.recv() {
            Ok(p) => match p.message {
                Message::HelloAck {
                    host_name,
                    screen_w,
                    screen_h,
                    ..
                } => {
                    if !quiet {
                        eprintln!(
                            "{}",
                            format_connected_banner(&host_name, screen_w, screen_h)
                        );
                        eprint!("{}", format_hotkey_cheatsheet());
                    }
                    return Ok(Some(()));
                }
                Message::Error { code, msg } => {
                    return Err(WireDeskError::Transport(format!(
                        "host returned error {code}: {msg}"
                    )));
                }
                _ => continue,
            },
            Err(WireDeskError::Transport(ref m)) if m.contains("timeout") => continue,
            // Reader closed/failed. If our Hello write also failed (the relay
            // refused + closed before we could read a buffered Error), the write
            // error is the more informative root cause — prefer it.
            Err(e) => {
                return match hello_err {
                    Some(we) => Err(we),
                    None => Err(e),
                };
            }
        }
    }
}

/// Three threads — reader (serial → stdout) on its own port handle,
/// heartbeat (timer → serial) and main (stdin → serial) sharing the
/// writer handle behind a mutex. Splitting the port avoids gating
/// every keystroke on the reader's blocking recv timeout. Plus a
/// fourth thread for resize-polling so a window resize mid-`vim`
/// reflows promptly without piggy-backing on the 2 s heartbeat tick.
///
/// Pass-through raw: the host shell now lives in a real PTY (ConPTY
/// on Win11) and echoes/edits keystrokes itself. We forward stdin
/// byte-for-byte without local echo, line buffering, or
/// backspace-erase — anything else would double-echo. The only
/// keystroke we still intercept is Ctrl+] (0x1D), the telnet/nc-
/// style local quit hotkey.
fn bridge_loop(writer: Arc<Mutex<Box<dyn Transport>>>, reader: Box<dyn Transport>) -> Result<()> {
    let stop = Arc::new(AtomicBool::new(false));

    // Reader thread: pull packets on its own port handle, write
    // ShellOutput to stdout. Independent from writer-side mutex so
    // its blocking recv can't stall typing.
    let reader_stop = stop.clone();
    let reader_handle = thread::spawn(move || {
        reader_thread(reader, reader_stop);
    });

    // Heartbeat thread: keep the host's session alive while the user
    // sits and reads output without typing. Without it, the host's
    // 6 s idle timeout (or 30 s busy timeout during a transfer) ends
    // the session the moment the user steps away.
    let hb_stop = stop.clone();
    let hb_writer = writer.clone();
    let heartbeat = thread::spawn(move || {
        heartbeat_thread(hb_writer, hb_stop);
    });

    // Resize-poll thread: watch local terminal dimensions and forward
    // PtyResize whenever they change. 500 ms cadence — fast enough that
    // a window drag during `vim` reflows naturally, slow enough not to
    // saturate the 11 KB/s wire with redundant resize packets when the
    // terminal hasn't actually changed.
    let resize_stop = stop.clone();
    let resize_writer = writer.clone();
    let resize_handle = thread::spawn(move || {
        resize_poll_thread(resize_writer, resize_stop);
    });

    // Stdin pump: read stdin and forward bytes as ShellInput, byte-for-byte.
    // Runs on its **own** thread (not the main thread) and is deliberately
    // NOT joined: a blocking `stdin.read()` can't be interrupted portably, so
    // if we ran it inline the loop below would stay parked inside `read()`
    // after the reader thread flags a host disconnect — the terminal would sit
    // in raw mode until the user happened to press a key (AC6 "no hang" miss).
    // Detaching it lets teardown proceed the moment `stop` is set; the parked
    // thread dies with the process on exit.
    let stdin_stop = stop.clone();
    let stdin_writer = writer.clone();
    thread::spawn(move || {
        stdin_pump(stdin_writer, stdin_stop);
    });

    // Wait for any thread (stdin pump on Ctrl+]/EOF, reader thread on host
    // Disconnect/EOF) to raise `stop`, checking often enough that teardown is
    // prompt but without busy-spinning.
    while !stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(50));
    }

    // Signal reader, heartbeat and resize threads to stop, then join them.
    // The stdin pump is intentionally left detached (it may be parked in
    // `read()`); the caller restores the terminal and the process exits.
    let _ = reader_handle.join();
    let _ = heartbeat.join();
    let _ = resize_handle.join();
    Ok(())
}

/// Stdin → `ShellInput` forwarder. Byte-for-byte: ConPTY echoes/edits/colors
/// output, so we are a dumb pipe with no local echo or line discipline. The
/// only keystroke intercepted is Ctrl+] (`ESCAPE_BYTE`), the local quit hotkey.
/// Runs on its own thread; sets `stop` on quit hotkey, stdin EOF, or a send
/// failure so the `bridge_loop` supervisor tears the session down.
fn stdin_pump(writer: Arc<Mutex<Box<dyn Transport>>>, stop: Arc<AtomicBool>) {
    let stdin = io::stdin();
    let mut stdin_lock = stdin.lock();
    let mut buf = [0u8; 256];

    while !stop.load(Ordering::Relaxed) {
        match stdin_lock.read(&mut buf) {
            Ok(0) => break, // EOF on stdin
            Ok(n) => {
                let chunk = &buf[..n];
                if chunk.contains(&ESCAPE_BYTE) {
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
                if let Ok(mut t) = writer.lock() {
                    if let Err(e) = t.send(&Packet::new(
                        Message::ShellInput {
                            data: chunk.to_vec(),
                        },
                        0,
                    )) {
                        eprintln!("\r\nwiredesk-term: send error: {e}");
                        stop.store(true, Ordering::Relaxed);
                        break;
                    }
                } else {
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                stop.store(true, Ordering::Relaxed);
                break;
            }
        }
    }
    stop.store(true, Ordering::Relaxed);
}

/// Poll the local terminal size every 500 ms; forward `PtyResize`
/// whenever it changes. Pure helper that tests can drive against a
/// canned size-source — see `compute_resize_packet` below.
fn resize_poll_thread(transport: Arc<Mutex<Box<dyn Transport>>>, stop: Arc<AtomicBool>) {
    let mut last: Option<(u16, u16)> = None;
    while !stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(500));
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let cur = match terminal::size() {
            Ok(s) => s,
            Err(_) => continue,
        };
        if let Some(msg) = compute_resize_packet(last, cur) {
            last = Some(cur);
            if let Ok(mut t) = transport.lock() {
                let _ = t.send(&Packet::new(msg, 0));
            }
        }
    }
}

/// Pure helper for the resize-poll decision. `prev=None` always emits
/// (initial baseline tick); identical sizes emit nothing; different
/// sizes emit a `PtyResize` packet body. Extracted so the thread's
/// "should I send" decision is unit-testable without spinning real
/// hardware.
fn compute_resize_packet(prev: Option<(u16, u16)>, cur: (u16, u16)) -> Option<Message> {
    match prev {
        Some(p) if p == cur => None,
        _ => Some(Message::PtyResize {
            cols: cur.0,
            rows: cur.1,
        }),
    }
}

/// Periodic Heartbeat sender — runs in its own thread. Wakes every
/// `HEARTBEAT_TICK` to check the stop flag (so shutdown is responsive),
/// emits a Heartbeat packet roughly every `HEARTBEAT_INTERVAL`. Send
/// errors are intentionally ignored: heartbeat is best-effort, and the
/// reader thread will detect a real disconnect via Disconnect/timeout.
fn heartbeat_thread(transport: Arc<Mutex<Box<dyn Transport>>>, stop: Arc<AtomicBool>) {
    let mut elapsed = Duration::from_secs(0);
    while !stop.load(Ordering::Relaxed) {
        thread::sleep(HEARTBEAT_TICK);
        elapsed += HEARTBEAT_TICK;
        if elapsed < HEARTBEAT_INTERVAL {
            continue;
        }
        elapsed = Duration::from_secs(0);
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if let Ok(mut t) = transport.lock() {
            let _ = t.send(&Packet::new(Message::Heartbeat, 0));
        }
    }
}

fn reader_thread(mut transport: Box<dyn Transport>, stop: Arc<AtomicBool>) {
    let stdout = io::stdout();
    // Host shell now lives in a real PTY (ConPTY on Win11), which
    // emits CRLF natively the same way a local terminal would. No
    // LF→CRLF translation needed — shell output goes straight to
    // stdout byte-for-byte, including any colors / cursor moves /
    // bracketed-paste sequences emitted by PSReadLine.
    while !stop.load(Ordering::Relaxed) {
        let pkt = transport.recv();
        match pkt {
            Ok(p) => match p.message {
                Message::ShellOutput { data } => {
                    let mut out = stdout.lock();
                    let _ = out.write_all(&data);
                    let _ = out.flush();
                }
                Message::ShellExit { code } => {
                    let mut out = stdout.lock();
                    let _ = writeln!(out, "\r\n[shell exited with code {code}]\r");
                    let _ = out.flush();
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
                Message::Error { code, msg } => {
                    let mut out = stdout.lock();
                    let _ = writeln!(out, "\r\n[host error {code}: {msg}]\r");
                    let _ = out.flush();
                }
                Message::Heartbeat => {}
                Message::Disconnect => {
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
                _ => {}
            },
            Err(WireDeskError::Transport(ref m)) if m.contains("timeout") => continue,
            Err(_) => {
                // A transport that reports itself disconnected will never
                // recover — the GUI process quit mid-session and its socket
                // EOF'd (`IpcStreamTransport::recv` sets `connected=false`).
                // Tear the session down with feedback instead of spinning
                // forever on the 50 ms backoff. `SerialTransport::is_connected`
                // is a constant `true`, so the direct-serial path keeps its
                // transient-error backoff unchanged and only ends on a real
                // `Message::Disconnect`.
                if !transport.is_connected() {
                    let mut out = stdout.lock();
                    let _ = writeln!(out, "\r\n[host disconnected]\r");
                    let _ = out.flush();
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
                // Brief backoff to avoid tight loop on persistent failure.
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiredesk_transport::mock::MockTransport;

    /// Writer double whose `send` fails like `IpcStreamTransport::send` does when
    /// the relay closed the socket first (BrokenPipe → "ipc write: ..."). Its
    /// `recv` only ever times out (writers aren't read from in handshake).
    struct IpcBrokenPipeWriter;
    impl Transport for IpcBrokenPipeWriter {
        fn send(&mut self, _p: &Packet) -> Result<()> {
            Err(WireDeskError::Transport(
                "ipc write: Broken pipe (os error 32)".into(),
            ))
        }
        fn recv(&mut self) -> Result<Packet> {
            Err(WireDeskError::Transport("recv timeout".into()))
        }
        fn is_connected(&self) -> bool {
            true
        }
        fn name(&self) -> &'static str {
            "mock-ipc-broken-writer"
        }
        fn try_clone(&self) -> Result<Box<dyn Transport>> {
            Ok(Box::new(IpcBrokenPipeWriter))
        }
    }

    /// Writer double whose `send` fails like a serial-port write error (no
    /// "ipc write" prefix) — handshake must surface this immediately.
    struct SerialFailWriter;
    impl Transport for SerialFailWriter {
        fn send(&mut self, _p: &Packet) -> Result<()> {
            Err(WireDeskError::Transport(
                "serial send: device not configured".into(),
            ))
        }
        fn recv(&mut self) -> Result<Packet> {
            Err(WireDeskError::Transport("recv timeout".into()))
        }
        fn is_connected(&self) -> bool {
            true
        }
        fn name(&self) -> &'static str {
            "mock-serial-fail-writer"
        }
        fn try_clone(&self) -> Result<Box<dyn Transport>> {
            Ok(Box::new(SerialFailWriter))
        }
    }

    /// Reader double that yields one queued result then times out forever.
    struct QueuedReader {
        queued: Option<Result<Packet>>,
    }
    impl Transport for QueuedReader {
        fn send(&mut self, _p: &Packet) -> Result<()> {
            Ok(())
        }
        fn recv(&mut self) -> Result<Packet> {
            match self.queued.take() {
                Some(result) => result,
                None => Err(WireDeskError::Transport("recv timeout".into())),
            }
        }
        fn is_connected(&self) -> bool {
            true
        }
        fn name(&self) -> &'static str {
            "mock-queued-reader"
        }
        fn try_clone(&self) -> Result<Box<dyn Transport>> {
            Ok(Box::new(QueuedReader { queued: None }))
        }
    }

    #[test]
    fn handshake_surfaces_ipc_refusal_despite_broken_pipe_write() {
        // Codex P2: the GUI relay writes a `Message::Error` refusal then closes
        // the socket before the term's Hello lands (BrokenPipe). handshake must
        // still surface the buffered refusal ("shell busy"), not a generic
        // broken-pipe write error.
        let writer: Arc<Mutex<Box<dyn Transport>>> =
            Arc::new(Mutex::new(Box::new(IpcBrokenPipeWriter)));
        let mut reader: Box<dyn Transport> = Box::new(QueuedReader {
            queued: Some(Ok(Packet::new(
                Message::Error {
                    code: 125,
                    msg: "shell busy — interactive wd session active".into(),
                },
                0,
            ))),
        });
        let err = handshake(&writer, &mut reader, "mac-term", true).unwrap_err();
        match err {
            WireDeskError::Transport(m) => {
                assert!(
                    m.contains("shell busy"),
                    "must surface the relay refusal message, got: {m}"
                );
                assert!(
                    !m.contains("Broken pipe"),
                    "must not leak the generic write error: {m}"
                );
            }
            other => panic!("expected Transport(refusal), got {other:?}"),
        }
    }

    #[test]
    fn handshake_serial_write_error_fails_immediately() {
        // A non-IPC (serial) write error must NOT fall through to the read loop —
        // it returns immediately, preserving the direct-serial handshake path.
        // The reader is staged with a HelloAck it must never reach.
        let writer: Arc<Mutex<Box<dyn Transport>>> =
            Arc::new(Mutex::new(Box::new(SerialFailWriter)));
        let mut reader: Box<dyn Transport> = Box::new(QueuedReader {
            queued: Some(Ok(Packet::new(
                Message::HelloAck {
                    version: 1,
                    host_name: "HOST".into(),
                    screen_w: 2560,
                    screen_h: 1440,
                },
                0,
            ))),
        });
        let err = handshake(&writer, &mut reader, "mac-term", true).unwrap_err();
        match err {
            WireDeskError::Transport(m) => assert!(
                m.contains("serial send"),
                "serial write error must surface immediately, got: {m}"
            ),
            other => panic!("expected Transport(serial), got {other:?}"),
        }
    }

    #[test]
    fn heartbeat_thread_sends_at_least_one_heartbeat() {
        // Pair: side A is owned by the heartbeat thread; we read from B
        // to verify the Heartbeat packet actually went through.
        let (a, mut b) = MockTransport::pair();
        let a_boxed: Box<dyn Transport> = Box::new(a);
        let transport = Arc::new(Mutex::new(a_boxed));
        let stop = Arc::new(AtomicBool::new(false));

        let hb_transport = transport.clone();
        let hb_stop = stop.clone();
        let handle = thread::spawn(move || {
            heartbeat_thread(hb_transport, hb_stop);
        });

        // Wait for the packet itself rather than for a wall-clock interval,
        // then stop the thread. Sleeping ~one HEARTBEAT_INTERVAL and hoping
        // the tick landed inside it is a race the test loses on a loaded
        // runner: the first tick needs a full 2 s, and a 2.3 s budget left
        // 300 ms of slack that a two-core CI box does not have. Failed on
        // GitHub Actions 2026-09-04 while passing locally every time.
        //
        // `recv_timeout`, not `recv`: this test still holds the sending half
        // through `transport`, so a plain `recv` would block forever instead
        // of failing if no heartbeat were ever emitted.
        let deadline = Duration::from_secs(15);
        let heartbeat = std::iter::from_fn(|| b.recv_timeout(deadline))
            .find(|pkt| matches!(pkt.message, Message::Heartbeat));

        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();

        assert!(
            heartbeat.is_some(),
            "heartbeat thread should have emitted at least one Heartbeat packet \
             within {deadline:?}"
        );
    }

    #[test]
    fn format_banner_typical_resolution() {
        let s = format_connected_banner("wiredesk-host", 2560, 1440);
        assert!(
            s.contains("wiredesk-host"),
            "banner must include host name: {s}"
        );
        assert!(s.contains("2560"), "banner must include width: {s}");
        assert!(s.contains("1440"), "banner must include height: {s}");
        assert!(
            s.contains("Ctrl+]"),
            "banner must mention the quit hotkey: {s}"
        );
    }

    #[test]
    fn format_banner_zero_size_does_not_panic() {
        // Defensive: if HelloAck arrives with zero screen dimensions
        // (unlikely but represents a bad host), banner should still
        // format cleanly rather than panicking.
        let s = format_connected_banner("h", 0, 0);
        assert!(s.contains("'h'"));
        assert!(s.contains("0×0"));
    }

    #[test]
    fn shell_open_for_exec_uses_pipe_mode() {
        let m = build_shell_open_message("powershell", true, 80, 24);
        match m {
            Message::ShellOpen { shell } => assert_eq!(shell, "powershell"),
            other => panic!("expected ShellOpen for --exec, got {other:?}"),
        }
    }

    #[test]
    fn shell_open_for_interactive_uses_pty_mode() {
        let m = build_shell_open_message("powershell", false, 100, 40);
        match m {
            Message::ShellOpenPty { shell, cols, rows } => {
                assert_eq!(shell, "powershell");
                assert_eq!(cols, 100);
                assert_eq!(rows, 40);
            }
            other => panic!("expected ShellOpenPty for interactive, got {other:?}"),
        }
    }

    #[test]
    fn shell_open_default_shell_name_carried_through() {
        // Empty shell string ("") is the host's "default" sentinel —
        // host's resolve_shell() turns it into PowerShell on Windows.
        // Helper must preserve it verbatim, no trimming or fallback.
        let m = build_shell_open_message("", false, 80, 24);
        match m {
            Message::ShellOpenPty { shell, .. } => assert!(shell.is_empty()),
            other => panic!("expected ShellOpenPty, got {other:?}"),
        }
    }

    #[test]
    fn compute_resize_packet_first_tick_emits() {
        // First tick (prev=None) always emits — establishes a baseline
        // size for the host PTY before the user starts typing.
        let p = compute_resize_packet(None, (80, 24));
        assert!(matches!(p, Some(Message::PtyResize { cols: 80, rows: 24 })));
    }

    #[test]
    fn compute_resize_packet_unchanged_skips() {
        // Identical size — no resend, saves wire on a 11 KB/s link.
        let p = compute_resize_packet(Some((80, 24)), (80, 24));
        assert!(p.is_none());
    }

    #[test]
    fn compute_resize_packet_changed_emits() {
        let p = compute_resize_packet(Some((80, 24)), (120, 40));
        assert!(matches!(
            p,
            Some(Message::PtyResize {
                cols: 120,
                rows: 40
            })
        ));
    }

    #[test]
    fn cheatsheet_lists_exit_hotkey() {
        let s = format_hotkey_cheatsheet();
        assert!(s.contains("Ctrl+]"), "cheatsheet must mention exit hotkey");
        assert!(s.contains("exit"), "cheatsheet must say what Ctrl+] does");
    }

    #[test]
    fn cheatsheet_lists_forwarded_hotkeys() {
        let s = format_hotkey_cheatsheet();
        assert!(s.contains("Ctrl+C"), "cheatsheet must mention Ctrl+C");
        assert!(s.contains("Ctrl+D"), "cheatsheet must mention Ctrl+D");
    }

    #[test]
    fn format_banner_unicode_host_name() {
        // Host names round-trip as UTF-8; a non-ASCII name shouldn't
        // break formatting (Russian-locale Windows hostname is realistic).
        let s = format_connected_banner("домашний", 1920, 1080);
        assert!(s.contains("домашний"));
        assert!(s.contains("1920×1080"));
    }

    #[test]
    fn heartbeat_thread_stops_promptly_on_flag() {
        // Set stop=true immediately and verify the thread exits within
        // a couple of HEARTBEAT_TICK windows (well under HEARTBEAT_INTERVAL).
        let (a, _b) = MockTransport::pair();
        let a_boxed: Box<dyn Transport> = Box::new(a);
        let transport = Arc::new(Mutex::new(a_boxed));
        let stop = Arc::new(AtomicBool::new(true));

        let started = std::time::Instant::now();
        heartbeat_thread(transport, stop);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(500),
            "heartbeat_thread should exit quickly when stop is already true (took {elapsed:?})"
        );
    }

    // run_oneshot integration tests via SplitPair (mpsc-backed
    // pair that, unlike MockTransport, gives run_oneshot two
    // independent halves matching the production wiring).

    use std::sync::mpsc;
    use wiredesk_protocol::cobs;

    /// Write-only Transport half: pushes COBS-encoded packets into a
    /// host-bound mpsc channel.
    struct ClientWriter {
        tx: mpsc::Sender<Vec<u8>>,
    }
    impl Transport for ClientWriter {
        fn send(&mut self, packet: &Packet) -> Result<()> {
            let raw = packet.to_bytes()?;
            let encoded = cobs::encode(&raw);
            self.tx
                .send(encoded)
                .map_err(|_| WireDeskError::Transport("split-pair closed".into()))
        }
        fn recv(&mut self) -> Result<Packet> {
            unreachable!("ClientWriter is write-only")
        }
        fn is_connected(&self) -> bool {
            true
        }
        fn name(&self) -> &'static str {
            "split-pair-writer"
        }
        fn try_clone(&self) -> Result<Box<dyn Transport>> {
            Err(WireDeskError::Transport("ClientWriter cannot clone".into()))
        }
    }

    /// Read-only Transport half: pulls COBS-encoded packets from a
    /// host-fed mpsc channel. Translates `recv_timeout` to the
    /// `recv timeout` error string SerialTransport produces, so
    /// `run_oneshot`'s timeout-error filter works the same way.
    struct ClientReader {
        rx: mpsc::Receiver<Vec<u8>>,
    }
    impl Transport for ClientReader {
        fn send(&mut self, _packet: &Packet) -> Result<()> {
            unreachable!("ClientReader is read-only")
        }
        fn recv(&mut self) -> Result<Packet> {
            match self.rx.recv_timeout(Duration::from_millis(10)) {
                Ok(encoded) => {
                    let raw = cobs::decode(&encoded)
                        .map_err(|e| WireDeskError::Protocol(format!("cobs: {e}")))?;
                    Packet::from_bytes(&raw)
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    Err(WireDeskError::Transport("recv timeout".into()))
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    Err(WireDeskError::Transport("split-pair closed".into()))
                }
            }
        }
        fn is_connected(&self) -> bool {
            true
        }
        fn name(&self) -> &'static str {
            "split-pair-reader"
        }
        fn try_clone(&self) -> Result<Box<dyn Transport>> {
            Err(WireDeskError::Transport("ClientReader cannot clone".into()))
        }
    }

    /// Host-side full-duplex helper. Used by tests to script the
    /// "host" responding to handshake + ShellOpen + prompt + cmd
    /// + sentinel.
    struct HostSide {
        tx_to_client: mpsc::Sender<Vec<u8>>,
        rx_from_client: mpsc::Receiver<Vec<u8>>,
    }
    impl HostSide {
        fn send(&self, msg: Message) {
            let p = Packet::new(msg, 0);
            let raw = p.to_bytes().expect("encode");
            let encoded = cobs::encode(&raw);
            self.tx_to_client.send(encoded).expect("host send");
        }
        fn emit_chunk(&self, text: &str) {
            self.send(Message::ShellOutput {
                data: text.as_bytes().to_vec(),
            });
        }
        fn recv_with_timeout(&self, timeout: Duration) -> Option<Packet> {
            let encoded = self.rx_from_client.recv_timeout(timeout).ok()?;
            let raw = cobs::decode(&encoded).ok()?;
            Packet::from_bytes(&raw).ok()
        }
        /// Drain client packets until we hit a `ShellInput` or timeout.
        /// Skips Heartbeat / ShellClose / Disconnect.
        fn recv_shell_input(&self, timeout: Duration) -> Option<String> {
            let deadline = std::time::Instant::now() + timeout;
            while std::time::Instant::now() < deadline {
                let remaining = deadline - std::time::Instant::now();
                if let Some(p) = self.recv_with_timeout(remaining) {
                    if let Message::ShellInput { data } = p.message {
                        return Some(String::from_utf8_lossy(&data).to_string());
                    }
                }
            }
            None
        }
    }

    #[allow(clippy::type_complexity)] // test helper; descriptive tuple beats type alias here
    fn make_split_pair() -> (Arc<Mutex<Box<dyn Transport>>>, Box<dyn Transport>, HostSide) {
        let (c2h_tx, c2h_rx) = mpsc::channel();
        let (h2c_tx, h2c_rx) = mpsc::channel();
        let writer: Box<dyn Transport> = Box::new(ClientWriter { tx: c2h_tx });
        let reader: Box<dyn Transport> = Box::new(ClientReader { rx: h2c_rx });
        let writer = Arc::new(Mutex::new(writer));
        let host = HostSide {
            tx_to_client: h2c_tx,
            rx_from_client: c2h_rx,
        };
        (writer, reader, host)
    }

    // Tests call `run_oneshot` directly (bypassing `run()`), so
    // there is no Hello/HelloAck/ShellOpen exchange to mock —
    // the host script just emits the host prompt and proceeds.

    #[test]
    fn direct_distinguishes_lost_frame_from_idle_timeout() {
        use wiredesk_exec_core::{ExecEvent, ExecTransport};
        for error in [
            WireDeskError::Protocol("invalid timeout field".into()),
            WireDeskError::Transport("recv timeout (partial frame abandoned)".into()),
            WireDeskError::Transport("BLE reassembly: invalid fragment".into()),
        ] {
            let mut transport = SerialExecTransport {
                writer: Arc::new(Mutex::new(Box::new(SerialFailWriter))),
                reader: Box::new(QueuedReader {
                    queued: Some(Err(error)),
                }),
            };
            assert_eq!(
                transport.recv_event(Duration::ZERO).unwrap(),
                ExecEvent::FrameLost
            );
            assert_eq!(
                transport.recv_event(Duration::ZERO).unwrap(),
                ExecEvent::Idle
            );
        }
    }

    #[test]
    fn lost_frame_direct_returns_125_instead_of_trusting_shell_exit() {
        let (writer, reader, host) = make_split_pair();
        // A truncated COBS packet followed by a clean exit.
        host.tx_to_client.send(vec![5, 1, 0]).unwrap();
        host.send(Message::ShellExit { code: 0 });
        let result = run_exec_oneshot(writer, reader, "echo sample", None, 3, false);
        assert_eq!(result.unwrap(), 125);
        assert!(host.recv_shell_input(Duration::from_secs(1)).is_some());
        assert!(host.rx_from_client.try_recv().is_err());
    }

    #[test]
    fn run_oneshot_happy_path_powershell() {
        let (writer, reader, host) = make_split_pair();
        let host_thread = thread::spawn(move || {
            // PS-only mode now sends the formatted command immediately
            // — no prompt detection on this path because PS in pipe
            // mode doesn't emit one.
            let cmd = host
                .recv_shell_input(Duration::from_secs(10))
                .expect("client should send formatted command");
            assert!(cmd.contains("Get-ChildItem"), "cmd payload: {cmd:?}");
            assert!(cmd.contains("__WD_DONE_"));
            assert!(cmd.contains("$LASTEXITCODE"));
            let uuid = extract_uuid_from_payload(&cmd);
            // Every wrapper opens with READY, and the sentinel only counts
            // after it - a sentinel seen earlier is the shell echoing our
            // own source back.
            host.emit_chunk(&format!("__WD_READY_{uuid}__\r\n"));
            host.emit_chunk("file1\r\nfile2\r\n");
            host.emit_chunk(&format!("__WD_DONE_{uuid}__0\r\n"));
        });

        let code = run_exec_oneshot(writer, reader, "Get-ChildItem", None, 5, false)
            .expect("run_exec_oneshot ok");
        assert_eq!(code, 0);
        host_thread.join().expect("host thread");
    }

    #[test]
    fn run_oneshot_happy_path_ssh() {
        let (writer, reader, host) = make_split_pair();
        let host_thread = thread::spawn(move || {
            // Step 1: client sends ssh hop ONLY. Payload is held back
            // until the remote prompt is seen (avoids PS read-ahead
            // race that traps payload in PS's StreamReader buffer).
            let ssh_cmd = host
                .recv_shell_input(Duration::from_secs(10))
                .expect("client should send ssh -tt");
            assert!(ssh_cmd.starts_with("ssh -tt prod"), "got: {ssh_cmd:?}");

            // Step 2: host emits MOTD + ANSI-wrapped Starship-style
            // prompt (`➜ \x1b[K\x1b[?2004h`). Without ANSI stripping
            // is_remote_prompt would never match — checking that the
            // partial-peek branch handles real Starship.
            host.emit_chunk("Welcome to Ubuntu\r\nMOTD line\r\n");
            host.emit_chunk(
                "\x1b[1;33muser\x1b[0m in \x1b[1;36m~\x1b[0m \r\n➜ \x1b[K\x1b[?1h\x1b=\x1b[?2004h",
            );

            // Step 3: client should now send the formatted command.
            let cmd = host
                .recv_shell_input(Duration::from_secs(10))
                .expect("client should send formatted bash command");
            assert!(
                cmd.starts_with("echo __WD_READY_"),
                "cmd payload must lead with READY: {cmd:?}"
            );
            assert!(cmd.contains("docker ps"), "cmd payload: {cmd:?}");

            // Step 4: simulate ssh -tt echo + remote bash exec.
            let uuid = extract_uuid_from_payload(&cmd);
            host.emit_chunk(&format!(
                "echo __WD_READY_{uuid}__; docker ps; echo \"__WD_DONE_{uuid}__$?\"\r\n"
            ));
            host.emit_chunk(&format!(
                "__WD_READY_{uuid}__\r\nrow1\r\nrow2\r\n__WD_DONE_{uuid}__0\r\n"
            ));
        });

        let code = run_exec_oneshot(writer, reader, "docker ps", Some("prod"), 5, false)
            .expect("run_exec_oneshot ok");
        assert_eq!(code, 0);
        host_thread.join().expect("host thread");
    }

    #[test]
    fn run_oneshot_timeout_returns_124() {
        let (writer, reader, host) = make_split_pair();
        let host_thread = thread::spawn(move || {
            // Consume the cmd but never emit a sentinel.
            let _cmd = host.recv_shell_input(Duration::from_secs(10));
            thread::sleep(Duration::from_millis(2_000));
        });

        let code = run_exec_oneshot(writer, reader, "Start-Sleep 60", None, 1, false)
            .expect("run_exec_oneshot ok");
        assert_eq!(code, 124, "expected timeout exit code");
        host_thread.join().expect("host thread");
    }

    #[test]
    fn run_oneshot_propagates_nonzero_exit() {
        let (writer, reader, host) = make_split_pair();
        let host_thread = thread::spawn(move || {
            let cmd = host.recv_shell_input(Duration::from_secs(10)).expect("cmd");
            let uuid = extract_uuid_from_payload(&cmd);
            host.emit_chunk(&format!("__WD_READY_{uuid}__\r\n"));
            host.emit_chunk(&format!("__WD_DONE_{uuid}__7\r\n"));
        });

        let code = run_exec_oneshot(writer, reader, "exit 7", None, 5, false).expect("ok");
        assert_eq!(code, 7);
        host_thread.join().expect("host thread");
    }

    /// AC4 of `docs/briefs/sentinel-detection-ansi-tail.md`: command
    /// emits stdout WITHOUT trailing newline, sentinel arrives glued to
    /// it in the same wire chunk, plus Starship-style ANSI tail in the
    /// following chunk. Pre-fix run_oneshot timed out on this; now must
    /// match sentinel and clean stdout to just the JSON.
    #[test]
    fn run_oneshot_handles_unterminated_output_with_ansi_tail() {
        let (writer, reader, host) = make_split_pair();
        let host_thread = thread::spawn(move || {
            // Step 1: ssh hop sent first.
            let ssh_cmd = host
                .recv_shell_input(Duration::from_secs(10))
                .expect("client should send ssh -tt");
            assert!(ssh_cmd.starts_with("ssh -tt prod"), "got: {ssh_cmd:?}");

            // Step 2: emit a remote prompt so client sends the bash payload.
            host.emit_chunk("Welcome\r\nuser@host:~$ ");

            // Step 3: client sends the bash payload (echo READY; cmd; echo DONE).
            let cmd = host
                .recv_shell_input(Duration::from_secs(10))
                .expect("client should send bash payload");
            let uuid = extract_uuid_from_payload(&cmd);

            // Step 4: simulate the bug scenario — bash echoes the
            // payload, emits READY, runs cmd whose stdout has no
            // trailing newline, then expanded sentinel glued onto it.
            // Starship-style ANSI prompt arrives in a separate chunk.
            host.emit_chunk(&format!(
                "echo __WD_READY_{uuid}__; head -c 800 ...; echo \"__WD_DONE_{uuid}__$?\"\r\n"
            ));
            host.emit_chunk(&format!("__WD_READY_{uuid}__\r\n"));
            // The unterminated output + sentinel in one chunk:
            host.emit_chunk(&format!(
                "{{\"hits\":{{\"total\":42}},\"aggs\":\"x\"}}__WD_DONE_{uuid}__0\r\n"
            ));
            // ANSI Starship tail in following chunk — must NOT confuse
            // the parser, sentinel was already detected above.
            host.emit_chunk(
                "\x1b[1m\x1b[7m%\x1b[27m\x1b[1m\x1b[0m \r\n\x1b[1;33muser\x1b[0m \r\n\
                 ➜ \x1b[K\x1b[?2004h",
            );
        });

        let code = run_exec_oneshot(writer, reader, "head -c 800 ...", Some("prod"), 5, false)
            .expect("run_exec_oneshot ok");
        assert_eq!(code, 0, "should complete with exit 0, not timeout");
        host_thread.join().expect("host thread");
    }

    /// Extract the UUID embedded in the `format_command` payload so
    /// the host-side test thread can build the matching expanded
    /// sentinel.
    fn extract_uuid_from_payload(payload: &str) -> String {
        let marker = "__WD_DONE_";
        let start = payload.find(marker).expect("uuid marker") + marker.len();
        let after = &payload[start..];
        let end = after.find("__").expect("uuid end");
        after[..end].to_string()
    }

    #[test]
    fn args_default_timeout_is_90_seconds() {
        // Worst-case 1 MB clipboard image transfer over 11 KB/s wire is ~80 s,
        // so the IPC mode default needs ≥ 90 s to avoid false 124 timeouts.
        let args = Args::try_parse_from(["wd"]).expect("parse");
        assert_eq!(args.timeout, 90);
    }

    #[cfg(target_os = "macos")]
    fn sample_request() -> IpcRequest {
        IpcRequest {
            cmd: "echo sample".into(),
            ssh: None,
            timeout_secs: 5,
            compress: false,
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn submitted_exec_streams_once_and_never_resubmits_after_a_lost_reply() {
        use std::net::Shutdown;
        use std::os::unix::net::UnixStream;
        use wiredesk_exec_core::ipc::{read_connect, write_response};

        let warning = wiredesk_exec_core::ExecError::FrameLost.to_string();
        let incomplete = "wd: IPC reply incomplete; command may have run and was not retried";
        for (terminal, expected) in [
            (Some(IpcResponse::Exit(23)), (23, None)),
            (
                Some(IpcResponse::TransportUnavailable(warning.clone())),
                (125, Some(format!("wd: {warning}"))),
            ),
            (None, (125, Some(incomplete.into()))),
        ] {
            let (client, mut peer) = UnixStream::pair().unwrap();
            write_response(&mut peer, &IpcResponse::Stdout(Vec::new())).unwrap();
            write_response(&mut peer, &IpcResponse::Stdout(b"prefix\n".to_vec())).unwrap();
            if let Some(reply) = terminal {
                write_response(&mut peer, &reply).unwrap();
            }
            peer.shutdown(Shutdown::Write).unwrap();
            let mut out = Vec::new();
            assert_eq!(submitted_exec(client, sample_request(), &mut out), expected);
            assert_eq!(out, b"prefix\n");
            assert!(
                matches!(read_connect(&mut peer).unwrap(), IpcConnect::Exec(r)
                if r.cmd == "echo sample" && r.ssh.is_none() && r.timeout_secs == 5 && !r.compress)
            );
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        }

        // A silent peer received the request, but the initial ack timed out.
        let (client, mut peer) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(30)))
            .unwrap();
        let expected = (125, Some(incomplete.to_owned()));
        assert_eq!(
            submitted_exec(client, sample_request(), &mut Vec::new()),
            expected
        );
        assert!(matches!(
            read_connect(&mut peer).unwrap(),
            IpcConnect::Exec(_)
        ));
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);

        // A write failure also can't tell us how much the GUI received.
        let (client, peer) = UnixStream::pair().unwrap();
        drop(peer);
        assert_eq!(
            submitted_exec(client, sample_request(), &mut Vec::new()),
            expected
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn classify_terminal_response_transport_unavailable_is_125() {
        use wiredesk_exec_core::ipc::IpcResponse;

        // TransportUnavailable → exit 125 (transport class) with a
        // `wd: <msg>` stderr diagnostic.
        let (code, diag) = classify_terminal_response(&IpcResponse::TransportUnavailable(
            "transport reconnecting — retry shortly".into(),
        ))
        .expect("terminal");
        assert_eq!(code, 125);
        assert_eq!(
            diag.as_deref(),
            Some("wd: transport reconnecting — retry shortly")
        );

        // Error → exit 1 (host class), distinct from 125.
        let (code, diag) =
            classify_terminal_response(&IpcResponse::Error("boom".into())).expect("terminal");
        assert_eq!(code, 1);
        assert_eq!(diag.as_deref(), Some("wd: host error: boom"));

        // Exit passes the code through with no diagnostic.
        let (code, diag) = classify_terminal_response(&IpcResponse::Exit(42)).expect("terminal");
        assert_eq!(code, 42);
        assert!(diag.is_none());

        // Stdout is non-terminal.
        assert!(classify_terminal_response(&IpcResponse::Stdout(b"x".to_vec())).is_none());
    }

    #[test]
    fn args_compress_propagates_to_ipc_request() {
        // Smoke: an IpcRequest built from --compress true carries the
        // flag through bincode unchanged. This is the only thin glue
        // path between clap args and the wire protocol; clap itself
        // is well-tested.
        let req = wiredesk_exec_core::ipc::IpcRequest {
            cmd: "echo hi".into(),
            ssh: None,
            timeout_secs: 90,
            compress: true,
        };
        let mut buf = Vec::new();
        wiredesk_exec_core::ipc::write_request(&mut buf, &req).unwrap();
        let mut r = std::io::Cursor::new(buf);
        let decoded = wiredesk_exec_core::ipc::read_request(&mut r).unwrap();
        assert!(
            decoded.compress,
            "compress flag must round-trip through bincode wire format"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn try_interactive_socket_missing_socket_returns_none() {
        // No listener at the path → connect fails → `Ok(None)` so the caller
        // falls back to the direct-serial interactive bridge. No handshake,
        // no raw-mode toggle, no banner side effects.
        let bogus = std::env::temp_dir().join(format!(
            "wd-interactive-missing-{}.sock",
            uuid::Uuid::new_v4()
        ));
        let _ = std::fs::remove_file(&bogus);
        let res = try_interactive_socket_at(&bogus, "", "wiredesk-term").expect("no hard error");
        assert!(
            res.is_none(),
            "absent socket must yield Ok(None) for serial fallback"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn try_interactive_socket_unresponsive_gui_falls_back() {
        // Socket is present (GUI-like listener bound) but the peer never sends a
        // HelloAck — a wedged/stale relay. handshake hits its deadline and
        // returns Ok(None), so try_interactive_socket_at must fall back
        // (Ok(None)) rather than propagate an error and abort the command.
        // Only interactive sessions can fall back after writing the handshake.
        use std::os::unix::net::UnixListener;

        // Short path: Unix socket paths are capped at SUN_LEN (~104 bytes on
        // macOS), and the usual long /var/folders temp dir + a full UUID blows
        // past it for a real `bind`.
        let path = std::path::PathBuf::from("/tmp").join(format!(
            "wd-si-{}.sock",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        ));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).expect("bind silent listener");
        // Accept + drain the term's frames but deliberately answer nothing.
        let accept = thread::spawn(move || {
            if let Ok((mut sock, _)) = listener.accept() {
                let mut sink = [0u8; 1024];
                // Read until the term closes its half (after its handshake
                // deadline), then drop. Never write a HelloAck.
                while let Ok(n) = sock.read(&mut sink) {
                    if n == 0 {
                        break;
                    }
                }
            }
        });

        let res = try_interactive_socket_at(&path, "", "wiredesk-term").expect("no hard error");
        assert!(
            res.is_none(),
            "present-but-silent GUI socket must yield Ok(None) for serial fallback"
        );
        drop(accept);
        let _ = std::fs::remove_file(&path);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn try_socket_first_missing_socket_returns_none() {
        let bogus = Path::new("/tmp").join(format!("wd-missing-{}.sock", uuid::Uuid::new_v4()));
        assert_eq!(
            try_socket_first(&bogus, "echo sample", None, 5, false),
            None
        );
    }
}
