# helmr-core

[Helmr](https://github.com/num-scope/helmr) 的后台服务和命令行工具，支持 macOS、Windows 和 Linux。每台主机独立管理项目、工作树和智能体会话。关闭桌面端后，后台任务和定时任务仍会继续运行。

## 快速启动

桌面安装包已包含 `helmr-core` 和 `helmrctl`。独立运行时，在仓库根目录构建并启动服务。

```sh
cargo build --release --locked
./target/release/helmr-core daemon --detach
./target/release/helmr-core status
```

## 管理会话

在执行任务的主机上配置智能体，然后用 `helmrctl` 查询模型和会话。远程示例中的 `build-server` 是 SSH 别名。

```sh
./target/release/helmrctl providers
./target/release/helmrctl models codex
./target/release/helmrctl sessions
./target/release/helmrctl --host build-server sessions
```

更新本机后台前，请等待任务结束并保存桌面端草稿。远程主机需要单独更新。详见 [CLI 与后台管理](https://helmr.wu-clan.cc/docs/cli/)。

## 数据目录

macOS 和 Linux 默认使用 `~/.config/helmr`，Windows 使用 `%LOCALAPPDATA%\NumScope\Helmr`。可通过 `HELMR_HOME` 指定当前用户独享的绝对路径，客户端和后台需使用同一目录。

会话日志和机器人配置以明文保存，请勿写入密钥。
