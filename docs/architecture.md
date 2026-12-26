# WireDesk Architecture

Внутренние детали реализации: module maps, threading, протокол, clipboard sync, keyboard hijack, shell-over-serial, дизайн-решения. Обзорная версия — в [`README.md`](../README.md).

---

## Module maps

### Desktop requests (generation 5)

`Browser` opcode остаётся `0x50`; новый kind `OPEN_DESKTOP = 8` выбирает
внутренний `RequestSocket`, а не произвольный TCP-адрес. `Hello.version = 1`
не меняется, хост сообщает `HelloAck.version = 5`. Mac проверяет поколение
до открытия потока; IPC повторяет проверку перед отправкой в канал.

`apps/wiredesk-host/src/desktop.rs` принимает только запрос JPEG основного
монитора и ограниченные JSON-действия ввода. GDI-захват и JPEG-сжатие идут
на worker потока; shell-loop не блокируется. Данные в памяти, без файла,
нового сетевого порта, shell или clipboard. Общий Hub ограничивает потоки
и количество неподтверждённых чанков для браузера и экрана вместе.
Неполный запрос при FIN возвращает RESET и освобождает поток.

Mac-панель проверяет owner-key и точные Host/Origin перед открытием потока.
Нативный viewer получает кадр через тот же защищённый localhost-маршрут,
декодирует его вне GUI-потока и хранит только последний кадр. Ввод Mac-окна
идёт прежним транспортом; mapper берёт пропорции фактического кадра.
Каждый viewer запрашивает максимум один кадр за раз; выключенный viewer
не создаёт запросов кадров. Подробности управления — `docs/browser.md`.

### Host (`apps/wiredesk-host/src/`)

```
main.rs                — entry, single-instance, init_logging, config merge,
                          run_windows() / run_dev_loop() split
config.rs              — HostConfig, load/save TOML, merge_args via ArgMatches
logging.rs             — tracing-appender rolling daily + LogTracer bridge,
                          install_panic_hook() (separate from init_logging
                          to avoid leaking global hook in tests)
session.rs             — Session<T,I> state machine, current_state(), client_name()
session_thread.rs      — spawn() generic over injector cfg, SessionStatus enum,
                          derive_status() pure helper
ui/
  mod.rs               — module routing, dead_code allows for non-Windows
  format.rs            — pure validators (validate_baud/port/dimension),
                          format_mac_launch_command, status_color;
                          re-exports port classification (classify_ports →
                          Vec<DetectedPort>, AdapterKind CH34x VID 0x1A86 /
                          FTDI VID 0x0403 / OtherUsb / NonUsb, target_indices,
                          enumerate_ports_now) from wiredesk-transport::detect
                          — shared with wiredesk-term's startup port auto-detect
  icons.rs             — shared embedded PNG bytes (ICON_GREEN/YELLOW/GRAY_BYTES)
                          + app-icon.ico bytes — used by tray + settings status
  settings_window.rs   — #[cfg(windows)] nwg builder UI grouped into Frame
                          blocks (Connection / Display / System), bottom
                          button-bar (Save & Restart + Save primary), Detect
                          button, status ImageFrame, runtime icon load via
                          nwg::Icon::builder().source_bin (no PE-resource
                          path due to mingw fallback)
  tray.rs              — #[cfg(windows)] TrayUi using icons.rs constants, popup menu
  autostart.rs         — HKCU\...\Run via windows::Win32::System::Registry
                          (own implementation, no auto-launch crate)
  single_instance.rs   — CreateMutexW("WireDeskHostSingleton") + drop=close,
                          try_acquire_with_retry (5×100ms) для Save & Restart race
  status_bridge.rs     — session_thread → nwg::Notice via Arc<Mutex<SessionStatus>>
```

### Client (`apps/wiredesk-client/src/`)

Дополнительно к `keyboard_tap.rs` / `keymap.rs` / `clipboard.rs`:

```
monitor.rs             — NSScreen FFI wrapper (objc2-app-kit) под cfg(macos),
                          MonitorInfo { index, name, frame, size },
                          list_monitors(), resolve_target_monitor(preferred, &monitors)
                          (pure helper для fullscreen orchestration)
link.rs                — LinkSupervisor: владеет парой reader/writer, respawn +
                          reopen транспорта с backoff на disconnect/storm.
                          LinkContext (shared-Arc'и, переживающие реконнект),
                          spawn_link/spawn_supervisor, StormCounter-интеграция,
                          link_up-гейт для IPC (true только после HelloAck)
```

---

## Threading (client)

Клиент делит serial-порт на два независимых хэндла через `Transport::try_clone()`. Пара reader/writer живёт под надзором **LinkSupervisor** (`link.rs`) и пересоздаётся при реконнекте:

