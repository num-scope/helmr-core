# helmr-core

helmr-core 是管理智能体会话和后台任务的核心库，也可以作为独立服务运行。每台主机分别管理自己的项目、工作树和机器人。客户端断开后，正在运行的任务和定时任务仍会继续。

## 快速启动

当前开发版面向 macOS 和 Linux，已在 macOS 上验证。在仓库根目录构建并启动服务。

```sh
cargo build --release --locked
./target/release/helmr-core daemon --detach
./target/release/helmr-core status
```

## 管理会话

在执行任务的主机上配置你要使用的智能体。通过内置命令行工具查看智能体和会话。

```sh
./target/release/helmrctl providers
./target/release/helmrctl sessions
./target/release/helmrctl --help
```

要查看远程主机的会话，运行 `./target/release/helmrctl --host build-server sessions`，将 `build-server` 换成 SSH 别名。

## 更新正在运行的后台

`helmr-core` 负责启停本机服务，`helmrctl` 负责管理会话。重新编译后，已启动的后台仍会运行旧代码。在本仓库根目录用最新源码构建并检查状态。

```sh
cargo build --release --locked
./target/release/helmr-core status
```

**停止服务会中断任务。** 先保存桌面端草稿并退出应用。确认 `running` 为 `0` 且没有需要保留的活动会话后，依次执行以下命令。如果当前没有后台进程，跳过 `stop`。

```sh
./target/release/helmr-core stop
./target/release/helmr-core daemon --detach
./target/release/helmr-core status
./target/release/helmrctl providers
```

`providers` 返回 `"completions":true` 表示后台支持文件、命令和技能补全。对于远程项目，需在对应主机更新并重启服务。重新连接后可用 `./target/release/helmrctl --host build-server providers` 验证，将 `build-server` 换成 SSH 别名。

## 数据目录

默认目录为 `~/.config/helmr`。可通过 `HELMR_HOME` 指定其他绝对路径，服务与本机客户端需使用同一目录。会话日志和机器人配置以明文保存，请勿写入密钥。
