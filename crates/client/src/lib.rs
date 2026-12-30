//! UI-independent Helmr client for a local or SSH-hosted daemon.
mod timeline;
pub mod updates;
mod upload;
pub use timeline::Timeline;
mod gateway;
mod hosts;
pub use gateway::InstallRequest;
pub use hosts::{ssh_hosts, valid_host};

static UPDATING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Suspend local reconnects while the installer replaces the bundled daemon.
pub fn pause_for_update(updating: bool) {
    UPDATING.store(updating, std::sync::atomic::Ordering::Release);
}

use helmr_protocol::{Command, MAX_FRAME, Request, Response, VERSION};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{self, ErrorKind},
    path::PathBuf,
    process::Stdio,
    sync::mpsc,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::{mpsc as channel, watch},
    time::{Duration, sleep, timeout},
};

#[cfg(unix)]
pub type LocalStream = tokio::net::UnixStream;
#[cfg(windows)]
pub type LocalStream = tokio::net::windows::named_pipe::NamedPipeClient;

pub async fn connect_local(home: &std::path::Path) -> io::Result<LocalStream> {
    #[cfg(unix)]
    return LocalStream::connect(home.join("core.sock")).await;
    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::ClientOptions;
        let name = std::fs::read_to_string(home.join("core.pipe"))?;
        if name.len() != 32 || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(io::Error::other("无效的后台管道名称"));
        }
        let pipe = format!(r"\\.\pipe\helmr-{name}");
        for _ in 0..50 {
            match ClientOptions::new().open(&pipe) {
                Err(e) if e.raw_os_error() == Some(231) => sleep(Duration::from_millis(20)).await,
                other => return other,
            }
        }
        Err(io::Error::new(ErrorKind::TimedOut, "后台管道繁忙"))
    }
}

pub enum Update {
    Connected,
    InstallRequired(InstallRequest),
    Offline(String),
    Reply(Box<Command>, Response),
    Event(String, Value),
}

pub struct Client {
    send: channel::Sender<(Command, bool)>,
    version: watch::Receiver<Option<String>>,
    pub inbox: mpsc::Receiver<Update>,
}

impl Client {
    pub fn start(host: String, wake: impl Fn() + Send + 'static) -> Self {
        Self::launch(host, None, wake)
    }

    /// Only call after the user has confirmed this particular remote installation.
    pub fn install_and_connect(request: InstallRequest, wake: impl Fn() + Send + 'static) -> Self {
        Self::launch(request.host.clone(), Some(request), wake)
    }

    fn launch(
        host: String,
        install: Option<InstallRequest>,
        wake: impl Fn() + Send + 'static,
    ) -> Self {
        let (send, mut commands) = channel::channel(64);
        let (out, inbox) = mpsc::sync_channel(256);
        let (publish, version) = watch::channel(None);
        std::thread::spawn(move || {
            let post = |update| {
                let ok = out.send(update).is_ok();
                wake();
                ok
            };
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let mut approval = install.map(|r| r.approval);
                let mut delay = 250;
                let mut tried_start = false;
                loop {
                    if UPDATING.load(std::sync::atomic::Ordering::Acquire) {
                        sleep(Duration::from_millis(200)).await;
                        continue;
                    }
                    let result = connect(&host, &mut tried_start, approval.take()).await;
                    let remote = !host.is_empty();
                    let error = match result {
                        Ok(Connection::NeedsInstall(request)) => {
                            post(Update::InstallRequired(request));
                            break;
                        }
                        Ok(Connection::Ready(stream, version)) => {
                            publish.send_replace(version);
                            delay = 250;
                            if !post(Update::Connected) {
                                break;
                            }
                            match exchange(stream, &mut commands, &post).await {
                                Ok(()) => break,
                                Err(e) => e,
                            }
                        }
                        Err(e) => e,
                    };
                    publish.send_replace(None);
                    if !post(Update::Offline(error.to_string())) {
                        break;
                    }
                    if remote
                        || matches!(
                            error.kind(),
                            ErrorKind::PermissionDenied | ErrorKind::Unsupported
                        )
                    {
                        break;
                    }
                    sleep(Duration::from_millis(delay)).await;
                    delay = (delay * 2).min(4000);
                    while commands.try_recv().is_ok() {}
                    if commands.is_closed() {
                        break;
                    }
                }
            });
        });
        Self {
            send,
            inbox,
            version,
        }
    }

    /// Version reported by the current daemon's hello, if available.
    pub fn server_version(&self) -> Option<String> {
        self.version.borrow().clone()
    }

    pub fn send(&self, cmd: Command) -> bool {
        self.send.try_send((cmd, false)).is_ok()
    }

    /// Copy selected local files to the execution host before message.send.
    /// Plain send() always treats paths as belonging to the daemon.
    pub fn send_with_upload(&self, cmd: Command) -> bool {
        self.send.try_send((cmd, true)).is_ok()
    }
}

