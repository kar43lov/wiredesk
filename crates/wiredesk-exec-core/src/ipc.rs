//! Unix-socket IPC protocol between the GUI's IPC handler and the
//! `wd --exec` client. Length-prefixed (u32 BE + bincode payload),
//! reject any frame larger than 16 MB to keep a malformed peer from
//! exhausting memory on a stray big-length read.
//!
//! We use bincode (not the COBS+CRC framing from `wiredesk-protocol`)
//! because Unix sockets already give us a reliable byte-stream — the
//! extra framing layer would just be overhead. Length-prefix is the
//! canonical "split-the-stream" answer here.

use std::io::{self, Read, Write};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use wiredesk_protocol::packet::Packet;

/// One client → server message: the command to run + its parameters.
/// One per connection — the IPC handler enforces a single-in-flight
/// queue at the acceptor level, so there's no per-connection
/// multiplexing to worry about.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IpcRequest {
    pub cmd: String,
    pub ssh: Option<String>,
    pub timeout_secs: u64,
    /// Opt-in `--compress` mode (gzip+base64 stdout wrapping). Field
    /// added at the end of the struct so bincode positional encoding
    /// stays append-friendly. Single-binary deployment in this project
    /// (GUI and `wd` ship from the same workspace) means there's no
    /// version-mismatch window where an old client would send a payload
    /// without this field — bincode 1.x doesn't honour `serde(default)`
    /// on missing fields, so we keep the field unconditional and rely
    /// on lock-step rebuild instead.
    pub compress: bool,
}

/// Interactive-open payload: the client requests a streaming PTY shell
/// (interactive `wd`) rather than a one-shot `--exec`. Carries the shell
/// to launch and the initial terminal geometry so the GUI relay can
/// originate the single `ShellOpenPty { shell, cols, rows }` to the host.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IpcInteractiveOpen {
    pub shell: String,
    pub cols: u16,
    pub rows: u16,
}

/// First frame of every IPC connection: the connection-kind discriminator.
/// `Exec` is the existing one-shot `wd --exec` path (now wrapped instead of
/// sending a bare `IpcRequest`); `Interactive` opens a bidirectional PTY
/// stream that carries `Packet`s after the handshake.
///
/// All three read/write sites (term exec client, term interactive client,
/// GUI acceptor) change together in one lock-step rebuild — an old client
/// that sends a bare `IpcRequest` frame will fail to decode here, which is
/// the intended fail-closed behaviour (see `connect_frame_rejects_legacy_bare_request`).
/// Adding a new wrapper enum (not overloading `IpcRequest`) follows the
/// hand-rolled-protocol extension rule.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum IpcConnect {
    Exec(IpcRequest),
    Interactive(IpcInteractiveOpen),
    /// Independent browser packet relay; does not claim a shell slot.
    Browser,
}

/// Server → client stream: zero or more `Stdout` frames followed by
/// exactly one terminal frame (`Exit` on success, `Error` on a failure
/// the handler decided to surface to the caller — e.g. transport drop
/// mid-run, runner returning Closed).
///
/// `TransportUnavailable` is a distinct terminal variant (not folded
/// into `Error`) so the term side can map it to exit 125 (transport
/// class) instead of exit 1 (host error). This can be a refusal before
/// submission (e.g. the GUI is reconnecting) or an unreliable result
/// after a discarded frame. Output may have streamed before this reply.
/// Callers must not infer that the command is safe to repeat.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum IpcResponse {
    Stdout(Vec<u8>),
    Exit(i32),
    Error(String),
    TransportUnavailable(String),
}

/// Defensive cap so a malformed peer can't trick us into allocating a
/// 4 GB buffer on a single bad u32 length-prefix. 16 MB is generous
/// even for the largest realistic stdout chunk (typical `wd --exec`
/// docker-logs output is ~200 KB).
///
/// Public so the term's `IpcStreamTransport` (which frames the same way
/// but reads through a *stateful* partial-frame accumulator to survive
/// mid-frame read timeouts) enforces the identical cap rather than
/// duplicating the constant.
pub const MAX_FRAME_BYTES: u32 = 16 * 1024 * 1024;