- **writer_thread** (`link.rs`) — единственный отправитель. Блокируется на `outgoing_rx.recv_timeout(2s)`. Пакет → отправляет немедленно. Таймаут → шлёт Heartbeat. UI кладёт пакеты в канал и не ждёт. При выходе **возвращает `outgoing_rx`** через JoinHandle — канал переживает реконнект, клоны `outgoing_tx` у остальных потоков остаются валидными.
- **reader_thread** (`link.rs`) — единственный получатель. recv() в цикле, диспатчит на `events_tx` для UI. Держит `IncomingClipboard`, `StormCounter` (детект frame-error storm: 10 подряд `Protocol`-ошибок) и liveness-budget (6s idle / 30s busy без единого пакета = тихая смерть host'а). Поднимает `link_up` на HelloAck, опускает на любом выходе.
- **supervisor thread** (`link.rs::spawn_supervisor`) — слушает `reconnect_request_rx` (UI шлёт `()` на каждый Disconnected; стартовое подключение — первый же запрос из main). Teardown старой пары через shared shutdown-флаг (send/recv могут никогда не ошибиться — флаг обязателен), reopen транспорта с backoff 1s→2s→…→30s cap, respawn пары, новый Hello. Дубли запросов дренируются ДО спавна нового линка.
- **Поток буфера обмена** следит за счётчиком операционной системы и передаёт `ClipOffer` и `ClipChunk` через `outgoing_tx` после рукопожатия. Поток продолжает работу при переподключении.
- **Горячие клавиши.** На Mac события слушает отдельный поток с `CGEventTap`, на Windows — поток с клавиатурным хуком. Оба передают команды захвата и полноэкранного режима через канал. Промежуточный поток ждёт команду, кладёт её в очередь окна и будит интерфейс. Системный обработчик клавиатуры не ждёт доступа к интерфейсу.

Для неподвижного окна клиент запрашивает перерисовку через 50 мс в фокусе и через 100 мс в фоне. Во время захвата, просмотра экрана, полноэкранного режима и восстановления окна остаются 16 мс. Это значения таймера. События окна, горячие клавиши и смена состояния соединения могут разбудить интерфейс раньше. При каждом `HelloAck` клиент определяет фактический транспорт, включая переход с Bluetooth на запасной последовательный порт.

Host-сторона зеркально: `session_thread.rs` обёрнут в `'reopen` loop — storm или fatal `Transport`-ошибка разбирает Session (`into_injector`, внутри `release_all` против залипших клавиш), ждёт 500ms (Win COM close асинхронный) и переоткрывает порт с тем же backoff.

## Data flow

```
Client (macOS)                          Host (Windows)
  egui captures input                     Session::tick() loop
  → InputMapper.send_*(outgoing_tx)         → recv Packet via serial
  → outgoing_tx (mpsc channel)              → handle_packet
  → writer_thread.send()                    → InputInjector::key_down/mouse_move/...
  → SerialTransport::send()                 → Win32 SendInput API
```

---

## Protocol (`wiredesk-protocol`)

Packet: `[magic "WD"][type][flags][seq:u16][len:u16][payload][crc16]`, COBS-framed over serial.

27 message types: HELLO/HELLO_ACK (handshake with screen resolution **и поколением протокола хоста** — см. ниже), 5 input types (mouse move/button/scroll, key down/up), 3 clipboard types (offer/chunk/ack) + ClipDecline (0x23), heartbeat/error/disconnect, 8 shell types (open/input/output/close/closed/exit + ShellOpenPty + PtyResize) 5 pty-slot types (PtyOpen/PtyInput/PtyOutput/PtyClose/PtyExit, 0x48–0x4C) и RxProgress (0x4D, клиент → хост, с поколения 3).

Ввод — fire-and-forget. Clipboard — fire-and-forget chunks (256 байт), reassembly по `index`. ACK-сообщения определены в протоколе, но в текущей реализации не используются (CRC на пакетном уровне даёт достаточную защиту для MVP). Heartbeat: каждые 2 сек, timeout 6 сек idle / 30 сек busy (3 пропущенных).

**MAX_PAYLOAD = 4096** (bumped 512→4096 в `feat/wd-exec-fixes` для типичных ES `_search` через `wd --exec`). Matched bump SerialTransport frame limit `MAX_FRAME_SIZE = 8192` в `crates/wiredesk-transport/src/serial.rs` — иначе 4 KB packet silently дискар'дился receiver'ом.

---

## Bluetooth Classic Transport (RFCOMM)

Основной Bluetooth-режим — `transport = "rfcomm"`. Замер пробами 2026-09-11 на эталонной паре: ~120 KB/s в обе стороны, RTT 10 мс (BLE на тех же радио — 4–5 KB/s). Разбор — [`docs/bluetooth-transport.md`](bluetooth-transport.md). Module map:

```
crates/wiredesk-transport/src/framing.rs   — COBS-стрим SerialTransport'а как переиспользуемый
                                             FrameReader/encode_frame (блочное чтение, resync на
                                             oversize; одиночный 0x00 = пустой кадр = keepalive)
crates/wiredesk-transport/src/rfcomm/
  mod.rs      — RfcommFactoryConfig + RfcommRole {Listen, Connect} + cfg-fenced re-exports
  common.rs   — parse/format BT-адреса, RecvState (partial-frame timeout), IdleKeepalive
                (поток шлёт 0x00 после keepalive_ms тишины — держит ACL-линк вне sniff-mode)
  mac.rs      — клиент на IOBluetooth (objc2-io-bluetooth 0.3): SDP query → channel →
                openRFCOMMChannelAsync; delegate (define_class!) складывает байты в очередь,
                recv() её вычитывает. Все колбэки IOBluetooth приходят на main run loop —
                ожидание через condvar, а на main-потоке — через CFRunLoopRunInMode.
  win.rs      — Winsock AF_BTH/BTHPROTO_RFCOMM через socket2: Listen (хост) — bind, listen,
                SDP-запись через WSASetServiceW, accept внутри recv(); Connect (Windows-клиент) —
                WSALookupServiceBeginW/NextW по UUID хоста, connect_timeout. SO_BTH_AUTHENTICATE
                + SO_BTH_ENCRYPT на listener'е (require_encryption).
  stub.rs     — Linux.
```

Роли: хост всегда сервер, клиент всегда клиент — в отличие от BLE, Windows-клиент работает. `try_clone` — write-only handle (как у BLE); на Windows writer и keepalive получают собственный дубликат сокета через `Socket::try_clone`, чтобы блокирующее чтение не держало запись. `recv()` возвращает `"recv timeout"` каждые 10 мс без данных (`RECV_POLL`, как у serial) — session-loop'ы обеих сторон на это рассчитаны (heartbeat, liveness), и этот же интервал задаёт темп исходящего потока: хост отдаёт вывод shell'а и clipboard только между вызовами `recv`.

**Config** (`wiredesk-core::RfcommConfig`): service_uuid, peer_address, channel (0 = SDP), connect_timeout_secs, keepalive_ms, require_encryption.

## Bluetooth LE Transport (Plan C) — fallback

Старшая альтернатива — BLE GATT между Mac (Central) и Win11 (Peripheral). Выбирается через `transport = "bluetooth"`. Живьём 4–5 KB/s (медленнее CH340): адаптер хоста BT 4.2 без 2M PHY, интервал соединения задаёт macOS, WinRT-notify идёт по одному на событие — крейтом это не лечится. См. user-facing guide [`docs/bluetooth-transport.md`](bluetooth-transport.md). Module map:

```
crates/wiredesk-transport/src/bluetooth/
  mod.rs        — BluetoothFactoryConfig + cfg-fenced submodule re-exports
                  (BluetoothLeTransport одинакового имени на всех platform'ах)
  uuids.rs      — fixed v4 UUIDs: SERVICE / TX_CHAR (Notify Win→Mac) /
                  RX_CHAR (WriteWithResponse Mac→Win)
  fragment.rs   — pure-logic chunking/reassembly. ChunkHeader (4 bytes:
                  packet_id u16-le + chunk_idx u8 + total_chunks u8),
                  max_chunk_payload(att_mtu) → 240 для default MTU=247,
                  split_packet, Reassembler с per-packet_id bitmap +
                  5s stale-sweep
  runtime.rs    — EmbeddedRuntime — wrapper над tokio multi-thread runtime
                  (2 worker threads + thread name "wiredesk-ble"),
                  block_on/spawn для sync↔async bridging
  reconnect.rs  — pure helper next_backoff(attempt) → 0s/2s/4s/8s/16s/30s
                  capped, should_retry(attempt, max). AC4-aware (first
                  attempt immediate). Runtime hookup в Mac/Win deferred
                  на follow-up.
  mac.rs        — #[cfg(target_os="macos")] BLE Central через btleplug 0.11.
                  Inner { peripheral, rx_char, incoming_rx, ... } за Arc;
                  scan_and_connect (events stream + cached peripherals
                  poll), notification_pump async task (notifications →
                  Reassembler → COBS → Packet → mpsc), sync send/recv
                  через runtime.block_on. Drop aborts pump task.
  win.rs        — #[cfg(target_os="windows")] BLE Peripheral через
                  windows-rs WinRT GattServiceProvider. tx_char.NotifyValueAsync
                  для send, rx_char.WriteRequested handler для recv с
                  request.Respond() для WithResponse-ack. Drop stops
                  advertising.
  stub.rs       — #[cfg(not(any(macos, windows)))] safe placeholder для
                  Linux dev-machines: open() возвращает Err.
```

**Sync facade pattern**: btleplug и windows-rs BLE — async-only, остальной WireDesk codebase sync. Вместо async-trait conversion'а на всех callsite'ах, BluetoothLeTransport владеет `EmbeddedRuntime` и через `block_on` exposes sync `Transport::send/recv`. Cost: 2 worker threads на runtime + минорный overhead block_on.

**try_clone — write-only split**: BLE не позволяет открыть второй connection к peer'у. Cloned handle share'ит `Arc<Inner>` но `is_owner=false` → `recv()` returns Err. Client'ская `main.rs` после Tasks 8/9 переключена на `reader_transport = open_transport(...)` (original, recv-capable) + `writer_transport = reader_transport.try_clone()?` (clone, write-only OK для send'ов).

