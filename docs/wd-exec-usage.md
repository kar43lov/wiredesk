# `wd --exec` — usage guide for AI agents

Drop-in replacement for `Bash(...)` when the target machine is the Win11 host on the other end of WireDesk's serial link. Behaves like a normal shell call: clean stdout, propagated exit code, pipe-friendly.

## TL;DR

```bash
wd --exec "<powershell command>"                  # run on host PS
wd --exec --ssh <alias> "<bash command>"          # run on remote box via host PS → ssh
wd --exec --timeout <secs> "<command>"            # default 90s, exit 124 on timeout
wd --exec --compress "<command>"                  # gzip+base64 stdout (5-10x for text)
```

`wd` is a zsh alias for `./target/release/wiredesk-term`. The binary itself is at `target/release/wiredesk-term`.

## Что нужно знать ДО запуска

1. **`wd --exec` и `WireDesk.app` теперь работают параллельно** (Mac, начиная с feat/wd-exec-ipc). GUI на старте поднимает Unix-socket в `~/Library/Application Support/WireDesk/wd-exec.sock`, `wd --exec` коннектится к нему и ходит через тот же serial, который GUI использует для clipboard sync. Если GUI закрыт — `wd --exec` falls back на direct-open serial (поведение идентично pre-implementation). **Interactive `wd`** (без `--exec`, PTY-mode bridge для Ghostty/iTerm) с 2026-07-03 ходит через тот же сокет — GUI закрывать не нужно. С 2026-09-12 они ещё и не мешают друг другу: у хоста два shell-слота, и `wd --exec` выполняется при открытой консоли. `shell busy` (exit 125) теперь значит одно из двух — либо хост не пересобран и живёт на одном слоте (в `client.log` строка `connected to '<host>' (… proto v1)`), либо это второй **интерактивный** `wd`, а pty-слот один в любом случае.
2. **Macros в alias не работают с env-prefix.** Для трейса:
   ```bash
   export RUST_LOG=debug
   wd --exec "..." 2>&1 | tee /tmp/wd-trace.log
   unset RUST_LOG
   ```
   Или вызывай бинарь напрямую: `RUST_LOG=debug ./target/release/wiredesk-term --exec "..."`.
3. **Латенси handshake'а** ≈ 1.5–2 сек на каждый `wd --exec` (Hello → ShellOpen → spawn PS). Плюс **+2 сек drain после exit** (`apps/wiredesk-client/src/ipc.rs`, PR #21) — IPC handler держит `single_inflight` пока wire не стихнет, чтобы next request попал на чистый канал. Итого total latency ~3.5-4 сек round-trip на пустом cmd. Для batch'а — собирай команды в одну (`cmd1; cmd2; cmd3` через `--exec`).
4. **Wire-channel — 3 Mbaud на FT232H (~300 KB/s), 115200 на CH340 (~11 KB/s)** — мелкий output ок, гигабайты не качай.
5. **Длина команды не ограничена пакетом.** `wd` режет ввод на wire-пакеты по 4096 байт сам (с 2026-09-05; раньше команда длиннее 4 KB молча висла до таймаута, а GUI при этом переоткрывал порт). Практический потолок — 16 MB кадра IPC-сокета; но десятки килобайт удобнее положить в файл на host'е и звать скриптом.

## Примеры

### PowerShell на host'е
```bash
wd --exec "Get-ChildItem"
wd --exec "Get-Process | Where-Object { \$_.CPU -gt 100 }"
wd --exec "Test-Path C:\\some\\file.txt"
wd --exec "git -C C:\\repo status"
wd --exec "return 'C#' # note"
```

В PowerShell `return` завершает переданный сценарий. Команда из примера выводит `C#` и сразу возвращает код 0. В конце команды можно оставить комментарий. В обычном режиме WireDesk сохраняет и строки, похожие на приглашение оболочки, например `PS C:\>` или строки с `$`, `#` и `➜` на конце.