/// Write a length-prefixed frame: u32 BE byte count, then `payload`.
pub fn write_frame<W: Write>(w: &mut W, payload: &[u8]) -> io::Result<()> {
    let len = u32::try_from(payload.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame payload {} exceeds u32::MAX", payload.len()),
        )
    })?;
    w.write_all(&len.to_be_bytes())?;
    w.write_all(payload)?;
    Ok(())
}

/// Read from a cloned blocking IPC socket until cancelled, including in
/// the middle of a frame. The read timeout is shared with the original
/// socket, which should only be used for writes while the relay runs.
///
/// On macOS, shutting down the read half concurrently with recv can
/// strand the reader even with a timeout. Signal cancellation, shut down
/// only the write half to notify the peer, then join before dropping it.
#[cfg(target_os = "macos")]
pub fn relay_reader(
    stream: &std::os::unix::net::UnixStream,
    cancelled: impl Fn() -> bool,
) -> io::Result<impl Read> {
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    struct Reader<F> {
        stream: UnixStream,
        cancelled: F,
    }

    impl<F: Fn() -> bool> Read for Reader<F> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            use io::ErrorKind::{Interrupted, TimedOut, WouldBlock};

            while !(self.cancelled)() {
                // Retry only this read. read_exact keeps bytes already read.
                match self.stream.read(buf) {
                    Err(e) if matches!(e.kind(), WouldBlock | TimedOut | Interrupted) => continue,
                    result => return result,
                }
            }
            Ok(0)
        }
    }

    let stream = stream.try_clone()?;
    stream.set_read_timeout(Some(Duration::from_millis(100)))?;
    Ok(Reader { stream, cancelled })
}

/// Read a length-prefixed frame. Reject lengths > MAX_FRAME_BYTES so
/// we don't allocate gigabytes on a malformed peer.
pub fn read_frame<R: Read>(r: &mut R) -> io::Result<Vec<u8>> {
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf)?;
    let len = u32::from_be_bytes(len_buf);
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame length {len} exceeds {MAX_FRAME_BYTES}-byte cap"),
        ));
    }
    let mut buf = vec![0u8; len as usize];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

fn bincode_to_io(e: bincode::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("bincode: {e}"))
}

/// Encode + frame an `IpcRequest`.
pub fn write_request<W: Write>(w: &mut W, req: &IpcRequest) -> io::Result<()> {
    let bytes = bincode::serialize(req).map_err(bincode_to_io)?;
    write_frame(w, &bytes)
}

/// Decode a framed `IpcRequest` from the stream.
pub fn read_request<R: Read>(r: &mut R) -> io::Result<IpcRequest> {
    let bytes = read_frame(r)?;
    bincode::deserialize(&bytes).map_err(bincode_to_io)
}

/// Encode + frame an `IpcConnect` dispatch frame (the first frame of
/// every connection).
pub fn write_connect<W: Write>(w: &mut W, conn: &IpcConnect) -> io::Result<()> {
    let bytes = bincode::serialize(conn).map_err(bincode_to_io)?;
    write_frame(w, &bytes)
}

/// Decode the framed `IpcConnect` dispatch frame from the stream.
pub fn read_connect<R: Read>(r: &mut R) -> io::Result<IpcConnect> {
    use bincode::Options;
    let bytes = read_frame(r)?;
    // The new unit variant would otherwise accept a legacy bare request
    // whose string length happens to equal its enum tag, ignoring the tail.
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .reject_trailing_bytes()
        .deserialize(&bytes)
        .map_err(bincode_to_io)
}

/// Encode + frame a `Packet` for the interactive stream. After the
/// `IpcConnect::Interactive` handshake both directions carry `Packet`s;
/// we reuse the exact serial wire codec (`Packet::to_bytes` — header +
/// payload + CRC, **without** COBS since the Unix socket is already a
/// reliable byte-stream) wrapped in the same length-prefix framing as
/// every other IPC frame. A packet whose payload exceeds `MAX_PAYLOAD`
/// is rejected by `to_bytes`; the encoded frame is additionally capped
/// by `write_frame`/`read_frame`'s `MAX_FRAME_BYTES`.
pub fn write_packet_frame<W: Write>(w: &mut W, packet: &Packet) -> io::Result<()> {
    let bytes = packet
        .to_bytes()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("packet encode: {e}")))?;
    write_frame(w, &bytes)
}