**Factory** (`crates/wiredesk-transport/src/factory.rs`): `open_transport(&TransportConfig)` switch'ит между `SerialTransport::open`, `BluetoothLeTransport::open` и `RfcommTransport::open`. На BLE/RFCOMM failure + `transport_fallback = "serial"` — log::warn + retry serial. Unrecognised fallback strings ignored (no recurse).

**Config** (`wiredesk-core::BluetoothConfig`): single source of truth для shared fields (service_uuid, peer_name, mtu, connect_timeout_secs, reconnect_max_attempts, require_encryption) — гарантирует идентичность между host и client.

**Защита канала**: GATT-характеристики — обе, TX и RX — публикуются как `EncryptionRequired`, то есть Windows требует pairing прежде чем пойдут данные. Это единственная аутентификация на BLE-пути: сам протокол WireDesk не аутентифицирует никого, а пир матчится по service-UUID, который лежит константой в открытом репозитории. До 2026-09 стояло `Plain`, а на RX (входящее направление — события ввода и shell-input) protection level не выставлялся вовсе. Откат — `bluetooth.require_encryption = false`, host пишет warning. Живьём pairing ещё не проверялся.

**Continent compatibility**: AC0 verified live 2026-05-06. WFP-фильтры Континента работают на IP/TCP/UDP стеке; BT-радио идёт через отдельный device-driver path и не попадает в WFP. Custom service-UUID broadcast + GATT connect/read проходят без вмешательства.

**Известные ограничения / deferred**:
- Mac/Win runtime auto-reconnect (peripheral swap on disconnect, notification_pump restart) — `feat/bluetooth-reconnect-runtime` follow-up.
- Mac status-bar / Win tray BLE-status indicator — `feat/bluetooth-status-indicator` follow-up. Startup log сейчас даёт baseline visibility.
- EWMA throughput counter — deferred. Nice-to-have для bench-tool, не в AC.

---


## Clipboard sync

