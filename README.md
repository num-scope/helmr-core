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

## 独立更新

```sh
helmr version
helmr update --check
helmr update
```

正式版会检查更新是否与当前平台和协议兼容。本机更新保存在用户数据目录中，桌面安装包保持原样。启动时只选用比内置版本更新的兼容版本。使用 `HELMR_CORE` 指定的后台、默认源码构建和 SSH 部署的后台由用户自行维护。

默认由托管进程启动 15 秒后检查，此后每 6 小时检查一次，失败时 30 分钟后重试。桌面端退出后仍可更新。在「设置 → 更新」可为本机 Core 选择自动更新、仅通知或关闭。手动检查与安装不受该模式限制，也不会自动启动已停止的后台。

切换时引擎会短暂断开，原托管进程继续托管智能体。附件上传和 Git 操作会推迟切换。引擎接管后，托管进程等待常驻智能体释放且后台空闲再升级。`helmr version` 中的 `running` 和 `holder` 分别显示两者的版本。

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

手动替换源码构建的托管进程或修改启动环境前，请等待任务结束、保存草稿并退出桌面端。执行 `helmr daemon stop-if-idle` 后再启动新版本。`helmr daemon stop` 会中断正在执行的任务。远程主机需要单独更新。详见 [CLI 与后台管理](https://helmr.wu-clan.cc/docs/cli/)。

## 数据目录

macOS 和 Linux 默认使用 `~/.config/helmr`，Windows 使用 `%LOCALAPPDATA%\NumScope\Helmr`。可通过 `HELMR_HOME` 指定当前用户独享的绝对路径，客户端和后台需使用同一目录。

会话日志和机器人配置以明文保存，请勿写入密钥。