/// Decode a framed `Packet` from the interactive stream. Oversize length
/// prefixes are rejected by `read_frame` before allocation; a malformed
/// packet body (bad magic / CRC / truncated payload) surfaces as an
/// `InvalidData` error rather than a panic.
pub fn read_packet_frame<R: Read>(r: &mut R) -> io::Result<Packet> {
    let bytes = read_frame(r)?;
    Packet::from_bytes(&bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("packet decode: {e}")))
}

/// Encode + frame an `IpcResponse`.
pub fn write_response<W: Write>(w: &mut W, resp: &IpcResponse) -> io::Result<()> {
    let bytes = bincode::serialize(resp).map_err(bincode_to_io)?;
    write_frame(w, &bytes)
}

/// Decode a framed `IpcResponse` from the stream.
pub fn read_response<R: Read>(r: &mut R) -> io::Result<IpcResponse> {
    let bytes = read_frame(r)?;
    bincode::deserialize(&bytes).map_err(bincode_to_io)
}

/// Default socket path used by GUI (acceptor) and `wd --exec` (client).
/// Single source of truth so one side renaming the path can't drift
/// from the other.
///
/// On macOS we use `~/Library/Application Support/WireDesk/wd-exec.sock`
/// — same dir as `config.toml`, GUI already maintains it. On other
/// platforms (non-Mac builds of the term binary) we fall back to
/// `$TMPDIR/wd-exec.sock` so cross-compilation doesn't break; in
/// practice IPC is Mac-only and the term's `try_socket_first` is
/// cfg-gated to skip the connect altogether on non-Mac.
pub fn default_socket_path() -> PathBuf {
    if cfg!(target_os = "macos") {
        if let Some(home) = std::env::var_os("HOME") {
            let mut p = PathBuf::from(home);
            p.push("Library");
            p.push("Application Support");
            p.push("WireDesk");
            p.push("wd-exec.sock");
            return p;
        }
    }
    let mut p = std::env::temp_dir();
    p.push("wd-exec.sock");
    p
}

#[cfg(test)]
mod tests {
    #[test]
    fn browser_connect_is_appended_without_changing_existing_tags() {
        let mut bytes = Vec::new();
        write_connect(&mut bytes, &IpcConnect::Browser).unwrap();
        assert_eq!(bytes, vec![0, 0, 0, 4, 2, 0, 0, 0]);
        assert_eq!(
            read_connect(&mut Cursor::new(bytes)).unwrap(),
            IpcConnect::Browser
        );
    }
    use super::*;
    use std::io::Cursor;

    #[test]
    fn frame_round_trip_empty_payload() {
        let mut buf = Vec::new();
        write_frame(&mut buf, b"").unwrap();
        let mut r = Cursor::new(buf);
        let read = read_frame(&mut r).unwrap();
        assert!(read.is_empty());
    }

    #[test]
    fn frame_round_trip_small_payload() {
        let mut buf = Vec::new();
        write_frame(&mut buf, b"hello world").unwrap();
        let mut r = Cursor::new(buf);
        let read = read_frame(&mut r).unwrap();
        assert_eq!(read, b"hello world");
    }

    #[test]
    fn frame_round_trip_large_payload() {
        // 1 MB chunk — within cap, common for big docker-logs output.
        let payload = vec![0xABu8; 1_000_000];
        let mut buf = Vec::new();
        write_frame(&mut buf, &payload).unwrap();
        let mut r = Cursor::new(buf);
        let read = read_frame(&mut r).unwrap();
        assert_eq!(read.len(), 1_000_000);
        assert_eq!(read[0], 0xAB);
    }