Симметрично на обеих сторонах:
- При активной связи обе стороны проверяют счётчик изменений примерно раз в 40 мс. Если счётчик не меняется, клиент повторно читает данные через 200 мс, хост — через 500 мс. Это позволяет заметить и данные, которые владелец буфера подготовил с задержкой. Хост сначала передаёт оставшиеся части предыдущей копии.
- Клиент сверяет хэш одиночной копии текста через 80 мс. Во время серии изменений он ждёт 200 мс после последнего изменения. Короткие проверки счётчика и подтверждение текста сами по себе не запускают чтение изображения. При неудаче первого чтения ссылки на файл предусмотрен один повтор. Когда отправка файлов выключена или нет связи, счётчик продолжает обновляться, чтобы впоследствии не отправить старую копию.
- **Три формата:** `FORMAT_TEXT_UTF8 = 0` (UTF-8 строка, лимит 256 KB), `FORMAT_PNG_IMAGE = 1` (PNG-encoded RGBA, лимит `MAX_IMAGE_BYTES = 20 MB` после encode), `FORMAT_FILE = 2` (single file, лимит `MAX_FILE_BYTES = 20 MB` content). Filename живёт inline в первом chunk: `[name_len: u16 LE][name UTF-8 bytes][content bytes...]`. Константы — в `wiredesk-protocol::message` + `wiredesk-protocol::clip_file`.
- За `ClipOffer { format, total_len }` идут пакеты `ClipChunk`. Два байта занимает индекс, на данные остаётся до 4094 байт (`MAX_PAYLOAD - 2`). Получатель собирает части по индексу в `BTreeMap<u16, Vec<u8>>`. Для файла `total_len = 2 + name.len() + content.len()`.
- **Повторное копирование.** Клиент хранит хэши каждого формата отдельно в `LastSeen`. При обычном копировании `ClipboardState::observe_text` сравнивает текст с последним значением, поэтому после одной строки можно снова передать весь блок. При автоматической вставке на Mac программа диктовки может вернуть прежнее содержимое буфера. В этом случае `suppress_restores` включает проверку четырёх последних хэшей текста до следующего обычного изменения или сброса сессии.
- Клиент считает хэш изображения по байтам RGBA, поскольку при повторном кодировании PNG байты могут измениться. Файл распознаётся по содержимому даже после переименования. На хосте последнее значение хранится в `LastKind`.
- **Pre-stamp on startup.** При создании poll thread (Mac) и `ClipboardSync::with_counters_and_toggles` (Host) текущий clipboard читается, hash стампится в `LastSeen`/`LastKind` БЕЗ отправки. Pre-stamp пробует text → image → file в порядке приоритета (`pre_stamp_file_path` helper делает stat → check_file_size → read → hash). Без этого каждый restart re-uploads то что юзер оставил в clipboard от прошлой сессии.
- **Image encode/decode:** `image 0.25` (`default-features=false, features=["png"]`), helpers `encode_rgba_to_png` / `decode_png_to_rgba` дублируются на обеих сторонах. Encode в poll thread (~50–150 ms). Decode имеет `Limits::max_alloc = 64 MB` + post-decode проверка `(w*h*4) ≤ 64 MB` (PNG-bomb защита: палеточный 8K×8K decode'ит в 256 MB RGBA).
- **File commit pipeline (receive side).** `unpack_first_chunk(payload)` → `(name, content)` → `sanitize_basename(name)` strips path components, `..` segments, Windows drive letters, Windows-reserved chars (`<>:"|?*`) и NUL → `_`, prefixes NTFS device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1..9`, `LPT1..9`) `_`. Empty → `clipboard.bin` fallback. Write в `dirs::cache_dir()/WireDesk` (Mac — `~/Library/Caches/WireDesk/`) или `%TEMP%\WireDesk\` (Win), затем `set_file_url`/`set_cf_hdrop` FFI на OS clipboard. **CRITICAL:** dedup-стамп (`set_file(hash)`/`LastKind::File(hash)`) применяется только если FFI succeeded — иначе bidirectional re-emit loop (OS clipboard not actually replaced). `in_flight_file_path` slot tracking + `reset()` cleanup на abort/disconnect — partial file не остаётся.
- **Cache vacuum.** Startup hook `run_startup_vacuum(Duration::from_secs(24 * 3600))` (обе стороны) — вычищает файлы старше 24h из cache dir через `wiredesk_core::cache_vacuum::vacuum_cache_dir`. Non-fatal: missing dir → Ok(0); per-file errors → log warn + continue.
- **Settings → Clipboard panel:** 6 независимых runtime-toggle через `Arc<AtomicBool>` — `send_images`, `receive_images`, `send_text`, `receive_text`, `receive_files`, `send_files` (последний — opt-in, default OFF). Mac — без рестарта (Arc.store() прямо из egui checkbox). Win — Save+Restart pattern (Arc читается из HostConfig при boot; respawn нужен для apply). Полезно для apps вроде Whispr Flow / Maccy которые часто пишут в clipboard.
- **Платформенные слои клиента:** один и тот же `wiredesk-client` собирается под macOS и Windows; всё, что упирается в ОС, спрятано за фасадом с реализацией на каждую платформу — `keyboard_tap` (CGEventTap ↔ `WH_KEYBOARD_LL`), `status_bar` (`NSStatusItem` ↔ `Shell_NotifyIconW`), `monitor` (`NSScreen` ↔ `EnumDisplayMonitors` + `GetDpiForMonitor`), `clipboard_files` (`NSPasteboard` ↔ `CF_HDROP` из `wiredesk-core::file_clipboard`), `mac_window` (AppKit-геометрия; на Windows — no-op, там позицией управляет winit). Общий код — UI, протокол, clipboard-логика, транспорт — платформы не различает. Windows-специфика поведения: хоткеи `Ctrl+Esc` / `Ctrl+Enter` вместо `Cmd+…`, прогресс в tooltip вместо текста рядом с иконкой, borderless-fullscreen поднимает уровень окна (иначе панель задач остаётся поверх), BLE недоступен (роль Peripheral занята хостом) — но `transport = "rfcomm"` работает: Windows-клиент там обычный Winsock-клиент (нужен `rfcomm.peer_address`).
- **Status UI на Mac:** (1) `format_progress("Sending clipboard", cur, total)` или `format_progress("Sending file 'X.pdf'", cur, total)` (через `current_outgoing_label` Arc<Mutex<String>> slot) рендерится как `egui::ProgressBar` с inline текстом — в chrome panel И в capture banner (для fullscreen где menu bar скрыт macOS). (2) `NSStatusItem` справа от часов через `objc2-app-kit::NSStatusBar::systemStatusBar` + `dispatch_async_f` на main queue. Idle: только глиф (монохромный template-PNG `assets/menubar-icon.png` — AppKit сам красит его под светлую/тёмную тему), active: глиф + «↑43%» / «↓67%». Click handler — TODO (custom NSObject subclass через `objc2::declare_class!` нужен).
- **Tray balloon notification (Win)** при oversize file/image: `SessionStatus::Notification(String)` slot в `StatusState` — отдельно от persistent `Connected/Waiting/Disconnected`, не overwrites tray icon color и settings status row. Surface через `nwg::TrayNotification::show(msg, title, WARNING_ICON|LARGE_ICON, None)`.
- **Tray double-click → Settings (Win):** nwg 1.0.13 не имеет нативного double-click event для tray. Workaround: `OnMousePress(MousePressLeftUp)` + `Cell<Option<Instant>>` tracking previous up — два up в окне 500ms = double-click.
- **Pass-through modifier-only events в capture mode.** `CGEventType::FlagsChanged` callback теперь возвращает `Keep` (не `Drop`) после forward'а scancodes на Host. Это позволяет Whispr Flow / push-to-talk dictation apps trigger'нуться на Ctrl+Option, при этом letter keys всё ещё intercept'ятся через `KeyDown` → Drop.
- **Edge case: interleaved offers.** Новый ClipOffer пришёл во время незавершённой reassembly → `log::warn!("incoming offer aborted previous reassembly")` + `received.clear()` + reset counters.
- **Edge case: peer disconnect.** При `TransportEvent::Disconnected` (Mac) или потере связи (Host) — `IncomingClipboard::reset()` обнуляет expected_len / format / received / counters + чистит `in_flight_file_path` (partial file removed from cache). Sender'ская `last_kind` сохраняется (после reconnect не нужно повторно слать тот же контент).
- **Edge case: oversized peer offer.** `on_offer` отвергает `total_len > MAX_*` ДО reassembly arming — без этого peer мог запросить 4GB allocation в `Vec::with_capacity` через корраптный/враждебный offer. File cap = `MAX_FILE_BYTES + MAX_FILENAME_LEN + 2`. Reject path также чистит `in_flight_file_path` (Mac через `self.reset()`, Win — focused cleanup без `pending_outbox.clear()`).
- **Edge case: non-contiguous chunks / length mismatch.** `commit()` проверяет (a) chunk indices contiguous 0..N, (b) reassembled `buf.len() == expected_len`. Иначе log warn + reset. Защита от silent corruption.
- **Edge case: ClipDecline mid-transfer.** Peer вернул `ClipDecline { format }` → reader thread зовёт `apply_clip_decline_with_label(format, &outgoing_cancel, &current_outgoing_label)` — flips `outgoing_cancel` (writer-thread drain), clears filename status-line slot (иначе "Sending file 'X.pdf'" висит до disconnect), emits format-specific toast (`FORMAT_FILE → "Peer declined file (Receive files off)"`).
- **TransferOverlay (Win) отключён** в main.rs. Topmost popup-window даже invisible забирал z-order у других окон (Total Commander не активировался кликом). Прогресс на host'е — только в логе + balloon notification на oversize.
- Mac side: `apps/wiredesk-client/src/clipboard.rs` + `apps/wiredesk-client/src/clipboard_files.rs` (NSPasteboard FFI). Host side: `apps/wiredesk-host/src/clipboard.rs` + `apps/wiredesk-host/src/clipboard_files.rs` (CF_HDROP FFI). Shared protocol types: `crates/wiredesk-protocol/src/clip_file.rs` (pack/unpack/sanitize). Shared cache helper: `crates/wiredesk-core/src/cache_vacuum.rs`. Поведенческая логика дублируется per-side — duplication приемлема (FFI surface слишком разный).

---

## Keyboard hijack (macOS)

Чтобы перехватывать системные шорткаты типа `Cmd+Space` (которые macOS интерпретирует раньше уровня приложения) — используется `CGEventTap` на сессионном уровне. Без этого `egui` видит только клавиши, которые macOS не успел обработать.

**Разрешение на Mac.** Клиент проверяет доступ в System Settings → Privacy & Security → Accessibility. Пока доступа нет, он показывает инструкцию. Примерно раз в две секунды клиент повторяет проверку. Если разрешение появилось, он пытается запустить обработчик клавиатуры без перезапуска приложения.

**Threading.**
- Отдельный thread `wiredesk-keyboard-tap` с CFRunLoop.
- В маску входят только `KeyDown`, `KeyUp` и `FlagsChanged`. Уведомления `TapDisabledByTimeout` и `TapDisabledByUserInput` поступают отдельно.
- Callback быстрый: проверяет `enabled: Arc<AtomicBool>` + `passive: Arc<AtomicBool>`. Три состояния: ACTIVE (ввод на Host, локальные хоткеи перехватываются) / PASSIVE (Cmd+Esc, Cmd+Enter, Ctrl+Cmd+Enter отправляют TapEvent в UI; остальное Keep) / IDLE (обычный ввод Mac).
- `CGEventFlags` приходят как полный bitmask текущего состояния модификаторов (не diff). `prev_flags: Arc<AtomicU64>` хранит прошлый bitmask, `cg_flag_change_to_scancodes(cur, prev)` выдаёт список (scancode, pressed) для отправки.
- При `kCGEventTapDisabled*` — re-enable через сохранённый `CFMachPortRef` (как `usize` через `Arc<AtomicUsize>`, потому что raw pointer нужно протащить в callback closure).
- Shutdown: `CFRunLoop` сохранён в `Arc<Mutex<Option<CFRunLoop>>>`. `Drop for TapHandle` вызывает `rl.stop()`, join потока с timeout 1с.

**Фокус и захват.** В каждом кадре `WireDeskApp::sync_tap_to_focus()` сверяет фокус и состояние захвата. Если горячая клавиша, смена режима или кнопка изменили захват, клиент обновляет обработчик клавиатуры в том же кадре. Возможны три режима.
- `(focused=true, capturing=true)` → `enable()` (ACTIVE) — всё на Host;
- `(focused=true, capturing=false)` → `enable_passive()` (PASSIVE) — ловим три локальных хоткея. При переходе из ACTIVE сначала вызывается `disable()`: удержанные модификаторы отпускаются на Host ровно один раз. Иначе их последующий FlagsChanged ушёл бы только в Mac, оставив Windows Ctrl нажатым. Без passive AppKit перехватывает Cmd+Esc как Cancel-button accelerator до egui.
- `(focused=false, _)` → `disable()` (IDLE) — sticky-cleanup, отправляются KeyUp для нажатых модификаторов, чтобы Host не остался с залипшим Ctrl.

**Cmd → Ctrl mapping.** Cmd OR Ctrl на Mac → Ctrl на Windows. Bit 20 (Command) или bit 18 (Control) в CGEventFlags — оба маппятся на единственный Win scancode 0x1D. Если оба нажаты одновременно — не дублируем press/release (см. тесты в `keymap::cg_flag_change_to_scancodes`).

**Локальные хоткеи.**
| Combo | Mac VK | Действие |
|-------|--------|----------|
| `Cmd+Esc` | `0x35` | Toggle capture (вкл/выкл) |
| `Cmd+Enter` | `0x24` | Toggle fullscreen |
| `Ctrl+Cmd+Enter` | `0x24` | Экран Windows на выбранном дисплее / выход |

Хоткеи обрабатываются tap-callback'ом и не передаются на Host; требуется фокус окна WireDesk. Для Ctrl+Cmd+Enter отдельная защёлка поглощает повторы и соответствующий Return-up, даже если модификаторы уже отпущены. Desktop-режим использует прежний путь fullscreen с выбором дисплея; захват включается после первого кадра. Ошибка кадра или разрыв связи освобождает ввод, повторный захват — явным Cmd+Esc.

**Файлы.** `apps/wiredesk-client/src/keyboard_tap.rs`, `keymap.rs::cgkeycode_to_scancode`, `keymap.rs::cg_flag_change_to_scancodes`. Deps: `core-graphics 0.25`, `core-foundation 0.10`, `accessibility-sys 0.1` под `cfg(target_os = "macos")`.

---

## Shell-over-serial

Опциональный канал терминала на том же serial. **Per-session pipe-vs-PTY выбор** через opcode-discriminator (бинарный protocol, не serde — расширение payload'а 0x40 байтом флага молча корраптило бы парсеров старых hosts'ов, поэтому новый opcode чище):

- `ShellOpen = 0x40 { shell }` (pipe-mode) — Host спавнит подпроцесс с `Stdio::piped()`. На Win добавлен `CREATE_NO_WINDOW` чтобы child не показывал console window. Используется `wd --exec` (sentinel detection требует чистого stdout) и GUI shell-panel (egui без ANSI parser'а). Все платформы.
- `ShellOpenPty = 0x45 { shell, cols, rows }` (PTY-mode) — Host'овский `ShellProcess::spawn(_, Some((cols, rows)))` через `portable-pty` (ConPTY на Win11 1809+; gated `cfg(target_os = "windows")` потому что forkpty конфликтует с parallel cargo test runner на macOS dev). Используется interactive `wd`. Vim/htop/ssh без `-tt`/PSReadLine стрелки + Tab autocomplete работают как в нативном ssh. Нативный CRLF-emit (no LF→CRLF translation на client'е).
- `PtyResize = 0x46 { cols, rows }` — runtime resize. wiredesk-term'овский `resize_poll_thread` каждые 500 ms через `crossterm::terminal::size()` (cadence — fast enough для vim mid-resize, slow enough не саратурировать 11 KB/s wire). Pure helper `compute_resize_packet(prev, cur)` — emit only on diff (или first tick).
- `ShellInput { data }`, `ShellOutput { data }`, `ShellClose`, `ShellExit { code }` — общие для обоих режимов.
- Re-Hello host kill'ает **оба** leftover shell-слота (ShellOpenPty не bounce'ает на "shell already open"). Term шлёт `Disconnect` после `ShellClose` чтобы host не ждал heartbeat timeout.

### Два слота на хосте (2026-09-12)

Раньше слот был один (`Session::shell`), и клиент это отражал политикой fail-fast в `shell_channel.rs`: пока открыт интерактивный `wd`, любой `wd --exec` получал `shell busy` → exit 125. Теперь у `Session` два независимых поля — `exec: Option<ShellProcess>` (pipe, `wd --exec`) и `pty: Option<PtySlot>` (ConPTY, интерактивный `wd`), и они живут параллельно.

**Адресация на проводе.** Ни один существующий opcode не поменял payload (то же правило, что и у ShellOpenPty). Вместо этого pty-слот получил свой набор: `PtyOpen = 0x48 { shell, cols, rows }` (байт в байт как ShellOpenPty), `PtyInput = 0x49`, `PtyOutput = 0x4A`, `PtyClose = 0x4B` (без ack — релей и так игнорировал `ShellClosed`), `PtyExit = 0x4C`. `PtyResize` (0x46) остался общим.

**Совместимость.** `ShellOpenPty` (0x45) сохранён как *legacy*-открытие: хост ставит `PtySlot::legacy = true`, общается на старых opcode'ах и занимает обе половины (`ShellOpen` в этом состоянии отвечает "shell already open"). Так работает и старый клиент, и direct-serial режим `wiredesk-term`, когда GUI закрыт. Обратное направление решает `HelloAck.version`: хост объявляет `HOST_PROTO_VERSION` (2 — pty-слот, 3 — ещё и `RxProgress`), клиент читает поле (раньше связывал `..`) и шлёт `Pty*` только при `pty_slot_supported(version)`. `Hello` остаётся версией 1 навсегда — хост отвергает любую другую, и поднять её значило бы сломать каждый новый клиент против непересобранного хоста.

**Коды ошибок** разделены по слотам, потому что клиент маршрутизирует `Message::Error` **по коду, а не по тексту**: `ERR_SHELL_BUSY = 2` / `ERR_SHELL_SPAWN = 3` — exec-слот и legacy-pty, `ERR_PTY_BUSY = 4` / `ERR_PTY_SPAWN = 5` — выделенный pty-слот.

**Справедливость канала.** `pump_shell_events` обходит слоты в порядке `[Pty, Exec]` (`pump_order`), и пока консолью пользуются (ввод, resize или вывод за последние `PTY_QUIET_BEFORE_FULL_EXEC` = 2 с), exec получает `PUMP_BUDGET_EXEC_SHARED` = 16 КБ за такт вместо 64 КБ (`exec_pump_budget`). Причина — `transport.send` блокирующий, и `tick` не зовёт `recv` пока шлёт: полный бюджет это ~218 мс тишины на serial (на RFCOMM запись только ставит байты в очередь стека — см. «Буферизующие каналы» ниже). Бюджет считается **в байтах**: мелкие чтения из шелла склеиваются и режутся на полные пакеты по `MAX_PAYLOAD`. До 14.09.2026 он считался в чтениях, PowerShell отдаёт по строке на чтение, и скорость `wd --exec` упиралась в частоту тактов, а не в провод — 200 КБ строками шли 31 с против 2.5 с одним куском.

**Буферизующие каналы (RFCOMM, BLE).** Там `send` возвращается, как только Bluetooth-стек поставил байты в свою очередь, а размер буфера отправки у `AF_BTH` не настраивается. Бюджет такта ничего не дозирует: 14.09.2026 выгрузка при наборе в консоли шла так же быстро, как соло, а эхо ждало за очередью 0.84 с. Поэтому клиент на таком транспорте (`Transport::buffers_sends`) при открытой консоли раз в ≤50 мс шлёт `RxProgress { bytes }` — сколько байт shell-вывода (`ShellOutput` + `PtyOutput`) он декодировал с рукопожатия. Хост (`ShellFlow`) держит exec-вывода «в пути» не больше `EXEC_INFLIGHT_CAP` = 16 КБ и доливает его по мере подтверждений, так что exec идёт со скоростью канала, а эхо стоит в очереди не больше чем за 16 КБ чужого вывода. Канал сохраняет порядок, поэтому подтверждённый счётчик покрывает самые ранние отправки, и доля exec в неподтверждённом считается по очереди его отправок: вывод самой консоли в лимит не входит, иначе консоль, печатающая со скоростью канала, держала бы exec на нуле всё это время. Подтверждения не двигаются 1 с (`RX_PROGRESS_STALL`) — хост считает вывод доставленным и до первого отчёта с новыми байтами возвращает exec обычный байтовый бюджет: потерянный отчёт или консоль, уже закрытая на Mac, не должны сводить exec к 16 КБ в секунду. Отчёт не расходует пакет такта: хост читает один пакет за такт, а такт с большим выводом консоли на RFCOMM блокируется на полсекунды — отчёты, идущие до 20 в секунду, иначе копились бы перед Ctrl+C сотнями (`MAX_REPORTS_PER_TICK`). Клиент шлёт отчёты только хосту поколения ≥ 3: старый хост посчитал бы незнакомый опкод битым кадром, а десять подряд — штормом и переоткрыл бы порт. На serial отчёты не шлются: там дозирует блокирующая запись, а поток отчётов вставал бы перед нажатиями у хоста, читающего один пакет за такт.

**На стороне клиента** `ExecEventSlot` стал парой (`exec_bridge::ShellSlots`), reader раскладывает входящее по opcode'у, а `shell_channel::try_acquire` принимает флаг `dual` (из `HostInfo.proto_version`). 🔴 Fallback «слот пуст → отдать соседу» работает **только** в legacy-режиме: в dual запоздалый `ShellExit` от exec-слота (его drain упёрся в 30-секундный cap, хост ответил позже) попал бы в консоль, а релей завершает сессию по `ShellExit` — терминал владельца схлопнулся бы от чужого хвоста.

`ShellProcess` в host'е — `enum Backend { Pipe { child: Child }, #[cfg(target_os = "windows")] Pty { child: Box<dyn portable_pty::Child + Send + Sync>, master: Box<dyn MasterPty + Send> } }`. На Mac dev все pty-связанные tests pаботают cfg(not(windows)) и проверяют возврат `Err("PTY-mode shell is only supported on Windows host")`. AC1-AC4 (vim, ssh без -tt, PSReadLine, git editor) проверяются live на Win11 — Mac unit tests pipe-mode regression тогда есть.

**Два frontend'а к этому каналу:**

- **GUI shell-panel** в `wiredesk-client` (Settings collapsing → Terminal). Командная строка с `id_salt("shell_input")`. После Enter автоматический `request_focus()` чтобы поле не теряло фокус (без этого — `lost_focus()`-pattern, и пользователь должен кликать перед каждой следующей командой). При первом open `shell_just_opened` flag запрашивает focus на следующем frame'е.

- **`wiredesk-term`** CLI (отдельный бинарь). Raw-mode bridge для Ghostty/iTerm. Serial-port расщеплён через `Transport::try_clone()` на independent reader/writer handles — reader thread больше не держит mutex на blocking recv'е, stdin keystrokes доходят без latency. **Четыре потока** в interactive mode: reader (owns reader handle), main (stdin → writer.lock), heartbeat (`Heartbeat` каждые 2s), **`resize_poll_thread`** (каждые 500ms `crossterm::terminal::size()` → `PtyResize` on diff). Все держат общий `stop: AtomicBool`.
  - **Pass-through raw на client'е** (PTY-mode на host'овой стороне): host'овский ConPTY echoes/edits/colors сам через PSReadLine, поэтому client — dumb pipe. Stdin chunks forward'ятся byte-for-byte как `ShellInput`. Единственный intercept — `ESCAPE_BYTE = 0x1D` (Ctrl+]) для local quit. Никакого local echo, line buffering, BS-erase, CRLF-translate'а — host TTY делает всё сам.
  - **Pure helper `build_shell_open_message(shell, exec, cols, rows)`** выбирает `ShellOpen` (exec=true) или `ShellOpenPty` (exec=false). Тестируется без spinning serial.
  - Banner после handshake — `format_connected_banner(host_name, w, h)` (pure helper, тесты).
  - Hotkey cheatsheet печатается после banner'а: `Ctrl+]` exit (telnet/nc convention — позволяет forward'ить Ctrl+C/Ctrl+D на host'а).
  - **`--exec COMMAND` non-interactive mode** (`run_oneshot` рядом с `bridge_loop`, feat/wd-exec / PR #9). `--exec` — boolean flag, COMMAND — positional argument (`wd --exec "Get-ChildItem"` / `wd --exec --ssh prod-box "docker ps"`). Опциональный `--ssh ALIAS` для chain'а через `ssh -tt`, опциональный `--timeout N` (default 30, exit 124 на timeout как `timeout(1)`). Не enable raw mode, не открывает stdin. Линейный protocol с минимальной state machine `OneShotState::{AwaitingRemotePrompt, AwaitingSentinel}` — PS-only сразу в AwaitingSentinel (PS не emit'ит prompt в pipe mode); SSH идёт AwaitingRemotePrompt → AwaitingSentinel (обязательно ждём prompt remote shell'а перед посылкой payload, иначе PS .NET StreamReader read-ahead запирает payload в PS-памяти и до ssh subprocess'а он не доходит). Pure helpers: `format_command` (PS: `$LASTEXITCODE=0; $ErrorActionPreference='Stop'; try { <cmd> } catch { $LASTEXITCODE=1 }; "__WD_DONE_<uuid>__$LASTEXITCODE"\n` — pre-init `$LASTEXITCODE` для cmdlet-success cases, EAP=Stop ловит non-terminating errors. Bash post-ssh: `echo __WD_READY_<uuid>__; <cmd>; echo "__WD_DONE_<uuid>__$?"\n` — READY-marker как нижняя граница для `clean_stdout`'s slice'а MOTD/banner), `parse_sentinel` (anchored prefix-strip + `parse::<i32>` отсеивает stdin-echo с literal `$LASTEXITCODE`/`$?`), `parse_ready` (matches только expanded form, не `echo __WD_READY_…`), `strip_ansi` (char-aware; CSI/OSC/simple escape; нужен для match'а Starship-prompt'ов вида `➜ \x1b[K\x1b[?2004h`), `clean_stdout` (lower=READY-line+1 если есть, иначе last prompt+1; upper=sentinel; внутри slice'а filter'ует unexpanded sentinel + READY echo line'ы). Heartbeat thread активен — host's idle timeout не разорвёт connection во время slow-running команды. Persistent SSH — через OpenSSH ControlMaster в `~/.ssh/config` host'а (вне нашего кода). На timeout (exit 124) `run_oneshot` печатает в stderr `last bytes received: "..."` (last 256 байт wire-buffer'а через pure-helper `format_timeout_diagnostic`) — диагностика где залип (mid-MOTD / после READY-marker / mid-command output) без phase-based machinery. Подробный usage guide для AI-агентов: `docs/wd-exec-usage.md`. Поведенческие гочи PS pipe-mode (`\n` вместо `\r`, `$LASTEXITCODE` = null после cmdlet'а, `$ErrorActionPreference='Stop'` для non-terminating errors, read-ahead `StreamReader`) разобраны в `docs/wd-exec-usage.md`.

- GUI и CLI **сосуществуют** (с 2026-07-03): при запущенном GUI `wd` идёт через IPC-релей поверх `wd-exec.sock` и порт не открывает; direct-serial остаётся только при закрытом GUI. Отдельный multiplex-daemon не понадобился.

---

## Key design decisions

- **Scancodes, not VK codes** — ввод как hardware scancodes, работает независимо от раскладки Host (включая кириллицу).
- **Extended scancodes** (0xE0xx) — в SendInput требуют `KEYEVENTF_EXTENDEDKEY` flag.
- **Cmd → Ctrl** mapping в `egui_modifiers_to_u8` и `cg_flag_change_to_scancodes`. Win-key combos (Win+Space, Win+L) — через CGEventTap они теперь работают напрямую (Cmd+Space на Mac → Win+Space на Host), но кнопки в UI оставлены как fallback для случая когда permission ещё не granted.
- **Synthetic vs physical events.** Tap callback читает `EventField::EVENT_SOURCE_STATE_ID` (1=HIDSystemState→physical, 0=CombinedSessionState→synthetic). Karabiner-Elements remap'ит на HID-уровне → physical events приходят post-Karabiner. Synthetic CGEventPost (Whispr Flow, TextExpander) bypass'ает Karabiner и несёт литеральный modifier intent. Swap toggle применяется только к physical; synthetic forward'ится со standard mapping'ом + ad-hoc modifier wrap (synthetic'е приходят без preceding FlagsChanged, иначе Host видит orphan letter scancodes).
- **Karabiner ⌥/⌘ swap toggle.** `swap_option_command: bool` config поднимает `cg_flag_change_to_scancodes_swapped` для FlagsChanged forward'а и `disable()` cleanup'а — Cmd flag → Alt scancode, Option flag → Ctrl scancode. Hotkey detection (`is_cmd_enter`/`is_release_capture`) при swap=true принимает либо `CG_FLAG_COMMAND`, либо `CG_FLAG_ALT` (но не оба) — Cmd+Esc/Cmd+Enter работают на той же физической кнопке независимо от того remap'нута ли клавиатура.
- **Автоматическая вставка** (`apps/wiredesk-client/src/main.rs`). На Mac перехватчик синтетического `Cmd+V` будит поток опроса через `poll_kick_tx`. Тот читает текст без паузы на подтверждение. После отправки текста флаг `outgoing_text_in_flight` остаётся установленным минимум 200 мс. Диспетчер ждёт снятия флага до 4 секунд и добавляет 400 мс на запись буфера на хосте.
- **Adaptive heartbeat timeout (host)**. `Session::heartbeat_timeout()` возвращает 30s когда `clipboard.transfer_in_flight()` **или** открыт любой из двух shell-слотов (PR #20; с 2026-09-12 считаются оба), иначе 6s. CH340 bidirectional saturation топит heartbeats peer'а во время image transfer'а или heavy shell-output (ES `_search` ~24KB) и строгий 6s давал false-positive disconnect'ы. Pure helper `heartbeat_timeout_for(clipboard_busy, shell_open)` для unit-test'а без spawn'а ShellProcess'а.
- **IPC post-run drain (Mac client)**. После `run_oneshot` IPC handler шлёт ShellClose и **держит `single_inflight`** пока не стихнет его собственный поток событий (с разделением слотов «тишина» стала точнее: чужая консоль в неё больше не считается): 2s idle deadline reset на каждом event'е, ShellExit short-circuit'ит, hard-cap 30s (PR #21). Без этого heavy-failed cmd оставлял wire saturated tail'ом ещё 30s — next `wd --exec` сел бы на dirty wire и тоже бы упал (cascade). Drain-marker в `client.log`: `INFO IPC: post-cleanup drain: events_drained=N elapsed=...`. Trade-off: +2s overhead на каждый Ok exit (можно сделать drain only on Err — easy follow-up).
- **115200 baud, не 921600** — на дешёвых CH340 с Dupont-проводами 921600 даёт single-bit corruption (видели "bad magic" с XOR 0x80). 115200 надёжно. Bandwidth budget ~11 KB/s, реально ~1 KB/s для ввода + редкие всплески под clipboard/shell.
- **Leading 0x00 + drain on open** — серьёзный фикс для startup transient: при открытии порта CH340 выпускает мусорный байт, который иначе склеивается с первым кадром. Решено в `SerialTransport::send` (ведущий 0x00) + `SerialTransport::open` (drain OS буфера).
- **MockTransport** — mpsc, протокол-тесты без железа. `try_clone` для Mock возвращает ошибку (не нужно в тестах).
- **Aspect ratio correction** в `InputMapper::normalize_mouse` — letterbox/pillarbox для разной геометрии окна и Host.
- **Cancel-кнопки на progress bars** (UI helper `render_progress_row`, Mac). `outgoing_cancel`/`incoming_cancel: Arc<AtomicBool>` shared с writer/reader threads. Writer drop'ает queued ClipOffer/ClipChunk без записи на провод и self-arms flag после non-clip packet или timeout (queue empty). Reader на первом ClipChunk при cancel=true делает `incoming_clip.reset()` + drop, flag clear'ится на следующем ClipOffer. Лог компактный — один summary INFO в start, один в end с counter'ом (per-chunk даёт 700+ строк за 180 KB image cancel). Без protocol message: Host видит partial offer, self-correct'ится на следующем ClipOffer'е.
- **Self-relaunch helper** `apps/wiredesk-client/src/restart.rs`. На macOS spawn'ит `open -n WireDesk.app` если бинарь внутри bundle, иначе spawn'ит `current_exe`. Затем `std::process::exit(0)`. Используется Save & Restart кнопкой в Settings (Mac). Аналогичный pattern на Win — Restart entry в tray menu делает `Command::new(current_exe).spawn() + nwg::stop_thread_dispatch()`.
- **Second-instance показывает Settings** существующего host'а (вместо MessageBox + exit). Win32 named auto-reset event `WireDeskHostShowSettings` (см. `ui::single_instance::create_show_settings_event` / `signal_show_settings`). Первый процесс CreateEvent + spawn wait-thread, второй — OpenEvent + SetEvent + exit. Wait-thread поднимает `show_settings_pending: AtomicBool` и **piggybacks** на existing status-bridge `nwg::Notice` через `notice.sender().notice()` — nwg 1.0.13 panic'ит на втором `Notice` где угодно в дереве, поэтому второй не заводится. OnNotice handler в начале arm'а делает `swap → false` на pending flag и поднимает Settings.
- **`Message::ClipDecline { format }` (proto type 0x23)** — receiver просит sender'а abandon transfer. `IncomingClipboard::on_offer` возвращает `Some(Message::ClipDecline)` когда rejectит из-за settings toggle (`receive_text=false` / `receive_images=false`); reader thread форвардит decline через outgoing_tx. Sender (host: `ClipboardSync::cancel_outgoing()` дренит `pending_outbox`; client: set `outgoing_cancel: AtomicBool` который writer thread наблюдает) — drop'ает все pending chunks. Без этого toggle-off вызывал ~75 sec wire-saturation на 1 MB image (host всё равно шлёт chunks), что starved'ил TX (mouse / heartbeats) → false-positive heartbeat timeout disconnect.
- **CREATE_NO_WINDOW для shell child** в `apps/wiredesk-host/src/shell.rs`. Win-host с `windows_subsystem = "windows"` — без console; default child создаёт свою console window. Flag (0x0800_0000) на `Command::creation_flags` подавляет это так что ShellOpen не показывает PowerShell window на host'ской HDMI-capture.
- **Embed app icon в .exe** через `winresource` build-dependency. `apps/wiredesk-host/build.rs` gating через `HOST` env triple (only Windows host has `rc.exe`/`windres`) — Mac dev cross-checks compile clean но без icon resource section. Производственная сборка на Win показывает WireDesk-иконку в taskbar/Alt+Tab/Explorer.


---

## Краткая выжимка

## Architecture

Rust workspace с 7 crate:

```
crates/
  wiredesk-core       — WireDeskError, типы (Resolution, MouseButton, Modifiers)
  wiredesk-protocol   — бинарный протокол: Packet, Message (21 тип), COBS framing, CRC-16
  wiredesk-transport  — trait Transport, SerialTransport, MockTransport, detect (VID-классификация serial-портов: CH34x/FTDI, shared между host Detect-кнопкой и `wd` auto-detect)
  wiredesk-exec-core  — shared sentinel-runner для `wd --exec` (streaming через FnMut(&[u8]) callback) + `ExecTransport` trait; общий между term и client
apps/
  wiredesk-host       — Windows tray agent: Session + InputInjector + ShellProcess + ClipboardSync + nwg UI (settings + tray + autostart)
  wiredesk-client     — macOS egui app: capture-окно + InputMapper + clipboard poll thread + settings panel; IPC-acceptor для параллельного `wd --exec` (exec-хэндлер) и interactive `wd` (streaming-релей) через GUI; `shell_channel.rs` owner-lock, `SharedHostInfo`-кэш для synth HelloAck
  wiredesk-term       — macOS CLI: raw-mode terminal bridge для Ghostty/iTerm (shell) + `wd --exec` non-interactive mode
```

Полный архитектурный разбор (module maps Host + Client, threading, data flow, protocol details, clipboard sync, keyboard hijack, shell-over-serial, key design decisions) — в секциях выше. Ниже — ключевые точки одним списком:

- **Threading клиента:** writer / reader / clipboard poll / keyboard tap (CFRunLoop) — serial-порт расщеплён через `Transport::try_clone()`. Латенси UI→провод ~µs.
- **Протокол:** binary, COBS-framed, CRC-16 packet-level. Header `[magic][type][flags][seq:u16][len:u16]`. **MAX_PAYLOAD = 4096** + matched `MAX_FRAME_SIZE = 8192` в SerialTransport.
- **Heartbeat:** 2 сек, idle timeout 6с / busy 30с. Adaptive когда `clipboard.transfer_in_flight()` **или** `self.shell.is_some()` (PR #20). Без расширения на shell-busy heavy-output cmd'ы (`Get-EventLog`, ES `_search`) saturate'или wire → Mac heartbeat-sender falls behind → host disconnect через 6s.
- **IPC post-run drain** (`apps/wiredesk-client/src/ipc.rs`, PR #21): после ShellClose handler ждёт пока wire не стихнет (2s idle deadline, ShellExit short-circuit, 30s hard cap) **прежде чем** освободить `single_inflight`. Без этого host продолжал шипить tail предыдущей cmd-output (~30s) и next request попадал на dirty wire → cascade timeouts. Trade-off: +2s overhead на каждый `wd --exec` (даже Ok).
- **Shell-over-serial:** per-session opcode-discriminator (`ShellOpen=0x40` pipe vs `ShellOpenPty=0x45` PTY + `PtyResize=0x46`). Pipe-mode для `wd --exec`; PTY-mode для interactive `wd` (Win11 only через `portable-pty`). Interactive `wd` теперь ходит либо direct-serial, либо через GUI IPC-релей (см. выше) — в обоих случаях тот же `ShellOpenPty`-путь.
- **Буфер обмена.** В `LastSeen` история четырёх текстов защищает от повторной отправки после автоматической вставки. Обычная копия сравнивается с последним текстом.
