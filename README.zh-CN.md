# swagent

[English](README.md) | [简体中文](README.zh-CN.md)

<p align="center">
  <img src="docs/banner.png" alt="swagent" width="900"/>
</p>

无界面的 Atmosphere **sysmodule**：把 Switch 变成一台可脚本化的 TCP 命令代理——装 NSP、热更新自身、读写 SD、截 JPEG、查状态。

- **Title ID：** `430000000000000B`
- **端口：** `6000`（命令，CRLF）· `6001`（心跳 `pong`）
- **实现：** Rust `no_std` staticlib + 薄 C ABI shim，链官方 libnx/devkitA64
- **当前版本串：** `swagent-1.37-rs`

> **声明** — 仅供自有主机、合法内容。仓库不含 keys / 固件 / 任天堂专有代码。与 Nintendo 无关。风险自负。

## 定位

![架构示意](docs/architecture.png)

常见方案要么是完整 FTP，要么是按键代理，要么是机内 GUI 安装器。swagent 反着来：给笔记本 / CI agent 留一条**常驻命令管道**。安装不占收包线程；`ping` / `version` / `update` 保持快路径；listener 由单一 owner 负责重建，避免乱关 FD。

## 安装

### 环境

- 主机已跑 Atmosphère
- 编译机：`$DEVKITPRO`（默认 `$HOME/devkitpro`）、libnx、rustup stable + `aarch64-unknown-none`

### Release（推荐）

1. 从 [最新 Release](https://github.com/yorha59/swagent/releases/latest) 下载 `swagent.nsp`
2. 放到 SD：

```text
atmosphere/contents/430000000000000B/exefs.nsp
atmosphere/contents/430000000000000B/flags/boot2.flag   # 空文件即可
```

3. 重启进 Atmosphère 一次。之后可用在线 `update` 热替换，不必再重启。

### 源码编译

```sh
rustup target add aarch64-unknown-none
make -j2
make check
cp -R dist/atmosphere /path/to/sd_root/
```

可选 hbmenu 版：`make nro` → `dist/switch/swagent.nro` 拷到 `/switch/`。

## 上手

![命令示例](docs/protocol-demo.png)

```sh
printf 'ping\r\nversion\r\n' | nc SWITCH_IP 6000
printf 'x' | nc SWITCH_IP 6001   # 任意字节 → pong
printf 'install http://PC:8000/game.nsp sd md5=HEX\r\n' | nc SWITCH_IP 6000
printf 'update http://PC:8000/swagent.nsp\r\n' | nc SWITCH_IP 6000
printf 'shot\r\n' | nc SWITCH_IP 6000
```

仅支持明文 HTTP（无 HTTPS / 无跳转 / 无压缩体）。

## 命令摘要

| 命令 | 作用 |
| --- | --- |
| `ping` / `version` / `status` / `log` | 存活与诊断 |
| `install` / `update` | HTTP 装包 / 热更自身 |
| `shot` / `hash` / `cat`·`put`·`ls`·`mkdir`·`rm`·`tail` | 截屏与 SD 文件 |
| `ps` / `kill` / `launch` / `quit` | 进程（`launch` 需开 am.debug） |
| `installed` / `dump` / `set` / `sleep` / `wifi` / `reboot` | 已装列表、导出、设置、整机重启 |
| `mem` / `mem attach` / `mem detach` / `mem map` / `mem read SPEC LEN` | 只读查看前台游戏进程内存（`main+0x…`、`heap+0x…`、`abs:0x…`，≤ 4 MiB，MD5 帧） |
| `controller connect` / `controller status` / `controller tap` / `controller disconnect` | 在同一连接内使用虚拟 Pro 手柄 |

细节与演进记录见 [CHANGELOG.md](CHANGELOG.md)。

## 虚拟手柄

需要 Atmosphère 常驻版、系统固件 13.0.0 或更高版本，以及可用的 `hid:dbg` HDLS 服务。hbmenu NRO 版不支持此功能。保持同一个 TCP 6000 连接，每条命令都用 CRLF 结尾，并在收到回复后再发送下一条命令。

- `controller connect` 连接虚拟 Pro 手柄，`controller status` 查询归属。
- `controller tap L+R` 同时按下 L 和 R，用于手柄选择。`controller tap L+DDOWN+RS` 同时按下 L、方向键下和右摇杆按键，用于 Tesla。
- 导航可用 `A`、`B`、`DUP`、`DDOWN`、`DLEFT`、`DRIGHT`。按钮名区分大小写。可追加十进制时长（20–250 毫秒，默认 100 毫秒），例如 `controller tap A 80`。每次按键后归零。
- `controller disconnect` 主动断开手柄。持有连接退出、达到空闲超时、整机重启或热替换时，命令线程会清理手柄。重新连接不会重放输入。Switch 23.0.1 上的手柄选择与 Tesla 行为仍需实机验证。

## `mem` 与 dmnt:cht 共存

`mem` 严格只读（产物中不链接 `svcWriteDebugProcessMemory`）。Horizon 每进程只允许
一个调试器：若 Atmosphère 的金手指引擎（`dmnt:cht`）或其他调试器已占用游戏，
`mem attach` 返回 `mem: error debugger busy rc=<N>`，而不会强关 `dmnt` 会话。需要
释放调试位时，可用自制 overlay 调 `dmnt:cht` `ForceCloseCheatProcess`，或在
`sdmc:/atmosphere/config/system_settings.ini` 关闭自动附加金手指：

```ini
[atmosphere]
dmnt_cheats_enabled_by_default = u8!0x0
```

## 安全

仓库**不**附带 `prod.keys`。不要提交内网脚本、本机绝对路径或凭证。

## License

[MIT](LICENSE) © yorha59
