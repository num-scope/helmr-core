# helmr-core

[Helmr](https://github.com/num-scope/helmr) 的后台服务和命令行工具，支持 macOS、Windows 和 Linux。每台主机独立管理项目、工作树和智能体会话。关闭桌面端后，后台任务和定时任务仍会继续运行。

## 快速启动

桌面安装包已包含 `helmr` 命令和配套后台。在安装目录直接运行 `helmr` 可打开桌面应用。只构建 Core 时，运行 `helmr` 会显示命令帮助。在仓库根目录运行以下命令。

```sh
cargo build --release --locked
export PATH="$PWD/target/release:$PATH"
helmr daemon start
helmr status
```

## 管理会话

在执行任务的主机上配置智能体，然后用 `helmr` 查询模型和会话。远程示例中的 `build-server` 是 SSH 别名。

```sh
helmr providers
helmr models codex
helmr sessions
helmr --host build-server sessions
helmr resources
```

## 进程与恢复

`helmr daemon start` 启动托管进程（`holder_pid`）和会话引擎（`pid`）。前者持有智能体进程，后者管理客户端连接、日志和调度。执行 `helmr daemon restart` 可以单独重启引擎。命令等待新引擎接管，正在运行的智能体保留原进程。引擎异常退出时，托管进程会退避重试，60 秒内最多尝试 4 次。

托管进程保留未确认的输出。引擎写入日志后确认进度，重连时按进程代次和序号去重。流式文本最多等 100 毫秒，积累 32 条或 32 KiB 时提前提交。审批、队列变更和回合结束立即提交。发生故障时不会自动重发用户指令或审批决定。托管进程本身退出或机器重启后，未完成的任务可能需要手动恢复。

`helmr resources` 列出驻留会话、智能体主进程 PID 和常驻内存字节数。各主机单独配置以下启动环境变量。

| 变量 | 默认值 | 说明 |
| --- | --- | --- |
| `HELMR_IDLE_SECONDS` | 900 | 可恢复的空闲会话超时后释放进程，下次发送时唤醒。0 关闭计时回收 |
| `HELMR_MAX_AGENTS` | 32 | 驻留会话数上限，范围 1 到 1024 |
| `HELMR_AGENT_MEMORY_MIB` | 0 | 主进程 RSS 合计软限制，单位 MiB。0 关闭 |

达到上限时，优先释放空闲最久且能恢复的进程。正在执行、等待审批或回答的会话不会被回收。没有可用容量时，新建或唤醒会话返回 `agent_limit`。

完整更新托管进程或修改启动环境前，请等待任务结束、保存草稿并退出桌面端。执行 `helmr daemon stop-if-idle` 后再启动新版本。`helmr daemon stop` 会中断正在执行的任务。远程主机需要单独更新。详见 [CLI 与后台管理](https://helmr.wu-clan.cc/docs/cli/)。

## 数据目录

macOS 和 Linux 默认使用 `~/.config/helmr`，Windows 使用 `%LOCALAPPDATA%\NumScope\Helmr`。可通过 `HELMR_HOME` 指定当前用户独享的绝对路径，客户端和后台需使用同一目录。

会话日志和机器人配置以明文保存，请勿写入密钥。
