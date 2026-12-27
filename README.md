# WireDesk

[![CI](https://github.com/kar43lov/wiredesk/actions/workflows/ci.yml/badge.svg)](https://github.com/kar43lov/wiredesk/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-2021-orange.svg)](https://www.rust-lang.org/)
![Platforms](https://img.shields.io/badge/platforms-macOS%20%7C%20Windows-lightgrey.svg)

Control a nearby **Windows PC** from a **Mac or another Windows PC**.
WireDesk carries keyboard, mouse and clipboard data over USB serial or Bluetooth.
The computers need no IP connection to each other.

**[Инструкция на русском — что купить, как соединить провода и запустить WireDesk](docs/setup.md)**

[Parts list](#hardware) · **[FT232H wiring](#ft232h-wiring)** · [Build](#build) · [First connection](#run) ·
[Features](#what-wiredesk-does) · [Security](#security-model) · [Status](#status)

## Problem

You work at two computers side by side. You can see the Windows desktop,
but you want to use one keyboard, mouse and clipboard even when the machines
cannot reach each other over a network.

## Solution

Install the **host** on the PC you control. Install **one client** on the
computer whose keyboard and mouse you use.

| Computer | Program | What it does |
|---|---|---|
| Windows host | `wiredesk-host.exe` | Runs in the notification area and accepts input in the signed-in session |
| Mac client | `WireDesk.app` | Captures input, syncs the clipboard and can show the Windows desktop or a browser tab |
| Windows client | `wiredesk-client.exe` | Captures input and syncs the clipboard |
| Mac terminal (optional) | `wiredesk-term`, abbreviated `wd` | Opens a Windows shell or runs a single command alongside the Mac app |

Use the host monitor for the first test. On a Mac, **Экран Windows** also lets
you see snapshots over the same link. For smooth video, use an HDMI capture card.

> **Use only with trusted devices and permission to control the host.**
> The serial link has no login prompt. Access includes shell commands,
> screen contents and clipboard data. Read the [security model](#security-model)
> before connecting.

## Hardware

The tested serial setup uses two FT232H boards and three wires plus a shield.
These are the AliExpress options used for the order. Check the selected variant
if the store opens a different one.

| Qty | Part | Selection |
|---|---|---|
| 2 | [SIMPLE ROBOT FT232H](https://aliexpress.ru/item/32817551273.html?sku_id=64694661545) | USB-A plug, UART mode, `AD0` / `AD1` / `GND` pins. Use a USB-C adapter with data support where needed. |
| 1 length | [Shielded UL2547 cable](https://aliexpress.ru/item/4000927083807.html?sku_id=10000011259425196) | Black, `3Cores`, `24AWG x 2meter`. Cut to the shortest practical length. |

### FT232H wiring

**Unplug both boards from USB before wiring.** Solder the wires to the boards
or fit headers. Insulate exposed joints. Use compatible 3.3 V UART logic.

```text
Host FT232H             Client FT232H
AD0 (TX) ─────────────► AD1 (RX)
AD1 (RX) ◄───────────── AD0 (TX)
GND      ────────────── GND
GND      ─── shield ─── × insulate
5V, 3V3  ×              × 5V, 3V3
```

Each board takes power from its own USB port. **Never connect the power pins.**
Connect the shield at one end only and use a separate wire for ground.
Start at **115200 baud** on both ends. Once connected, [test higher speeds](#run).

### CH340 alternative

For two CH340 USB-to-TTL adapters, follow the same TX → RX, RX ← TX and
GND ↔ GND wiring. Check the pinout of each adapter. Wire colours vary.
A plain USB-to-USB cable or RS-232 adapter will not work with this wiring.

### Ports and display options

- **Drivers and ports.** Compare the port list before and after plugging in each board.
  In Windows, open Device Manager → Ports (COM & LPT). If needed, install
  [FTDI VCP](https://ftdichip.com/drivers/vcp-drivers/) or [WCH CH341SER](https://www.wch-ic.com/downloads/CH341SER_EXE.html).
  On a Mac, run `ls /dev/cu.*` and use the new device.
- **Optional video.** Connect the host HDMI output to a capture card and its
  USB output to the client. View it in QuickTime Player or VLC. An HDMI
  splitter lets a single output feed both a monitor and the capture card.
- **Wireless option.** [Bluetooth Classic (RFCOMM)](docs/bluetooth-transport.md#setup)
  works on both clients. Bluetooth LE is a slower fallback for Mac clients.

## Build

Build the same revision on both computers. Install [Git](https://git-scm.com/downloads)
and [stable Rust](https://rust-lang.org/learn/get-started/). Windows needs
the Visual Studio C++ build tools and Windows SDK. On a Mac, install the
Xcode Command Line Tools (`xcode-select --install`).

```sh
git clone https://github.com/kar43lov/wiredesk.git
cd wiredesk
git rev-parse --short HEAD
```

Run the command for each computer from the repository root. Start the
programs in the order shown under [Run](#run).

| Role | Build | Start |
|---|---|---|
| Windows host | `cargo build --release -p wiredesk-host` | `.\target\release\wiredesk-host.exe` |
| Mac client | `./scripts/build-mac-app.sh` | `open target/release/WireDesk.app` |
| Windows client | `cargo build --release -p wiredesk-client` | `.\target\release\wiredesk-client.exe` |
| Optional Mac terminal | `cargo build --release -p wiredesk-term` | `./target/release/wiredesk-term` |

**Prebuilt binaries.** Check [Releases](https://github.com/kar43lov/wiredesk/releases)
for published builds. The [release workflow](.github/workflows/release.yml)
creates drafts for tagged versions with the Mac app, Mac terminal and
Windows host. Build the Windows client from source.

## Run

By default, the clipboard syncs text and images in both directions and
receives files from the host, even with input capture off. To restrict
sharing, configure the client while the host is closed.

1. **On the host**, launch `wiredesk-host.exe`. Right-click its tray icon
   near the clock (check hidden icons) → **Show Settings…**. Select
   **USB-Serial**, the host port (e.g. `COM7`), **Baud** `115200` and the
   primary Windows display resolution. Click **Restart** if you changed anything.
2. **On the client**, start WireDesk. On Mac, grant [Accessibility](#configuration)
   when prompted. Open **Settings → Connection**, select **USB-Serial**,
   the client's own port (e.g. `/dev/cu.usbserial-140` or `COM4`) and the
   same baud rate. Set **Display → Host screen** to the host resolution.
   Save and restart the client if you made changes.
3. **Test input.** Wait for **Connected to** and the host name. Open Notepad
   on Windows, click **Capture Input** on the client and type a few letters.
   Press **Cmd+Esc** on Mac or **Ctrl+Esc** on Windows to release input.
   Copy a short line on one machine and paste it on the other.
4. **Optional speed increase.** On FT232H, try `1000000` and then `3000000`
   on both ends. Restart both programs and repeat the test at each speed.
   The [reference pair](docs/briefs/ft232h-upgrade.md) reached about 300 KB/s
   at 3 Mbaud. If the link drops, return to the last reliable speed.

**Stuck on Connecting?** Check both local port names, matching baud rates
and whether another app holds a port. Unplug both adapters before checking
the crossed data wires and common ground. **Connected but no picture?**
Capture Input only forwards input. Use the host monitor, HDMI capture or
[Mac desktop view](#windows-desktop-view-opt-in-macos-client).

### Configuration

Explicit launch flags override saved settings. Defaults are `COM3` on Windows,
`/dev/cu.usbserial-120` on Mac, `115200` baud and `2560×1440`. Logs sit next
to the settings file.

| Program | Configuration | Logs |
|---|---|---|
| Windows host | `%APPDATA%\WireDesk\config.toml` | `host.log.*` |
| Windows client | `%APPDATA%\WireDesk\client.toml` | `client.log.*` |
| Mac client | `~/Library/Application Support/WireDesk/config.toml` | `client.log.*` |

**Mac permission.** Open System Settings → Privacy & Security → Accessibility.
Add and enable the copy of `WireDesk.app` you launch. If running the bare
binary, select `wiredesk-client` instead. The app checks every two seconds.
A new ad-hoc signature after a rebuild can require granting access again.
See [signing and launch options](docs/run.md).

**Windows startup.** For elevated logon, install the host in an
administrator-protected directory such as `C:\Program Files\WireDesk`
before enabling **Run on startup (as admin)**. Never point an elevated
task at a user-writable build directory. See [setup and updates](docs/run.md#системный-автозапуск-хоста).

## What WireDesk does

### Remote browser (macOS client)

In **Settings → Браузер через Windows**, choose **Открыть браузер**
to open the local viewer. **Скопировать ссылку** copies the access link.
Keep it private because it contains the access key.

The Mac app serves the viewer on port `19223` and the Chrome DevTools
Protocol relay on `127.0.0.1:19222`. The optional helper enables
`http://wiredesk.localhost/` without a port number. Browser access requires
host generation 4 or later and a separate Chrome profile on Windows.
Both shell slots remain free. See [browser setup](docs/browser.md).

### Windows desktop view (opt-in, macOS client)

With a generation-5 host, **Экран Windows** displays the existing primary
Windows desktop in either the Mac application or the browser panel. JPEG
frames are requested about once a second while enabled; input uses the
existing link. Both shell slots remain available. The panel requires the
same private key for frames and input, and the host opens no additional
network listener. Press `Ctrl+Cmd+Enter` to enter or exit [desktop view](docs/browser.md#весь-экран-windows).

### Input

- **Keyboard and mouse** from the client to the host, including X1/X2 side buttons (Back/Forward). Input is injected on Windows via `SendInput` using **scancodes**, so any keyboard layout works — Cyrillic included.
- **OS-level capture**, not just window-level: a CGEventTap on macOS, a `WH_KEYBOARD_LL` hook on Windows. System shortcuts are intercepted before the local OS sees them, so `Cmd+Space` reaches the host as `Win+Space` and `Cmd+C`/`Cmd+V` as `Ctrl+C`/`Ctrl+V`.
- **Toggle capture** with `Cmd+Esc` (`Ctrl+Esc` on a Windows client); input returns to the local machine when released. Capture pauses by itself when the window loses focus, so other apps keep their shortcuts.
- **Fullscreen input** with `Cmd+Enter` (`Ctrl+Enter` on Windows) captures input on the selected display. Exiting releases it. Use [desktop view](#windows-desktop-view-opt-in-macos-client) on Mac if you also want to see Windows in the same window.
- **Karabiner-Elements compensation** for people who remap `left_command ↔ left_option` so one physical keyboard suits both operating systems. A Settings checkbox re-swaps the modifiers on the way out, so `Cmd+V` still arrives as `Ctrl+V`.

### Clipboard

- **Clipboard sync** transfers up to 256 KiB of UTF-8 text, 20 MiB of encoded PNG data or one file up to 20 MiB in either direction. On a live link both ends check for changes about every 40 ms. The client confirms an isolated text copy after 80 ms and waits for 200 ms of quiet during rapid selection changes. Transfer time depends on the link.
- **File sharing is directional.** The client receives files from the host by default. To send a file the other way, enable **Send files to host** and check **Receive files** on the host. The client has separate send and receive switches for text, images and files.
- **Cancel** on any transfer in flight — abort a large image without dropping the session.
- **Dictation on Mac.** A synthetic `Cmd+V` wakes the clipboard reader immediately. The client waits up to 4 seconds for a pending text send and gives the host another 400 ms to apply it.

### The link, and living with it

- **Automatic reconnect.** After ten consecutive corrupt frames, each side can reopen its serial port independently. The client shows `Reconnecting…` while it retries.
- **Serial-port dropdown with auto-detect** on the host: ports are listed with a chip hint (`COM7 — FT232H`, `COM5 — CH340`), and `Detect` recognises WCH CH340 (VID `0x1A86`) and FTDI FT232H/R/2232/4232 (VID `0x0403`).
- **Changing ports or speed** requires a restart. Use **Restart** in the host settings and the save-and-restart button in the client.
- **Terminal on Mac.** [Set up `wd`](#client-macos--terminal-wd) for an interactive shell or a single command.

> **Ctrl+Alt+Del cannot be sent.** The button in WireDesk cannot open the secure Windows screen. Use the host keyboard for that action.

## What WireDesk does NOT do

- Smooth video streaming. Use HDMI capture for motion. Desktop view requests individual frames.
- Bulk or multi-file transfers. Clipboard file sync handles one file up to 20 MiB at a time.
- Audio

## Security model

Reporting process and supported versions: [`SECURITY.md`](SECURITY.md).

**WireDesk has no application-level authentication or encryption.** The
`Hello` / `HelloAck` handshake exchanges names and protocol versions.
A connected peer can inject input, read the primary desktop, open a shell
with the host process's privileges and exchange files.

- **Serial.** Restrict physical access to the adapters and cable.
- **Bluetooth LE.** Since September 2026 both GATT characteristics require encryption by default. The Mac finds the service by UUID. The name is advisory.
- **Bluetooth Classic / RFCOMM.** The host requests authenticated, encrypted connections by default. Pair only trusted devices and check the host address.
- Keep `require_encryption = true` in the relevant `[bluetooth]` or `[rfcomm]` section. Setting it to `false` removes this protection.

Received files are stored in the WireDesk cache and placed on the clipboard. The receiver sanitizes file names but does not inspect the contents. Treat incoming files as you would any other download.

The Mac IPC socket (`wd-exec.sock`) is chmod 0600, and its directory is narrowed to 0700 before the socket is bound — so the brief moment when the socket still carries umask-derived permissions is not reachable by another local user.

## Client reference

### Client (Windows) — `wiredesk-client.exe`

The Windows and Mac clients share the same interface with these platform differences.

| | macOS | Windows |
|---|---|---|
| Keyboard hijack | CGEventTap (needs Accessibility permission) | `WH_KEYBOARD_LL` hook (no permission needed) |
| Release capture | `Cmd+Esc` | `Ctrl+Esc` |
| Toggle fullscreen | `Cmd+Enter` | `Ctrl+Enter` |
| Toggle Windows desktop view | `Ctrl+Cmd+Enter` | unavailable |
| Status area | menu bar item, progress shown as text | tray icon, progress shown in the tooltip |
| Files on the clipboard | `NSPasteboard` file URL | `CF_HDROP` |
| Transport | serial, BLE or RFCOMM | serial or RFCOMM (no BLE) |
| `wd` / `wd --exec` | yes | not yet |

On upgrade, if `client.toml` is missing, the client reads an older
`config.toml` that contains client settings such as `client_name` or
`send_text` and no host settings such as `host_name`, `run_on_startup` or
`start_browser`. The first save, including a window move, writes only
`client.toml`. The original file stays in place. For a host, mixed or
ambiguous file, the client retains only explicit clipboard restrictions.
If you set only a port and baud rate by hand, enter those settings again
or copy the desired fields into `client.toml`.

While WireDesk has focus, `Ctrl+Esc` toggles capture locally. Windows
reserves **Ctrl+Alt+Del** and **Win+L**. Release capture before typing a
local password.

### Client (macOS) — terminal (`wd`)

From the repository root on Mac, after building `wiredesk-term`, define
`wd` for this shell. The path is valid even after changing directories.

```bash
export PATH="$PWD/target/release:$PATH"
alias wd=wiredesk-term
wd --exec 'Write-Output "WireDesk OK"'
wd
```

Press `Ctrl+]` on an English keyboard layout to return to the local shell.
Use `wd --shell powershell` or `wd --shell cmd` to choose a shell.

#### `wd` port/baud auto-resolve

For direct serial access, an explicit `--port` wins. Otherwise `wd` tries a single detected WCH/FTDI adapter, the GUI configuration and finally the default port. Baud is independent of port detection. It comes from `--baud`, the configuration or the `115200` default. The banner reports the source of each value.

Keep the Mac app connected for simultaneous use. The banner shows
`interactive via GUI IPC` when the app shares its connection. With the
app closed, `interactive via direct serial` means the terminal owns the port.

Through the app, a host of generation 2 or later supports one ConPTY shell
and one non-interactive command at the same time. A second interactive
shell gets `shell busy`. A generation-1 host has a single shared slot.
Use `Ctrl+]` to exit the interactive shell. `Ctrl+C` and `Ctrl+D` go to the
host. Resizing the terminal also updates the remote console.

### Run a single command (`--exec` mode)

Use `--exec` to run one command and return its output and exit code.

```bash
wd --exec 'Get-ChildItem'
wd --exec 'exit 7'       # returns 7
wd --exec --ssh dev 'pwd'
wd --exec --compress --ssh dev 'ls -l /usr/bin'
```

This skips raw mode and the interactive bridge entirely. The CLI sends the command wrapped in a UUID-tagged sentinel and reads the host's output until that sentinel line is seen, strips the prompt / banner / echoed command, and exits with the same code the command produced.

**If `wd --exec` warns about a damaged frame or an incomplete IPC reply, check the remote result before running the command again.** The command may have run and some output may already have reached stdout. In either case `wd` returns 125 without retrying. Update both the Mac app and the CLI for this check. It covers errors the client detects on the shared link. A packet that disappears without a detectable error can still go unnoticed.

`--compress` sends large text results such as logs or JSON over the link as gzip and base64. It works with host PowerShell and with bash over `--ssh`. PowerShell writes text with LF line endings in both modes. Compression buffers the result, so skip it for short responses or when you need live output. See the [usage guide](docs/wd-exec-usage.md) for exit codes and PowerShell encoding limits.

An explicit PowerShell `exit` keeps the preceding output and the process status, including with `--compress`. Update both the client and the host to get the complete output of a fast-exiting process. If a descendant keeps an output pipe open, `--timeout` still limits the wait.

PowerShell errors return a nonzero status. If the command changes files or
data, check the status before starting the next step. For encoding and
scripting details see [Host environment quirks](docs/wd-exec-usage.md#host-environment-quirks).

SSH runs on the Windows host. It must be able to reach the remote machine
and resolve the alias. See [command examples and limitations](docs/wd-exec-usage.md).

## Protocol

Serial packets use COBS framing and CRC-16. The client sends `Hello` version 1.
The host advertises its capabilities in `HelloAck.version`. Generation 2
adds parallel shell slots, 3 adds receive progress, 4 adds the browser
channel and 5 adds desktop requests. Update the Mac app and CLI first,
then the host. See [protocol details](docs/architecture.md#protocol-wiredesk-protocol)
and the [message definitions](crates/wiredesk-protocol/src/message.rs).

## Architecture

The [architecture guide](docs/architecture.md) covers the host, both clients,
the shared protocol and transports, clipboard sync and shell sessions.

For development on Mac, run `cargo build --workspace` and `cargo test --workspace`.
To check the Windows client from Mac, install the target and linker.

```bash
rustup target add x86_64-pc-windows-gnu
brew install mingw-w64
cargo clippy -p wiredesk-client --target x86_64-pc-windows-gnu --all-targets -- -D warnings
cargo build -p wiredesk-client --target x86_64-pc-windows-gnu
```

A native Windows build (`.\scripts\build-win-client.ps1`) embeds the application icon.

## Status

The macOS client and Windows host are in daily use on real hardware.
See [known limitations](docs/known-limitations.md) for platform differences.

The macOS workspace test run on 2026-12-26 covered the following components.

| Component | Tests |
|---|--:|
| `wiredesk-client` (GUI, input, clipboard) | 402 |
| `wiredesk-host` (Windows agent) | 207 |
| `wiredesk-exec-core` (shared `wd --exec` runner) | 120 |
| `wiredesk-protocol` (framing, COBS, CRC-16) | 95 |
| `wiredesk-transport` (serial, BLE, RFCOMM, port detection) | 78 |
| `wiredesk-term` (`wd` CLI) | 50 |
| `wiredesk-core` (shared types, clipboard files) | 31 |
| `wiredesk-browser` and `wiredesk-browser-cli` | 18 |
| **Total passed** | **1001** |

Six tests were skipped. Three require the system clipboard, one changes
Windows startup settings, and two cover deferred mixed text/image handling.

**Maturity by area:**

| Area | State |
|---|---|
| Input, clipboard (text / image / single file), fullscreen | Stable |
| Serial transport, auto-recovery from a frame-error storm | Stable |
| `wd` / `wd --exec` shell over the same link (macOS) | Stable |
| Windows client | Native build, tests and offline GUI startup verified. Physical input and a two-PC Windows session still need a live test. |
| Bluetooth Classic (RFCOMM) transport | Live-verified Mac ↔ Win11 on a fixed channel with pairing required; SDP lookup does not work from macOS |
| Bluetooth LE transport | Works, but slower than serial; kept as a fallback |
| Multi-file clipboard, directories, smooth video | Out of scope by design |

## License

MIT