    #[test]
    fn frame_rejects_oversize_length_prefix() {
        // Forge a length-prefix above the 16 MB cap. read_frame must
        // refuse before allocating the buffer.
        let mut bad = Vec::new();
        bad.extend_from_slice(&(MAX_FRAME_BYTES + 1).to_be_bytes());
        let mut r = Cursor::new(bad);
        let err = read_frame(&mut r).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn request_round_trip() {
        let req = IpcRequest {
            cmd: "docker ps".into(),
            ssh: Some("prod-box".into()),
            timeout_secs: 90,
            compress: false,
        };
        let mut buf = Vec::new();
        write_request(&mut buf, &req).unwrap();
        let mut r = Cursor::new(buf);
        let decoded = read_request(&mut r).unwrap();
        assert_eq!(decoded, req);
    }

    #[test]
    fn ipc_request_roundtrip_with_compress() {
        for compress in [false, true] {
            let req = IpcRequest {
                cmd: "ls".into(),
                ssh: None,
                timeout_secs: 30,
                compress,
            };
            let mut buf = Vec::new();
            write_request(&mut buf, &req).unwrap();
            let mut r = Cursor::new(buf);
            let decoded = read_request(&mut r).unwrap();
            assert_eq!(decoded.compress, compress);
            assert_eq!(decoded, req);
        }
    }

    #[test]
    fn ipc_request_old_payload_compatibility() {
        // bincode 1.x is positional and does NOT honour `serde(default)`
        // for missing fields — an old payload (without the `compress`
        // field) deserialised into the new struct triggers an EOF
        // error. Document the limitation: this project ships GUI and
        // `wd` from the same workspace via lock-step rebuilds, so
        // there's no real-world mismatch window. Test asserts the
        // current strict behaviour so we notice if bincode evolves
        // (or if we swap encoders later).
        //
        // We simulate the "old payload" by serialising a tuple-shape
        // with only the legacy fields and feeding it to read_request.
        #[derive(serde::Serialize)]
        struct LegacyRequest {
            cmd: String,
            ssh: Option<String>,
            timeout_secs: u64,
        }
        let legacy = LegacyRequest {
            cmd: "ls".into(),
            ssh: None,
            timeout_secs: 5,
        };
        let bytes = bincode::serialize(&legacy).unwrap();
        let mut buf = Vec::new();
        write_frame(&mut buf, &bytes).unwrap();
        let mut r = Cursor::new(buf);
        let result = read_request(&mut r);
        assert!(
            result.is_err(),
            "old payload without compress field must fail to deserialise (lock-step deployment guarantees no real mismatch)"
        );
    }

    #[test]
    fn ipc_request_payload_size_under_cap() {
        // Even with the new compress field, the encoded request for a
        // realistic 4 KB cmd payload stays well under MAX_FRAME_BYTES.
        let req = IpcRequest {
            cmd: "x".repeat(4096),
            ssh: Some("prod".into()),
            timeout_secs: 90,
            compress: true,
        };
        let mut buf = Vec::new();
        write_request(&mut buf, &req).unwrap();
        assert!(
            (buf.len() as u32) < MAX_FRAME_BYTES,
            "encoded request must fit under {MAX_FRAME_BYTES}-byte cap, got {}",
            buf.len()
        );
    }

    #[test]
    fn response_round_trip_all_variants() {
        for resp in [
            IpcResponse::Stdout(b"row1\nrow2\n".to_vec()),
            IpcResponse::Stdout(Vec::new()),
            IpcResponse::Exit(0),
            IpcResponse::Exit(124),
            IpcResponse::Exit(-1),
            IpcResponse::Error("transport closed".into()),
            IpcResponse::TransportUnavailable("transport reconnecting — retry shortly".into()),
        ] {
            let mut buf = Vec::new();
            write_response(&mut buf, &resp).unwrap();
            let mut r = Cursor::new(buf);
            let decoded = read_response(&mut r).unwrap();
            assert_eq!(decoded, resp);
        }
    }

    #[test]
    fn connect_frame_exec_round_trip() {
        let conn = IpcConnect::Exec(IpcRequest {
            cmd: "docker ps".into(),
            ssh: Some("prod-box".into()),
            timeout_secs: 90,
            compress: true,
        });
        let mut buf = Vec::new();
        write_connect(&mut buf, &conn).unwrap();
        let mut r = Cursor::new(buf);
        let decoded = read_connect(&mut r).unwrap();
        assert_eq!(decoded, conn);
    }

    #[test]
    fn connect_frame_interactive_round_trip() {
        let conn = IpcConnect::Interactive(IpcInteractiveOpen {
            shell: "powershell.exe".into(),
            cols: 120,
            rows: 40,
        });
        let mut buf = Vec::new();
        write_connect(&mut buf, &conn).unwrap();
        let mut r = Cursor::new(buf);
        let decoded = read_connect(&mut r).unwrap();
        assert_eq!(decoded, conn);
    }

    #[cfg(unix)]
    #[test]
    fn connect_frame_interactive_round_trip_via_unix_pair() {
        use std::os::unix::net::UnixStream;
        use std::thread;

        let (mut a, mut b) = UnixStream::pair().expect("UnixStream::pair");
        let writer = thread::spawn(move || {
            write_connect(
                &mut a,
                &IpcConnect::Interactive(IpcInteractiveOpen {
                    shell: "pwsh".into(),
                    cols: 80,
                    rows: 24,
                }),
            )
            .unwrap();
        });
        match read_connect(&mut b).unwrap() {
            IpcConnect::Interactive(open) => {
                assert_eq!(open.shell, "pwsh");
                assert_eq!(open.cols, 80);
                assert_eq!(open.rows, 24);
            }
            other => panic!("expected Interactive, got {other:?}"),
        }
        writer.join().expect("writer thread");
    }

    #[test]
    fn connect_frame_rejects_oversize_length_prefix() {
        // Same defensive cap applies to the dispatch frame decode.
        let mut bad = Vec::new();
        bad.extend_from_slice(&(MAX_FRAME_BYTES + 1).to_be_bytes());
        let mut r = Cursor::new(bad);
        let err = read_connect(&mut r).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn connect_frame_rejects_legacy_bare_request() {
        // Lock-step cutover contract: a legacy client that writes a bare
        // `IpcRequest` frame (pre-IpcConnect wire format) must NOT decode
        // as an `IpcConnect`. bincode is positional — the enum prepends a
        // u32 variant tag, so the legacy fields shift and deserialisation
        // fails cleanly instead of silently mis-parsing. Documents that
        // the three cutover sites (Task 7) must land together.
        let legacy = IpcRequest {
            cmd: "ls".into(),
            ssh: None,
            timeout_secs: 5,
            compress: false,
        };
        let mut buf = Vec::new();
        write_request(&mut buf, &legacy).unwrap();
        let mut r = Cursor::new(buf);
        let result = read_connect(&mut r);
        assert!(
            result.is_err(),
            "legacy bare IpcRequest frame must fail to decode as IpcConnect (lock-step cutover contract)"
        );
    }

    fn interactive_message_corpus() -> Vec<wiredesk_protocol::message::Message> {
        use wiredesk_protocol::message::Message;
        vec![
            Message::Hello {
                version: 1,
                client_name: "mac-term".into(),
            },
            Message::HelloAck {
                version: 1,
                host_name: "win-host".into(),
                screen_w: 2560,
                screen_h: 1440,
            },
            Message::ShellOpenPty {
                shell: "powershell.exe".into(),
                cols: 120,
                rows: 40,
            },
            Message::ShellInput {
                data: b"Get-Process\r".to_vec(),
            },
            Message::PtyResize {
                cols: 100,
                rows: 30,
            },
            // ShellOutput may carry arbitrary bytes incl. NUL.
            Message::ShellOutput {
                data: vec![0, 1, 0xFF, b'o', b'k', 0x1B, b'[', b'0', b'm'],
            },
            Message::ShellExit { code: 0 },
            Message::ShellClose,
            Message::Disconnect,
            Message::Heartbeat,
        ]
    }

    #[test]
    fn packet_frame_round_trip_cursor() {
        for msg in interactive_message_corpus() {
            let packet = Packet::new(msg.clone(), 7);
            let mut buf = Vec::new();
            write_packet_frame(&mut buf, &packet).unwrap();
            let mut r = Cursor::new(buf);
            let decoded = read_packet_frame(&mut r).unwrap();
            assert_eq!(decoded.seq, 7, "seq preserved for {msg:?}");
            assert_eq!(decoded.message, msg, "message round-trips");
        }
    }

    #[cfg(unix)]
    #[test]
    fn packet_frame_round_trip_via_unix_pair() {
        use std::os::unix::net::UnixStream;
        use std::thread;

        let corpus = interactive_message_corpus();
        let (mut a, mut b) = UnixStream::pair().expect("UnixStream::pair");
        let sent = corpus.clone();
        let writer = thread::spawn(move || {
            for (i, msg) in sent.into_iter().enumerate() {
                write_packet_frame(&mut a, &Packet::new(msg, i as u16)).unwrap();
            }
        });
        for (i, msg) in corpus.into_iter().enumerate() {
            let decoded = read_packet_frame(&mut b).unwrap();
            assert_eq!(decoded.seq, i as u16);
            assert_eq!(decoded.message, msg);
        }
        writer.join().expect("writer thread");
    }

    #[test]
    fn packet_frame_rejects_oversize_length_prefix() {
        // Same 16 MB cap applies to the packet frame decode — a forged
        // length prefix must be refused before allocation, not panic.
        let mut bad = Vec::new();
        bad.extend_from_slice(&(MAX_FRAME_BYTES + 1).to_be_bytes());
        let mut r = Cursor::new(bad);
        let err = read_packet_frame(&mut r).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn packet_frame_rejects_truncated_body() {
        // A frame whose length prefix is valid but body is a truncated /
        // corrupt packet (bad magic) must surface as InvalidData, not panic.
        let mut buf = Vec::new();
        write_frame(&mut buf, &[0xDE, 0xAD, 0xBE, 0xEF]).unwrap();
        let mut r = Cursor::new(buf);
        let err = read_packet_frame(&mut r).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn packet_frame_rejects_short_read() {
        // Length prefix promises 8 bytes but the stream ends early —
        // read_frame's read_exact returns UnexpectedEof, propagated as Err.
        let mut bad = Vec::new();
        bad.extend_from_slice(&8u32.to_be_bytes());
        bad.extend_from_slice(&[0x57, 0x44]); // only 2 of 8 promised bytes
        let mut r = Cursor::new(bad);
        assert!(read_packet_frame(&mut r).is_err());
    }

    #[test]
    fn default_socket_path_contains_wd_exec_sock() {
        let p = default_socket_path();
        let s = p.to_string_lossy();
        assert!(
            s.ends_with("wd-exec.sock"),
            "socket path must end with the canonical name: {s}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unix_stream_pair_request_response_streaming() {
        // End-to-end: spawn a thread that writes a Request and a few
        // Stdout responses, read them on the other half. Exercises
        // the actual UnixStream/SocketPair path the IPC handler will use.
        use std::os::unix::net::UnixStream;
        use std::thread;

        let (mut a, mut b) = UnixStream::pair().expect("UnixStream::pair");

        let writer = thread::spawn(move || {
            let req = IpcRequest {
                cmd: "echo hi".into(),
                ssh: None,
                timeout_secs: 5,
                compress: false,
            };
            write_request(&mut a, &req).unwrap();
            write_response(&mut a, &IpcResponse::Stdout(b"hi\n".to_vec())).unwrap();
            write_response(&mut a, &IpcResponse::Exit(0)).unwrap();
        });

        let req = read_request(&mut b).unwrap();
        assert_eq!(req.cmd, "echo hi");
        match read_response(&mut b).unwrap() {
            IpcResponse::Stdout(bytes) => assert_eq!(bytes, b"hi\n"),
            other => panic!("expected Stdout, got {other:?}"),
        }
        assert!(matches!(
            read_response(&mut b).unwrap(),
            IpcResponse::Exit(0)
        ));

        writer.join().expect("writer thread");
    }
}
