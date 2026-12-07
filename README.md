# swagent

[English](README.md) | [简体中文](README.zh-CN.md)

<p align="center">
  <img src="docs/banner.png" alt="swagent — Atmosphere sysmodule TCP agent" width="900"/>
</p>

Headless Atmosphere **sysmodule** that turns a Nintendo Switch into a small TCP command agent: install NSPs, hot-update itself, move files on the SD card, capture a JPEG screenshot, and report status — no on-console UI.

- **Title ID:** `430000000000000B`
- **Ports:** `6000` (commands, CRLF) · `6001` (heartbeat `pong`)
- **Stack:** Rust `no_std` staticlib + tiny C ABI shim, linked with stock libnx/devkitA64
- **Current build string:** `swagent-1.37-rs`

> **Disclaimer** — For consoles you own and content you are entitled to use. Ships with no keys, firmware, or proprietary Nintendo code. Not affiliated with Nintendo. Use at your own risk.

## Why this exists

Most Switch remotes are either full FTP daemons, game-input proxies, or GUI installers. swagent is the opposite: a **resident, scriptable pipe** you talk to from a laptop/CI agent with one-line commands. Install stays off the receive thread; `ping` / `version` / `update` stay fast; recovery of the listener is owner-driven so a stuck accept does not require guessing which FD to kill.

![Architecture: host/CI talks to swagent over TCP 6000/6001](docs/architecture.png)

## Install

### Requirements

- Atmosphère on the Switch
- On the build machine: `$DEVKITPRO` (default `$HOME/devkitpro`), libnx, rustup stable with `aarch64-unknown-none`

### From a release (recommended)

