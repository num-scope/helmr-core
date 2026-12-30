//! SSH startup and optional, user-approved installation of a bundled core.
use helmr_protocol::{SshBundle, workspace::valid_host};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Seek},
    path::PathBuf,
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::Command,
    time::timeout,
};

const SCRIPT: &str = include_str!("remote.sh");

/// Issued only after the target has reported that it needs a core. The host
/// and platform stay bound to this request until the caller accepts it.
pub struct InstallRequest {
    pub(crate) host: String,
    bundle: SshBundle,
    target: &'static str,
    platform: &'static str,
    incompatible: bool,
}

impl InstallRequest {
    fn approval(&self) -> String {
        format!(
            "{}:{}:{}:{}",
            self.host, self.bundle.version, self.target, self.incompatible
        )
    }
    fn binary(&self) -> io::Result<File> {
        let parent = self
            .bundle
            .core
            .parent()
            .ok_or_else(|| io::Error::other("找不到应用目录"))?;
        let path = if parent.join("cores").is_dir() {
            parent.join("cores").join(self.target).join("helmr-core")
        } else if parent.ends_with("MacOS") {
            parent
                .join("../Resources/cores")
                .join(self.target)
                .join("helmr-core")
        } else {
            let target = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target");
            target.join(self.target).join("release/helmr-core")
        };
        File::open(path).map_err(|_| {
            io::Error::other(format!(
                "应用缺少适用于 {} 的 helmr-core 安装包",
                self.platform
            ))
        })
    }

    pub(super) async fn install(self) -> io::Result<()> {
        let mut binary = self.binary()?;
        let mut sha = Sha256::new();
        io::copy(&mut binary, &mut sha)?;
        binary.rewind()?;
        let digest = format!("{:x}", sha.finalize());
        let mut cmd = command(
            &self.host,
            &self.bundle.version,
            &format!(" {} {digest}", self.target),
        )?;
        cmd.stdin(Stdio::from(binary)).stdout(Stdio::null());
        let status = timeout(Duration::from_secs(120), cmd.status())
            .await
            .map_err(|_| io::Error::other("传输超时，请重新连接"))??;
        if status.success() {
            Ok(())
        } else {
            Err(failure(status.code()))
        }
    }
}

fn command(host: &str, version: &str, args: &str) -> io::Result<Command> {
    if !valid_host(host) {
        return Err(io::Error::other("请输入 SSH Host 别名或 user@host"));
    }
    let program = std::env::var_os("HELMR_SSH")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| "ssh".into());
    let mut cmd = Command::new(program);
    // The version enters the remote shell. Accept only a strict semver token.
    if semver::Version::parse(version).is_err() {
        return Err(io::Error::other("无效的 Core 版本"));
    }
    let script = SCRIPT.replace("\r\n", "\n").replace('\'', "'\\''");
    cmd.args([
        "-T",
        "-oBatchMode=yes",
        "-oStrictHostKeyChecking=yes",
        "-oClearAllForwardings=yes",
        "-oForwardAgent=no",
        "-oForwardX11=no",
        "-oConnectTimeout=8",
        "-oServerAliveInterval=20",
        "-oServerAliveCountMax=3",
        "--",
        host,
    ])
    .arg(format!("sh -c '{script}' helmr {version}{args}"))
    .kill_on_drop(true)
    .stderr(Stdio::null());
    Ok(cmd)
}

fn failure(code: Option<i32>) -> io::Error {
    io::Error::other(match code {
        Some(51) => "远端缺少可用的用户主目录",
        Some(52) => "远端系统或架构已变更，请重新检测",
        Some(53) => "无法写入远端用户目录，请检查权限和剩余空间",
        Some(54) => "远端已有同名文件，未覆盖，请重新连接",
        Some(55) => "远端需要 sha256sum 或 shasum 才能校验安装包",
        Some(56) => "安装包校验失败，未安装，请重试",
        Some(57) => "远端无法运行此版本的 helmr-core，请检查系统和执行权限",
        Some(58) => "远端 helmr-core 启动失败，请检查用户目录权限与已有服务",
        Some(255) => "SSH 登录失败，请检查主机地址、主机密钥及免交互登录配置",
        _ => "远端准备失败，请检查 SSH 登录和远端 shell 环境",
    })
}

pub(super) enum Remote {
    Ready(tokio::io::DuplexStream),
    NeedsInstall(InstallRequest),
}

async fn open(host: &str, bundle: &SshBundle) -> io::Result<Remote> {
    timeout(Duration::from_secs(25), probe(host, bundle))
        .await
        .map_err(|_| io::Error::other("检测远端 helmr-core 超时，请检查 SSH 连接"))?
}