enum Connection {
    Ready(BufReader<LocalStream>, Option<String>),
    NeedsInstall(InstallRequest),
}

/// Use the same backend for explicit daemon commands and on-demand startup.
pub fn core_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("HELMR_CORE") {
        return Some(p.into());
    }
    // On macOS the launch path may be a symlink in the user's bin directory.
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    let name = format!("helmr-core{}", std::env::consts::EXE_SUFFIX);
    let sibling = exe.parent()?.join(&name);
    if sibling.is_file() {
        return Some(sibling);
    }
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target");
    ["release", "debug"]
        .into_iter()
        .map(|mode| root.join(mode).join(&name))
        .find(|p| p.is_file())
}

async fn connect(
    host: &str,
    tried_start: &mut bool,
    install: Option<String>,
) -> io::Result<Connection> {
    let (stream, token) = {
        let home = helmr_protocol::home().ok_or_else(|| io::Error::other("找不到用户目录"))?;
        let stream = match connect_local(&home).await {
            Err(e)
                if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused)
                    && !*tried_start =>
            {
                *tried_start = true;
                let bin = core_path()
                    .ok_or_else(|| io::Error::other("未找到 helmr-core，请先构建后台服务"))?;
                let mut command = tokio::process::Command::new(bin);
                #[cfg(windows)]
                command.creation_flags(0x08000000);
                command
                    .args(["daemon", "--detach"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                if std::env::var_os("HELMR_FAKE").is_some() {
                    command.arg("--fake");
                }
                // Finder launches apps with a minimal PATH.
                let mut paths: Vec<_> =
                    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect();
                #[cfg(unix)]
                paths.extend([
                    PathBuf::from("/opt/homebrew/bin"),
                    PathBuf::from("/usr/local/bin"),
                ]);
                if let Some(user) = std::env::home_dir() {
                    paths.push(user.join(".local/bin"));
                }
                if let Ok(path) = std::env::join_paths(paths) {
                    command.env("PATH", path);
                }
                command.status().await?;
                connect_local(&home).await?
            }
            other => other?,
        };
        (stream, std::fs::read_to_string(home.join("core.token"))?)
    };
    let mut socket = BufReader::new(stream);
    let (local, ssh_bundle) = handshake(
        &mut socket,
        token,
        if host.is_empty() {
            "helmr"
        } else {
            "helmr-gateway"
        },
    )
    .await?;
    *tried_start = false;
    if host.is_empty() {
        return Ok(Connection::Ready(socket, local));
    }
    if let Some(request) = gateway::open(&mut socket, host, install, ssh_bundle).await? {
        return Ok(Connection::NeedsInstall(request));
    }
    let (version, _) = handshake(&mut socket, String::new(), "helmr-relay").await?;
    Ok(Connection::Ready(socket, version))
}

async fn handshake(
    socket: &mut BufReader<LocalStream>,
    token: String,
    client: &str,
) -> io::Result<(Option<String>, bool)> {
    let hello = Request {
        id: json!(0),
        command: Command::Hello {
            token,
            protocol: VERSION,
            client: client.into(),
        },
    };
    write(socket, &hello).await?;
    let response = timeout(Duration::from_secs(14), read(socket, &mut Vec::new()))
        .await
        .map_err(|_| io::Error::other("连接超时"))??;
    if response["ok"] != true {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "认证或协议版本不匹配，请检查 helmr-core",
        ));
    }
    let version = response["result"]["version"]
        .as_str()
        .filter(|v| {
            !v.is_empty()
                && v.len() <= 48
                && v.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
        })
        .map(str::to_owned);
    let ssh_bundle = response["result"]["features"]
        .as_array()
        .is_some_and(|features| features.iter().any(|f| f == "ssh_bundle"));
    Ok((version, ssh_bundle))
}