1. Download `swagent.nsp` from the [latest release](https://github.com/yorha59/swagent/releases/latest).
2. Place it at:

```text
atmosphere/contents/430000000000000B/exefs.nsp
atmosphere/contents/430000000000000B/flags/boot2.flag   # empty file
```

3. Cold-start into Atmosphère once. Later upgrades can use the live `update` command (no full power-cycle).

### From source

```sh
rustup target add aarch64-unknown-none
make -j2
make check          # host tests + artifact checks
# optional: make release-check
cp -R dist/atmosphere /path/to/sd_root/
```

Optional hbmenu edition: `make nro` → copy `dist/switch/swagent.nro` to `/switch/`.

## Quick start

Every command and reply ends with `\r\n`. One active client on port 6000.

```sh
printf 'ping\r\nversion\r\n' | nc SWITCH_IP 6000
# optional liveness lane (any byte → pong)
printf 'x' | nc SWITCH_IP 6001
```

Install an NSP over plain HTTP (HTTPS not supported):

```sh
printf 'install http://PC:8000/game.nsp sd md5=HEXDIGEST\r\n' | nc SWITCH_IP 6000
```

Hot-replace the sysmodule itself:

```sh
printf 'update http://PC:8000/swagent.nsp\r\n' | nc SWITCH_IP 6000
```

Screenshot → fetch JPEG:

```sh
printf 'shot\r\n' | nc SWITCH_IP 6000
# then: cat /switch/swagent.jpg  (binary framed; see Protocol)
```

## Protocol (summary)

![Example TCP session: ping, shot, install, update](docs/protocol-demo.png)

| Command | Purpose |
| --- | --- |
| `ping` | `pong` |
| `version` | `swagent-1.37-rs sys` or `... nro` |
| `status` | short listener/health line |
| `log [N]` | ring (+ file tail when available), then `log: end` |
| `install URL [sd\|nand] [md5=HEX]` | Goldleaf-style NSP install via HTTP |
| `update URL` | download + swap `exefs.nsp`, relaunch self |
| `shot` | JPEG to `/switch/swagent.jpg` |
| `hash PATH` | `hash: md5 HEX` |
| `cat` / `put` / `ls` / `mkdir` / `rm` / `tail` | SD file ops (`put` ≤ 4 MiB, `cat` ≤ 512 KiB) |
| `ps` / `kill PID` / `launch TITLEID` / `quit TITLEID` | process helpers (`launch` needs `[am.debug] dev_function`) |
| `installed` / `installed del …` | list / delete application records |
| `dump …` | export installed title as NSP |
| `mem` / `mem attach` / `mem detach` / `mem map` / `mem read SPEC LEN` | read-only memory inspection of the foreground game (`main+0x…`, `heap+0x…`, `abs:0x…`; ≤ 4 MiB, MD5-framed) |
| `set …` / `sleep on\|off` / `wifi …` | readouts and a few console settings |
| `reboot` | request full console power-cycle via bpc |
| `controller connect` / `controller status` / `controller tap` / `controller disconnect` | connection-owned virtual Pro Controller |

Malformed lines are discarded through the next CRLF; the stream recovers. Queue overflow returns exactly `error: busy`. Details and limits: [CHANGELOG.md](CHANGELOG.md), [RESEARCH.md](RESEARCH.md), [LAUNCH_RESEARCH.md](LAUNCH_RESEARCH.md).

`launch` requires in `sd:/atmosphere/config/system_settings.ini`:

```ini
[am.debug]
dev_function = u8!0x1
```

`mem` is strictly read-only (`svcWriteDebugProcessMemory` is never linked into the
artifact). Horizon allows one debugger per process: when Atmosphère's cheat engine
(`dmnt:cht`) or another debugger already holds the game, `mem attach` reports
`mem: error debugger busy rc=<N>` instead of closing `dmnt`'s session. To free the
debug slot, either use a homebrew overlay that invokes `dmnt:cht`
`ForceCloseCheatProcess`, or disable automatic cheat attachment in
`sdmc:/atmosphere/config/system_settings.ini`:

```ini
[atmosphere]
dmnt_cheats_enabled_by_default = u8!0x0
```

## Virtual controller

Use the Atmosphère sysmodule on firmware 13.0.0 or later with access to `hid:dbg` HDLS. The build uses the installed libnx HDLS API for Switch 23.0.1. Controller commands are unavailable in the hbmenu NRO. If HDLS initialization fails, the agent reports the result code and continues serving other commands.

Keep one port 6000 connection open and wait for each reply before sending the next command. This shell pipeline sends CRLF for each line you type.

```sh
while IFS= read -r line; do printf '%s\r\n' "$line"; done | nc SWITCH_IP 6000
```

| Command | Result |
| --- | --- |
| `controller connect` | Attach a neutral virtual Pro Controller. Returns `controller: connected`. |
| `controller status` | Returns `controller: connected` for the owner, `controller: busy` for another client, or `controller: disconnected`. |
| `controller tap BUTTON[+BUTTON...] [MS]` | Write all named buttons in one state, then write neutral. `MS` is a decimal integer from 20 to 250, with a default of 100. Returns `controller: ok` after neutral. |
| `controller disconnect` | Detach the controller and release HDLS. Returns `controller: disconnected`. |

Button names are case-sensitive: `A`, `B`, `L`, `R`, `RS` (right stick click), `DUP`, `DDOWN`, `DLEFT`, `DRIGHT`. For controller selection, enter `controller tap L+R`. For navigation, enter `controller tap DUP`, `controller tap A`, or `controller tap B`. For Tesla, enter `controller tap L+DDOWN+RS`. Tap errors use `controller: error REASON rc=DECIMAL`.

Only the owning connection can tap or disconnect. Bare `quit`, EOF, and the existing client idle timeout revoke ownership and wake the worker for cleanup. Reconnects start without a controller or replayed input. The worker also cleans up before a reboot or replacement launch. A running worker command can delay detachment. The hold timer is bounded, and release still depends on synchronous HID IPC returning. A failed detach or HDLS session release blocks further controller connections until the sysmodule restarts. Controller selection, navigation, and Tesla behavior on Switch 23.0.1 still need hardware verification.

## Design notes

- Fixed 16 MiB heap; install reuses one 4 MiB buffer — allocation does not scale with NSP size.
- No SD log files on the critical path for command replies; persistent log is best-effort with 1 MiB rotation under `/switch/swagent.log`.
- Port 6000 has a single socket owner; the watchdog only requests rebuilds. Port 6001 is an independent heartbeat lane.
- Plain HTTP only (200/206). No redirects, no TLS, no compressed bodies.

## Comparison (honest)

| | swagent | sys-ftpd | DBI / Tinfoil | sys-botbase-class |
| --- | --- | --- | --- | --- |
| Form | headless sysmodule | FTP sysmodule | on-console UI installer | input / automation |
| Scriptable one-liners | yes (CRLF TCP) | via FTP client | limited | yes, different domain |
| Self hot-update | `update` | no | n/a | rare |
| NSP install from PC HTTP | yes | no | local/USB/net own stack | no |
| Screenshot | `shot` JPEG | no | n/a | varies |

## Safety / privacy

- This repository **does not** ship `prod.keys` or console dumps. Provide your own keys on-device the usual Atmosphère way if a feature needs them.
- Do not commit LAN helper scripts, absolute home paths, or credentials. `.gitignore` already blocks `*.keys` and local NAS helpers.

## License

[MIT](LICENSE) © yorha59