Чтобы указать код завершения для обоих режимов, используйте `exit` с числом. Внешняя программа передаёт свой код и при обычном запуске, и с `--compress`. Прямое присваивание `$LASTEXITCODE` в сценарии влияет на результат обычного запуска. При сжатии такое присваивание остаётся внутри блока, который собирает вывод.

### SSH через host (на любую linux-машину куда у host'а есть доступ)
```bash
wd --exec --ssh prod-box "docker ps"
wd --exec --ssh prod-box "kubectl get pods -n prod"
wd --exec --ssh prod-box "tail -100 /var/log/syslog"
wd --exec --ssh prod-box "git -C /opt/app log --oneline -10"
```

`<alias>` — это alias из `~/.ssh/config` **на host'е** (не на Mac'е). Управление SSH — через стандартный OpenSSH ControlMaster, не наш код.

### Pipe-friendly
```bash
wd --exec --ssh prod-box "docker ps" | grep app.web
wd --exec --ssh prod-box "ps aux" | head -20
```

### Long-running с custom timeout
```bash
wd --exec --timeout 300 --ssh prod-box "apt-get update && apt-get -y dist-upgrade"
```

### Compression для больших текстовых выводов

```bash
# До: ~18 сек на 200 KB логов
wd --exec --ssh prod-box "docker logs --tail 5000 app.main 2>&1"

# После: ~3 сек (×6 быстрее)
wd --exec --compress --ssh prod-box "docker logs --tail 5000 app.main 2>&1"
```

Хост сжимает текст через gzip и передаёт его в base64. Клиент распаковывает ответ целиком. В режиме PowerShell строки заканчиваются LF, как и без сжатия. Для получения первых строк до завершения команды используйте обычный `wd --exec`.

Команда `wd --exec --compress "Write-Output 'first'; exit 23"` выводит `first` и возвращает код 23. При `throw` уже напечатанный текст сохраняется перед сообщением об ошибке. Для длинного вывода с явным `exit` обновите и клиент, и хост. Если дочерний процесс унаследовал открытый поток вывода и не закрывает его, ожидание ограничено параметром `--timeout`.

Когда **включать**:
- `docker logs --tail N` на болтливом контейнере (ratio 5–10×)
- `kubectl logs / describe pod` с YAML/text-выводом
- `cat /var/log/<file>.log` на linux'е через `--ssh`
- `Get-EventLog -Newest N`, `Get-Content C:\big.log` на host PS

Когда **НЕ включать**:
- Уже сжатый бинарь (`cat /usr/bin/...`) — ratio ~1×, оверхед впустую
- Малые выводы (<1 KB): overhead +0.5 сек, нет выгоды
- `docker exec ... cat /some/binary.tar.gz` — двойной gzip ничего не даёт

Поддерживается **обе path'и**:
- `wd --exec --compress --ssh <alias>` — bash через `gzip -c | base64`
- `wd --exec --compress` без --ssh — PowerShell через `[System.IO.Compression.GZipStream]`

Кириллица в PS-выводе работает: обёртка явно ставит `[Console]::OutputEncoding = UTF8` перед запуском команды.

Decode error → exit 125 (transport-class) с диагностикой в stderr `--compress decode failed: <msg>`.

## Exit codes