async fn write(socket: &mut BufReader<LocalStream>, req: &Request) -> io::Result<()> {
    let mut data = serde_json::to_vec(req)?;
    data.push(b'\n');
    timeout(Duration::from_secs(5), socket.get_mut().write_all(&data)).await??;
    Ok(())
}

async fn read(socket: &mut BufReader<LocalStream>, buf: &mut Vec<u8>) -> io::Result<Value> {
    loop {
        let bytes = socket.fill_buf().await?;
        if bytes.is_empty() {
            return Err(io::Error::new(ErrorKind::UnexpectedEof, "连接已断开"));
        }
        let pos = bytes.iter().position(|b| *b == b'\n');
        let n = pos.unwrap_or(bytes.len());
        if buf.len() + n > MAX_FRAME {
            return Err(io::Error::other("消息过长"));
        }
        buf.extend_from_slice(&bytes[..n]);
        socket.consume(n + usize::from(pos.is_some()));
        if pos.is_some() {
            let value = serde_json::from_slice(buf)?;
            buf.clear();
            return Ok(value);
        }
    }
}

async fn exchange(
    mut socket: BufReader<LocalStream>,
    commands: &mut channel::Receiver<(Command, bool)>,
    post: &impl Fn(Update) -> bool,
) -> io::Result<()> {
    let mut id = 0u64;
    let mut pending = HashMap::new();
    let mut uploading: Option<(Command, upload::Batch)> = None;
    let mut buf = Vec::new();
    loop {
        // A batch has one chunk in flight. Keep consuming live events while
        // waiting for its acknowledgement, preserving message order.
        let (mut command, batch) = tokio::select! {
            next=commands.recv(),if pending.len()<64 && uploading.is_none()=>{
                let Some((cmd,upload))=next else{return Ok(());};
                (cmd,upload.then(||(upload::Batch::default(),None)))
            }
            value=read(&mut socket,&mut buf)=>{
                let mut value=value?;
                if let Some(name)=value["event"].as_str(){
                    if !post(Update::Event(name.to_owned(),value["data"].take())) {return Ok(());}
                    continue;
                }
                let response:Response=serde_json::from_value(value)?;
                let Some(cmd)=response.id.as_u64().and_then(|n|pending.remove(&n)) else {continue;};
                if matches!(cmd,Command::AttachmentPut{..}) && let Some((cmd,batch))=uploading.take() {
                    if !response.ok {
                        if !post(Update::Reply(Box::new(cmd),response)) {return Ok(());}
                        continue;
                    }
                    (cmd,Some((batch,Some(response))))
                }else{
                    if !post(Update::Reply(Box::new(cmd),response)) {return Ok(());}
                    continue;
                }
            }
        };
        if let Some((mut batch, reply)) = batch {
            match batch.next(&mut command, reply.as_ref()) {
                Ok(Some(chunk)) => {
                    uploading = Some((command, batch));
                    command = chunk;
                }
                Ok(None) => {}
                Err(e) => {
                    let reply = Response {
                        id: Value::Null,
                        ok: false,
                        result: None,
                        error: Some(helmr_protocol::Error {
                            code: "upload".into(),
                            message: e.to_string(),
                        }),
                    };
                    if !post(Update::Reply(Box::new(command), reply)) {
                        return Ok(());
                    }
                    continue;
                }
            }
        }
        id += 1;
        let req = Request {
            id: json!(id),
            command,
        };
        write(&mut socket, &req).await?;
        pending.insert(id, req.command);
    }
}
