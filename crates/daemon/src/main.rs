use anyhow::{Context, Result, bail, ensure};
mod ipc;
mod ssh;
mod transport;
use helmr_core::{Runtime, private_dir};
use std::{
    fs::{self, OpenOptions, Permissions},
    io::Write,
    os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};
use tokio::{
    net::UnixListener,
    signal::unix::{SignalKind, signal},
    task::JoinSet,
    time::timeout,
};
fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}
use std::{
    env,
    os::unix::process::CommandExt,
    process::{Command, Stdio},
    time::Duration,
};

fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    let command = args.next().unwrap_or_default();
    let flags = args.collect::<Vec<_>>();
    if matches!(command.as_str(), "" | "--help" | "-h") {
        println!(
            "helmr-core daemon [--detach] [--fake]\nhelmr-core status | stop | bridge\nHELMR_HOME defaults to ~/.config/helmr"
        );
        return Ok(());
    }
    if command == "--version" {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    ensure!(
        flags.is_empty()
            || (command == "daemon"
                && flags
                    .iter()
                    .all(|f| matches!(f.as_str(), "--fake" | "--detach"))),
        "invalid flags"
    );
    let home = helmr_protocol::home().context("missing home directory")?;
    ensure!(home.is_absolute(), "HELMR_HOME must be absolute");
    if flags.iter().any(|f| f == "--detach") {
        let mut child = Command::new(env::current_exe()?)
            .arg("daemon")
            .args(flags.iter().filter(|f| *f != "--detach"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()?;
        for _ in 0..100 {
            if child.try_wait()?.is_some() {
                bail!("daemon failed to start; run in foreground for details");
            }
            if std::os::unix::net::UnixStream::connect(home.join("core.sock")).is_ok() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        bail!("daemon startup timeout");
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    if command == "bridge" {
        let result = runtime.block_on(transport::bridge(&home));
        // Tokio stdin can still be blocked in a read after the daemon closes
        // its socket. Do not hold the SSH channel open waiting for more input.
        runtime.shutdown_background();
        return result;
    }
    runtime.block_on(async {
        match command.as_str() {
            "daemon" => serve(home, flags.iter().any(|f| f == "--fake")).await,
            "status" | "stop" => control(&home, command == "stop").await,
            _ => bail!("unknown command; use --help"),
        }
    })
}

pub async fn control(home: &Path, stop: bool) -> Result<()> {
    let socket = tokio::net::UnixStream::connect(home.join("core.sock"))
        .await
        .context("daemon not running")?;
    let token = fs::read_to_string(home.join("core.token"))?;
    timeout(Duration::from_secs(5), ipc::control(socket, token, stop)).await?
}
pub async fn serve(home: PathBuf, fake: bool) -> Result<()> {
    ensure!(home.is_absolute(), "core home must be absolute");
    private_dir(&home)?;
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(home.join("core.lock"))?;
    lock.try_lock().context("another daemon holds core.lock")?;
    let dir = home.join("sessions");
    private_dir(&dir)?;
    let token_path = home.join("core.token");
    let token = if token_path.exists() {
        let meta = fs::symlink_metadata(&token_path)?;
        ensure!(
            meta.is_file() && meta.mode() & 0o077 == 0 && meta.uid() == unsafe { libc::geteuid() },
            "unsafe token file"
        );
        let token = fs::read_to_string(&token_path)?;
        ensure!(token.len() >= 32, "invalid token file");
        token
    } else {
        let token = format!("{}{}", id(), id());
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(token_path)?
            .write_all(token.as_bytes())?;
        token
    };
    let (runtime, engine) = Runtime::open(dir, fake)?;
    let socket = home.join("core.sock");
    if let Ok(meta) = fs::symlink_metadata(&socket) {
        ensure!(
            meta.file_type().is_socket(),
            "unexpected file at socket path"
        );
        fs::remove_file(&socket)?;
    }
    let listener = UnixListener::bind(&socket)?;
    fs::set_permissions(&socket, Permissions::from_mode(0o600))?;
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut task = tokio::task::spawn_blocking(engine);
    let mut clients = JoinSet::new();
    let result = loop {
        tokio::select! {
            r=&mut task=>break r?,
            _=term.recv()=>break shutdown(&runtime,task).await,
            _=interrupt.recv()=>break shutdown(&runtime,task).await,
            Some(_)=clients.join_next()=>{},
            incoming=listener.accept()=>{
                let Ok((connection,_))=incoming else{continue;};
                if clients.len()>=64 {continue;}
                let tx=runtime.clone();
                let token=token.clone();
                clients.spawn(async move{let _=ipc::connection(connection,&token,tx).await;});
            }
        }
    };
    drop(listener);
    let _ = fs::remove_file(socket);
    let _ = timeout(Duration::from_millis(250), async {
        while clients.join_next().await.is_some() {}
    })
    .await;
    result
}

async fn shutdown(tx: &Runtime, task: tokio::task::JoinHandle<Result<()>>) -> Result<()> {
    tx.shutdown().await;
    task.await?
}