| Code | Значение |
|---|---|
| 0–253 | Реальный exit code команды (PS `$LASTEXITCODE` или bash `$?`) |
| 1 | PS terminating error (catch'нулось через `try { } catch { }`) — например `Get-Item /nonexistent` |
| 124 | Sentinel не пришёл за `--timeout` секунд (default 90). Convention `timeout(1)`. На stderr печатается `last bytes received: "..."` — last 256 байт wire-buffer'а для диагностики где залип (mid-MOTD vs после READY-marker vs mid-command output). |
| 125 | Transport error (serial drop'нулся, host исчез) **или** `shell busy` — на старом хосте открыт интерактивный `wd` (см. п. 1 выше; на пересобранном хосте этого отказа больше нет) **или** GUI serial-link mid-reconnect (IPC mode: GUI чинит канал после frame-error storm / disconnect — на stderr `wd: transport reconnecting — retry shortly`, retry через пару секунд) **или** `--compress` decode failure (host выдал невалидный gzip+base64 payload — на stderr печатается `--compress decode failed: <msg>`) |
| любой | **Ctrl+C / timeout на `wd --exec` через IPC mode**: term-процесс умирает мгновенно, но host-side команда продолжает выполняться до собственного завершения (не interrupt'им host shell mid-run — destructive operations safety). GUI handler ждёт sentinel/timeout, шлёт ShellClose, **drain'ит wire до idle** (PR #21) и потом освобождает single-inflight queue. Следующий `wd --exec` будет ждать пока wire не стихнет — для heavy-output cmd'а это до 30s. Acceptable trade-off для clean-state semantics. |
| любой | Обычный shell exit propagation |

## Гочи

### PS path
- **`$ErrorActionPreference='Stop'`** в обёртке. Любая cmdlet error — terminating, идёт в catch → exit 1. Если хочешь "продолжить после non-terminating error" — оборачивай команду в `try {<cmd>} catch {}` сам, либо `Get-Item -ErrorAction SilentlyContinue ...`.
- **Cmdlets не сетят `$LASTEXITCODE`.** Pre-init = 0 в нашей обёртке. External commands (`& ssh`, `& cmd /c ...`) сетят как обычно. Если pipe'ишь — последний `$LASTEXITCODE` — это последняя external команда.
- **Multi-line PS commands** — pass through `;` или `\``-wrap. Не отправляй буквальные `\n` в command string'е (он парсится shell'ом до того как доходит до wd).

- **Длинная команда разбирается на хосте, а не едет по каналу.** У PowerShell разбор одной строки растёт быстрее длины: замер 2026-09-11 на Win11 — 4 КБ за 46 мс, 48 КБ уже за 14.8 с, 96 КБ не успевали в 90-секундный таймаут. При этом сами байты доезжали за 0.3 с, а запись в stdin стоила микросекунды — транспорт был ни при чём. Хост теперь кладёт payload длиннее 4 КБ во временный `.ps1` в `%TEMP%` (UTF-8 с BOM) и скармливает shell'у одну строку `. ([scriptblock]::Create([IO.File]::ReadAllText('файл')))` — dot-source исполняется в той же области, так что `$LASTEXITCODE`, переменные и sentinel ведут себя как раньше, а script block из строки не спотыкается об `ExecutionPolicy`. Кладётся **весь** payload целиком, включая многострочный: переносить в файл только первую строку нельзя, она бывает незакрытой половиной `try { … }`. Стало: 48 КБ одной строкой — 0.49 с, 39 КБ в 3000 строк — 0.47 с (до этого такой скрипт не выполнялся вовсе, см. ниже). Файл удаляется той же строкой сразу после исполнения, но в этот момент текст команды всё же лежит на диске — секреты лучше передавать через переменные окружения хоста, а не в теле команды.

### SSH path
- **Многострочная команда до 2026-09-11 не выполнялась вообще.** Консольный хост PowerShell читает stdin как клавиатуру: незакрытый конструкт включает continuation-режим, и выйти из него можно только **пустой строкой** — закрывающей скобки мало. Поэтому многострочный payload оставался в буфере, `wd --exec` возвращал `rc=0` и пустой вывод, а команда не запускалась. Обёртка теперь дописывает пустую строку, если в payload есть перевод строки. Проверено живьём: `if`-блок, here-string и 3000-строчный скрипт.
- **`ssh -tt` форсит TTY** на remote. Remote shell интерактивный — Starship/Oh-My-Zsh prompts работают, цвета приходят. `clean_stdout` чистит ANSI и MOTD.
- **Quoting** — `wd --exec --ssh prod 'docker ps --filter status=running'`. Внешний zsh парсит, передаёт `docker ps --filter status=running` в `--exec`. Дальше уезжает целиком в bash на remote через ssh args.
- **Если в команде есть одинарные кавычки** — используй внешние двойные с экранированием: `wd --exec --ssh prod "docker ps --filter \"status=running\""`. Edge case.
- **Persistent SSH** — настраивается через ControlMaster в `~/.ssh/config` **на host'е** (не на Mac'е), и это вне нашего кода:
  ```
  Host prod-box
      ControlMaster auto
      ControlPath /tmp/ssh-%r@%h:%p
      ControlPersist 10m
  ```

### Sequential calls
- Два `wd --exec` подряд работают (host slot free'ится между ними через ShellClose+Disconnect). Но **между ними ~3.5-4 сек overhead каждый раз** (handshake ~2s + drain ~2s). Для серии команд лучше — одна команда с `;` или `&&`.
- **После heavy-failed cmd'а** (output >100KB → timeout 124) drain может занять до 30s (cap), пока host не докончит шипить tail. Это намеренно — иначе next cmd сел бы на saturated wire и тоже бы упал. Drain-marker в `~/Library/Application Support/WireDesk/client.log.YYYY-MM-DD`: `INFO IPC: post-cleanup drain: events_drained=N elapsed=...`.

### Inline JSON / nested-quoted payloads — base64-passthrough

**Симптом:** сложный inline JSON в `curl -d '{...}'` через `wd --exec` приходит к target-команде с потерянными `"` вокруг field names — ES возвращает HTTP 400 `was expecting double-quote to start field name at column 3`. Простые JSON (`{"query":{"match_all":{}}}`) проходят, nested bool/filter/range — нет. Точное место quote-collapse'а не локализовано (probe-тесты в `crates/wiredesk-exec-core/src/helpers.rs` подтверждают что **обёртка `format_command` кавычки сохраняет** — collapse происходит ниже, в PS native command argument parsing для `{...}` literals или в `ssh -tt` PTY echo + bash re-tokenization).

**Workaround — base64 payload, decode на host'е, передача через temp-файл:**

`--ssh ALIAS` path (bash на remote):

```bash
# Mac side — encode payload в base64 (charset alphanumeric + +/= — никаких quoting concerns):
QUERY_B64=$(printf '%s' '{"query":{"bool":{"filter":[{"range":{"@timestamp":{"gte":"now-1h"}}}]}}}' | base64)

# Single wd --exec call: decode на remote → temp-file → curl --data-binary → cleanup:
wd --exec --ssh prod-box "echo '$QUERY_B64' | base64 -d > /tmp/wd-q.json && \
  curl -s -XPOST 'http://es.internal.example:9200/_search' \
    -H 'Content-Type: application/json' \
    --data-binary @/tmp/wd-q.json && \
  rm /tmp/wd-q.json"
```

PS-direct path (host PowerShell):

```bash
QUERY_B64=$(printf '%s' '{"query":{"bool":...}}' | base64)

wd --exec "[System.IO.File]::WriteAllBytes('C:\\Temp\\wd-q.json', [Convert]::FromBase64String('$QUERY_B64')); \
  curl.exe -s -XPOST 'http://es:9200/_search' \
    -H 'Content-Type: application/json' \
    --data-binary '@C:\\Temp\\wd-q.json'; \
  Remove-Item C:\\Temp\\wd-q.json"
```

**Почему работает:** base64 charset (alphanumeric + `+/=`) не содержит `"`/`'`/`{`/`}` — все четыре «опасных» символа quoting-cascade'а отсутствуют. Payload проходит через все слои (bash → wd serial → PS / ssh-tt → curl) литерально, decode восстанавливает исходные байты на remote.

**Когда применять:** сложный JSON (3+ уровня вложенности bool/filter), длинные `_source` arrays, любой payload с nested `\"` где простое одинарное quoting не выживает. Для простых запросов (`docker ps`, `curl ... '/health'`) обычное inline-quoting работает — base64 overhead не нужен.

**Future:** если эпизодов quote-collapse наберётся больше — `wd --exec --stdin` (передача payload'а на stdin command'а) станет первоклассным решением. Бриф `docs/briefs/wd-exec-payload-quoting.md` зафиксирован, но реализация отложена пока workaround покрывает known кейсы.

## Чего НЕЛЬЗЯ делать

- **Interactive prompts** (`sudo` без `-S`, `git push` с пасс-фразой ключа, `ssh` с password auth, `vim`, `htop`, `git interactive rebase`) — сломаются. `wd --exec` намеренно pipe-mode (нужно для sentinel detection в clean stdout); для интерактивщины используй просто `wd` без `--exec` — там ConPTY и всё работает. Для скриптов внутри `--exec` используй non-interactive формы:
  - `sudo -n` или `sudo` через настроенный sudoers без password
  - Ssh keys без passphrase либо через ssh-agent
  - `git --no-pager` для команд которые иначе зовут `less`
  - Для git editor'а — `EDITOR=true git ...` или `--no-edit` где есть.
- **Multi-line input** — wd шлёт команду одной строкой. Multiline scripts либо собирай через `;`, либо пиши скрипт в файл и зови `bash script.sh`.
- **stdin** — нет. `wd --exec "cat | grep foo"` без stdin провиснет до timeout.
- **Очень большой output** упирается в провод: ≈270 KB/s на FT232H @ 3 Mbaud (4.15 МБ за 15 с, замер 14.09.2026), ≈11 KB/s на CH340, ≈120 KB/s на RFCOMM. Мегабайты лучше grep'нуть на remote или жать через `--compress`.

## Encoding (кириллица в SQL-запросах)

**Вывод в обратную сторону (host → mac) UTF-8-безопасен с 2026-09-11.** До
этого буква, попавшая на границу пакета, приходила как два `�`: вывод резался
по `MAX_PAYLOAD`, и каждый кусок декодировался отдельно. Симптом выглядел как
«теряется по 2 байта в длинных русских строках», обходился через `--compress`
(base64 — ASCII, его резать безопасно) и подозревался в переполнении буфера
UART. Теперь незавершённый символ ждёт свой хвост
(`crates/wiredesk-exec-core/src/utf8_stream.rs`), а `--compress` для
сохранности текста больше не нужен — только для объёма. Разбор — в
`docs/briefs/wd-exec-utf8-byte-loss.md`.

`wd --exec` передаёт команду как байты на host'е. PowerShell на Win по умолчанию в **cp1251/cp866** (зависит от региональных настроек), при отправке в `psql` (который ждёт **UTF-8**) кириллица в `WHERE`-clause ломается:
```
ERROR:  invalid byte sequence for encoding "UTF8": 0xa6
```

`chcp 65001` + `[Console]::OutputEncoding = [Text.Encoding]::UTF8` помогает не всегда (зависит от того, как PowerShell конвертирует argv → child process). Workaround на стороне SQL — **Unicode escape** `U&'\NNNN'`:

```bash
# Найти "Иванов" / "Иван":
wd --exec --ssh prod-box "psql ... -c \"select * from persons where last_name = U&'\\0418\\0432\\0430\\043D\\043E\\0432' and first_name = U&'\\0418\\0432\\0430\\043D'\""
```

Codepoint каждой буквы: А=0410, Б=0411, ..., Я=042F, а=0430, ..., я=044F, Ё=0401, ё=0451.

**Read из БД работает корректно** — кириллица в результатах приходит в UTF-8 без проблем. Issue только при отправке в `WHERE`/`VALUES`. Альтернатива — поиск по ASCII-полям (UUID, mail, login если в латинице).

## Host environment quirks

Раздел для тех, кто пишет orchestration-helpers поверх `wd --exec` (типичный use-case Claude / agents). Это **не баги `wd`** — это особенности Win-host окружения, которые проявляются именно через automation-канал. Без знания каждый эпизод выглядит как «`wd` сломался» и съедает часы.

Все три подтверждены на Win11 ru-RU + PowerShell 5.1 + .NET Framework 4.x — стандартный baseline RU-сборки Win11.

### Q1: `[System.IO.File]::AppendAllBytes` падает rc=1 с пустым stderr

**Симптом:** при chunked-base64 binary push (`wd --exec` зовёт PS-скрипт, который накапливает chunks через append'ы и финально дозаписывает) — первый `WriteAllBytes` ок, последующие `AppendAllBytes` выдают `wd --exec` exit 1 без stderr.

**Причина:** `[System.IO.File]::AppendAllBytes` появился в .NET Core / .NET 5+. Win11 PowerShell 5.1 работает на **.NET Framework 4.x** — там этого метода нет, вызов кидает `MethodNotFound` который PS обёртка ловит как terminating error → exit 1.

**Workaround:** копи chunks как text-base64 через `Add-Content -Encoding ASCII -NoNewline`, в финале — один `[System.IO.File]::WriteAllBytes` с decoded bytes:

```powershell
# accumulate chunk N (called per chunk from the orchestrator)
$chunk = "<base64 string>"
Add-Content -Path "C:\temp\push.b64" -Value $chunk -Encoding ASCII -NoNewline

# finalize (called once after last chunk)
$b64 = Get-Content -Path "C:\temp\push.b64" -Encoding ASCII -Raw
$bytes = [Convert]::FromBase64String($b64)
[System.IO.File]::WriteAllBytes("C:\temp\target.bin", $bytes)
Remove-Item "C:\temp\push.b64"
```

`Add-Content` с `-NoNewline` — это plain text append без append-binary-bytes API: работает на любом .NET 4.x, ratio ×4/3 от base64 — приемлемо для files до нескольких MB.

### Q2: PS-скрипт с кириллическими комментариями падает `TerminatorExpectedAtEndOfString` на «безобидной» строке

**Симптом:** через `wd --exec` пушим `.ps1` файл, на host'е `Get-Content script.ps1` показывает корректную кириллицу, но `powershell -File script.ps1` падает на строке N где парсер не должен видеть проблему. Сообщение типа `TerminatorExpectedAtEndOfString` или `MissingEndCurlyBrace`.

**Причина:** PowerShell parser на ru-RU локали без явного UTF-8 BOM считает файл закодированным в **CP1251**. Multi-byte UTF-8 кириллицы (2 байта на символ) парсятся как два cp1251 символа, ломают подсчёт кавычек / скобок / парных терминаторов в комментариях и литералах.

**Workaround:** надёжные пути — два:

1. **ASCII-only `.ps1`** (комментарии на английском, идентификаторы латиницей) — никаких encoding-проблем нет, BOM не нужен.

2. **UTF-8 контент через base64-passthrough** (см. Q1 для chunked-push). Source-литералы остаются ASCII (base64 charset), на host'е decode'им и пишем с BOM через `UTF8Encoding($true)`:

```powershell
# через wd --exec — body передаётся как base64-encoded UTF-8 bytes,
# никакого cyrillic source-литерала в самой PS-команде:
$base64 = "<base64 of UTF-8 script body, prepared agent-side>"
$body = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($base64))
$utf8bom = New-Object System.Text.UTF8Encoding $true
[System.IO.File]::WriteAllText("C:\temp\script.ps1", $body, $utf8bom)

# или Out-File (PS 5.1 -Encoding utf8 пишет BOM автоматически):
$base64 = "<...>"
[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($base64)) `
    | Out-File -FilePath "C:\temp\script.ps1" -Encoding utf8
```

> **Почему НЕ inline cyrillic в команде:** `wd --exec --compress 'powershell -Command "$body=\"# Комментарий\"..."'` **не работает** — `wd --exec` обёртка не выставляет `[Console]::InputEncoding`, source-литералы парсятся через OEM cp866 до того как wrapper успевает что-либо сделать (см. известную limitation о cyrillic в PS source ниже). BOM записанный поверх корруптного `$body` сохраняет mojibake. Только base64-passthrough или ASCII-only безопасны через `wd --exec` канал.

### Q3: Bash subshell `$()` ломает второй `wd --exec`

**Симптом:** orchestrator-скрипт на bash:

```bash
# WORKS: 5+ последовательных wd --exec работают
wd --exec "echo first"
wd --exec "echo second"

# BREAKS: probe через $() → следующий wd --exec падает «sending on a closed channel»
probe=$(wd --exec "test-something")
if [ -n "$probe" ]; then
    wd --exec "do-the-thing"   # ← здесь ShellOpen send fail
fi
```

**Причина:** **точно не известна.** Симптом воспроизведён живьём в orchestrator-сессии 2026-05-05, но root-cause не разобран. Сообщение `sending on a closed channel` — это Rust `mpsc::Sender` error внутри `wd` процесса, не системная ошибка открытия serial/socket'а; то есть failure happens **inside** второго `wd --exec`'а, не на уровне device-acquisition. Возможные кандидаты (не подтверждены): timing race в GUI IPC inflight-slot cleanup'е (см. `docs/briefs/`), или проявление IPC inter-request bleed (unconfirmed suspicion). FD-inheritance тут ни при чём — bash дожидается завершения child'а, FDs закрываются с процессом.

**Workaround:** orchestrator писать на **Python** (или любом языке с прямым `subprocess` API), вызывать `wd` через argv-list, не через shell. Эмпирически 5+ последовательных вызовов работают стабильно, в отличие от bash `$()`:

```python
import subprocess

WD_BIN = "/path/to/wiredesk-term"

def wd_exec(cmd: str, ssh: str | None = None, timeout: int = 90) -> tuple[int, str]:
    args = [WD_BIN, "--exec", "--timeout", str(timeout)]
    if ssh:
        args += ["--ssh", ssh]
    args.append(cmd)
    r = subprocess.run(args, capture_output=True, text=True, timeout=timeout + 10)
    return r.returncode, r.stdout

rc, probe = wd_exec("test-something", ssh="prod-box")
if rc == 0 and probe.strip():
    wd_exec("do-the-thing", ssh="prod-box")  # works, никакого closed-channel
```

Если bash обязателен — workaround не подтверждён. Redirect в файл (`wd --exec "..." > /tmp/probe.out`) **может** обойти проблему, но это не проверено эмпирически. До root-cause investigation'а — рекомендация однозначно Python orchestrator.

### Q4: `Get-Content` на UTF-8 файлах (host.log и любые логи) отдаёт кракозябры вместо `→` и `—`

Windows PowerShell 5.1 читает файлы в системной ANSI-кодировке (cp1251 на русской системе), а `tracing` пишет `host.log.*` в UTF-8 — многобайтовые символы разъезжаются на выводе (`��' commit`). Кириллица в самих сообщениях страдает так же.

```bash
wd --exec 'Get-Content "$env:APPDATA\WireDesk\host.log.2026-09-05" -Tail 100 -Encoding UTF8'
wd --exec 'Select-String -Path "$env:APPDATA\WireDesk\host.log.*" -Pattern "WARN|ERROR" -Encoding UTF8'
```

`-Encoding UTF8` на `Get-Content` / `Select-String` — и на выходе всё читаемо. В PowerShell 7 дефолт уже UTF-8, там флаг не нужен.

## Под капотом (если нужно дебажить)

Sentinel framing: `__WD_DONE_<uuid>__<exit_code>`. UUID per call. PS-only:
```
$LASTEXITCODE=0; $ErrorActionPreference='Stop'; try { <cmd> } catch { $LASTEXITCODE=1 }; "__WD_DONE_<uuid>__$LASTEXITCODE"
```

SSH-mode (bash payload):
```
echo __WD_READY_<uuid>__; <cmd>; echo "__WD_DONE_<uuid>__$?"
```

`__WD_READY_<uuid>__` — нижняя граница для clean_stdout (срезает MOTD/banner). `__WD_DONE_<uuid>__N` — верхняя + exit code.

Trace через `RUST_LOG=debug` показывает каждый recv'ed packet, parse-state, prompt detection.

### `--compress` wire-format

При обычном завершении код ответа хранится внутри сжатых данных в маркере `__WD_RC__<rc>__`. Заключительная строка `__WD_DONE_<uuid>__0` сообщает, что ответ готов. После распаковки `extract_compressed_rc` извлекает настоящий код команды. В bash это позволяет обойтись без `${PIPESTATUS[0]}`.

Bash (через `--ssh`):
```bash
echo __WD_READY_<uuid>__
{ <cmd> 2>&1; printf "__WD_RC__%s__\n" "$?"; } | gzip -c | base64
echo
echo "__WD_DONE_<uuid>__0"
```

PowerShell (host-direct):
```powershell
[Console]::OutputEncoding = [Text.Encoding]::UTF8
Write-Output "__WD_READY_<uuid>__"
$LASTEXITCODE=0; $ErrorActionPreference='Stop'
$wdLines=$null; $wdError=''
try {
    & { <cmd> } 2>&1 | Out-String -Stream -OutVariable wdLines > $null
} catch {
    $wdError=$_.ToString(); $LASTEXITCODE=1
} finally {
    $rc = $LASTEXITCODE
    $out = if ($wdLines.Count) { ($wdLines -join [char]10) + [char]10 } else { '' }
    $out = ($out + $wdError).Replace("`r`n","`n")
    $ms = New-Object System.IO.MemoryStream
    $gz = New-Object System.IO.Compression.GZipStream($ms, [System.IO.Compression.CompressionMode]::Compress)
    $bytes = [Text.Encoding]::UTF8.GetBytes($out + "__WD_RC__" + $rc + "__")
    $gz.Write($bytes, 0, $bytes.Length); $gz.Close()
    Write-Output ([Convert]::ToBase64String($ms.ToArray()))
}
Write-Output "__WD_DONE_<uuid>__0"
```

При явном `exit` PowerShell выполняет `finally` и завершает процесс до вывода `__WD_DONE_`. Код в `$LASTEXITCODE` в этот момент ещё может принадлежать предыдущей программе. Клиент распаковывает ответ после `__WD_READY_` и берёт код завершения из сообщения хоста `ShellExit`. Команда выполняется однократно.

### Известная limitation: cyrillic в PS source-литералах

`wd --exec --compress 'Write-Output "Привет"'` — кириллица **в тексте PS-скрипта** придёт как mojibake (`╨Я╤А╨╕╨▓╨╡╤В`). Корень проблемы: PowerShell в pipe-mode читает stdin через `[Console]::InputEncoding` = OEM codepage (cp866 на RU Win11). UTF-8 байты от Mac'а интерпретируются как cp866 → строка содержит mojibake-кодпойнты ещё до того как наш wrapper успеет что-то сделать. Без compress'а это работает только потому что output идёт через ту же кривую cp866 в обратную сторону — два errors compensate roundtrip.

**Реальные кейсы (cyrillic в FILE CONTENT, в API responses, в БД-запросах) — работают**, потому что .NET StreamReader / API парсеры читают свои источники с правильным encoding и кладут в `$variable` корректную строку. Через `Out-String` → UTF8.GetBytes → wire — всё ок.

**Workaround если нужен cyrillic literal:** не использовать compress для такой команды (`wd --exec` без `--compress` работает через accidental roundtrip). Или вынести payload в файл и читать через `Get-Content`.
## Куда смотреть дальше

Разбор устройства канала и его подводных камней — в [`docs/architecture.md`](architecture.md) и [`docs/known-limitations.md`](known-limitations.md).

