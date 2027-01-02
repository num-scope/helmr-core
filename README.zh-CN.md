# Helmr Core

[English](./README.md) · **简体中文**

Helmr Core 提供后台服务和 `helmr` 命令行工具，支持 macOS、Windows 和 Linux。每台主机独立管理智能体会话和定时任务。退出桌面端后，任务仍会在后台运行。

[桌面端](https://github.com/num-scope/helmr) · [下载版本](https://github.com/num-scope/helmr-core/releases) · [命令行指南](https://helmr.wu-clan.cc/docs/cli/)

## 快速开始

桌面安装包已包含 Core。直接运行 `helmr` 可打开桌面应用。只安装 Core 时，运行该命令会显示帮助。

如需单独构建 Core，请安装 [rustup](https://rustup.rs/)，在仓库根目录运行 `cargo build --release --locked`，然后将 `target/release` 加入 `PATH`。

在执行任务的主机上配置 Codex、Claude Code、[Antigravity CLI](https://antigravity.google/docs/ide/extensions/acp/)（`agy`）、Grok 或 Pi，然后启动后台并检查可用的智能体。

```sh
helmr daemon start
helmr status
helmr provider list
```

## 管理会话

| 命令 | 用途 |
| --- | --- |
| `helmr session list` | 列出本机会话 |
| `helmr session create codex .` | 在当前目录创建 Codex 会话 |
| `helmr session create claude .` | 在当前目录创建 Claude Code 会话 |
| `helmr provider models antigravity . --refresh` | 刷新 Antigravity 的模型列表和命令缓存 |
| `helmr session create antigravity .` | 在当前目录创建 Antigravity 会话 |
| `helmr --host build-server session list` | 通过 SSH 别名 `build-server` 查询远程会话 |
| `helmr resources` | 查看智能体进程和内存占用 |
| `helmr daemon restart` | 重启会话引擎，保持智能体运行 |
| `helmr daemon stop-if-idle` | 仅在空闲时停止后台 |

**`helmr daemon stop` 会中断正在执行的任务。** 使用 `helmr --help` 查看命令概览，使用 `helmr session send --help` 查看具体参数。原有的 `helmr sessions`、`helmr send` 等简写仍然可用。

## 更新与数据

运行 `helmr version` 查看本机版本。正式版可用 `helmr update --check` 检查更新，用 `helmr update` 安装兼容的 Core。源码构建和远程主机需要单独更新。

- **macOS 和 Linux** — `~/.config/helmr`
- **Windows** — `%LOCALAPPDATA%\NumScope\Helmr`

如需更改数据目录，请为客户端和后台设置相同的 `HELMR_HOME`，使用仅当前用户可访问的绝对路径。会话日志和机器人配置以明文保存，请勿写入密钥。

[MIT 许可协议](./LICENSE)