async fn probe(host: &str, bundle: &SshBundle) -> io::Result<Remote> {
    let mut child = command(host, &bundle.version, "")?
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut marker = Vec::new();
    (&mut out).take(256).read_until(b'\n', &mut marker).await?;
    if marker.is_empty() {
        return Err(failure(child.wait().await?.code()));
    }
    if marker != b"HELMR/1 ready\n" {
        let line = std::str::from_utf8(&marker).unwrap_or_default();
        let (incompatible, target) = if let Some(t) = line.strip_prefix("HELMR/1 missing ") {
            (false, t)
        } else if let Some(t) = line.strip_prefix("HELMR/1 incompatible ") {
            (true, t)
        } else {
            return Err(io::Error::other(
                "远端 shell 输出干扰了连接，请检查非交互式登录配置",
            ));
        };
        let (target, platform) = match target.trim_end() {
            "x86_64-unknown-linux-musl" => ("x86_64-unknown-linux-musl", "Linux x86-64"),
            "aarch64-unknown-linux-musl" => ("aarch64-unknown-linux-musl", "Linux ARM64"),
            "x86_64-apple-darwin" => ("x86_64-apple-darwin", "macOS Intel"),
            "aarch64-apple-darwin" => ("aarch64-apple-darwin", "macOS Apple 芯片"),
            _ => {
                return Err(io::Error::other(
                    "暂不支持在该系统上安装，请使用 Linux 或 macOS 的 ARM64 或 x86-64 主机",
                ));
            }
        };
        let status = child.wait().await?;
        if !status.success() {
            return Err(failure(status.code()));
        }
        let request = InstallRequest {
            host: host.into(),
            bundle: bundle.clone(),
            target,
            platform,
            incompatible,
        };
        request.binary()?;
        return Ok(Remote::NeedsInstall(request));
    }
    let (a, b) = tokio::io::duplex(65536);
    let (mut rx, mut tx) = tokio::io::split(a);
    let mut input = child.stdin.take().unwrap();
    tokio::spawn(async move {
        tokio::select! {
            _=tokio::io::copy(&mut out,&mut tx)=>{},
            _=tokio::io::copy(&mut rx,&mut input)=>{},
        }
        let _ = child.kill().await;
    });
    Ok(Remote::Ready(b))
}

/// Upgrade this authenticated local connection to a dedicated SSH bridge.
/// Only the explicit, matching approval may start an upload.
pub async fn tunnel(
    mut local: BufReader<impl tokio::io::AsyncRead + Unpin>,
    mut writer: impl tokio::io::AsyncWrite + Unpin,
    id: serde_json::Value,
    host: String,
    approval: Option<String>,
    bundle: Option<SshBundle>,
    runtime: helmr_core::Runtime,
) -> anyhow::Result<()> {
    use helmr_core::{failure, response};
    use serde_json::json;
    use tokio::io::AsyncWriteExt;
    let bundle = match bundle {
        Some(bundle) => {
            anyhow::ensure!(bundle.core.is_absolute(), "invalid Core path");
            bundle
        }
        None => SshBundle {
            core: std::env::var_os("HELMR_BUNDLED_CORE")
                .map(PathBuf::from)
                .unwrap_or(std::env::current_exe()?),
            version: std::env::var("HELMR_BUNDLED_VERSION")
                .unwrap_or_else(|_| env!("CARGO_PKG_VERSION").into()),
        },
    };
    let connect = async {
        match open(&host, &bundle).await? {
            Remote::NeedsInstall(request) if approval.as_ref() == Some(&request.approval()) => {
                request.install().await?;
                open(&host, &bundle).await
            }
            r => Ok(r),
        }
    };
    // No bytes are allowed before the upgrade reply. A cancelled connection
    // must not leave ssh running while the daemon waits for the remote peer.
    let mut peek = [0u8; 1];
    let result = tokio::select! {
        result = connect => result,
        _ = local.read(&mut peek) => return Ok(()),
    };
    let mut remote = match result {
        Ok(Remote::Ready(stream)) => stream,
        Ok(Remote::NeedsInstall(request)) => {
            let info = json!({"approval": request.approval(), "platform":request.platform,
                "incompatible":request.incompatible,"directory":format!("~/.local/share/helmr/core/{}", bundle.version)});
            writer.write_all(&response(id, Ok(info))).await?;
            return Ok(());
        }
        Err(e) => {
            writer
                .write_all(&response(id, Err(failure("ssh", &e.to_string()))))
                .await?;
            return Ok(());
        }
    };
    writer
        .write_all(&response(id, Ok(json!({"ready":true}))))
        .await?;
    let (rx, mut tx) = tokio::io::split(&mut remote);
    let link = crate::id();
    let forward = async {
        let mut read = BufReader::new(rx);
        loop {
            let mut bytes = helmr_core::frame(&mut read, &mut vec![]).await?;
            // Only host-local counts from the authenticated remote are
            // consumed here. Never propagate another machine's own fleet.
            if bytes.len() <= 512
                && bytes.starts_with(b"{\"event\":\"core.activity\"")
                && let Ok(event) = serde_json::from_slice::<helmr_protocol::Event>(&bytes)
            {
                let activity = serde_json::from_value(event.data)?;
                runtime.remote_activity(&host, &link, Some(activity)).await;
                continue;
            }
            bytes.push(b'\n');
            writer.write_all(&bytes).await?;
        }
        #[allow(unreachable_code)]
        Ok::<_, anyhow::Error>(())
    };
    let result = tokio::select! {
        r=forward=>r,
        r=tokio::io::copy(&mut local,&mut tx)=>r.map(|_|()).map_err(Into::into),
    };
    runtime.remote_activity(&host, &link, None).await;
    result
}
