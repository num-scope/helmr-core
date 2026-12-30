use anyhow::{Context, Result, bail, ensure};
mod ipc;
mod local;
mod ssh;
mod supervisor;
mod transport;
mod update;
use helmr_core::{Exit, Runtime, private_dir};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use tokio::{task::JoinSet, time::timeout};
fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}
use std::{env, time::Duration};

#[cfg(unix)]
use std::os::unix::{
    fs::{MetadataExt, OpenOptionsExt},
    process::CommandExt,
};
#[cfg(unix)]
use std::process::{Command, Stdio};

fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    let command = args.next().unwrap_or_default();
    let flags = args.collect::<Vec<_>>();
    if matches!(command.as_str(), "" | "--help" | "-h") {
        println!(
            "helmr-core daemon [--detach] [--fake]\nhelmr-core status | restart | stop | stop-if-idle | bridge\nHELMR_HOME overrides the per-user data directory"
        );
        return Ok(());
    }
    if command == "--release-info" {
        println!("{}", update::info());
        return Ok(());
    }
    if command == "--version" {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    ensure!(
        flags.is_empty()
            || (command == "update"
                && flags.len() == 1
                && matches!(
                    flags[0].as_str(),
                    "--check" | "--status" | "--auto" | "--preserve"
                ))
            || (command == "daemon"
                && flags
                    .iter()
                    .all(|f| matches!(f.as_str(), "--fake" | "--detach"))),
        "invalid flags"
    );
    let home = helmr_protocol::home().context("missing home directory")?;
    ensure!(home.is_absolute(), "HELMR_HOME must be absolute");
    if command == "daemon"
        && let Some(next) = update::launcher(&home).unwrap_or_else(|err| {
            eprintln!("Cannot prepare a separate Core executable: {err}");
            None
        })
    {
        let mut cmd = std::process::Command::new(next);
        cmd.current_dir(&home).args(env::args_os().skip(1));
        update::inherit_bundle(&mut cmd)?;
        #[cfg(unix)]
        let err = cmd.exec();
        #[cfg(windows)]
        let err = match cmd.status() {
            Ok(status) => {
                ensure!(status.success(), "updated daemon failed to start");
                return Ok(());
            }
            Err(err) => err,
        };
        // A noexec home can still run the bundled daemon. Desktop updates will
        // use the idle-only path because the holder remains in the bundle.
        if err.kind() != std::io::ErrorKind::PermissionDenied {
            return Err(err.into());
        }
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    if flags.iter().any(|f| f == "--detach") {
        #[cfg(unix)]
        let mut child = Command::new(env::current_exe()?)
            .process_group(0)
            .arg("daemon")
            .args(flags.iter().filter(|f| *f != "--detach"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        #[cfg(windows)]
        let child = local::spawn_detached(flags.iter().any(|f| f == "--fake"))?;
        for _ in 0..100 {
            #[cfg(unix)]
            let exited = child.try_wait()?.is_some();
            #[cfg(windows)]
            let exited = local::exited(&child)?;
            if exited {
                bail!("daemon failed to start; run in foreground for details");
            }
            if runtime.block_on(helmr_client::connect_local(&home)).is_ok() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        bail!("daemon startup timeout");
    }
    if command == "__engine" {
        let result = runtime.block_on(serve(home));
        // The holder keeps stdin open through the complete engine shutdown.
        runtime.shutdown_background();
        match result? {
            Exit::Restart => std::process::exit(supervisor::RESTART),
            Exit::UpgradeHolder => std::process::exit(supervisor::UPGRADE),
            Exit::Stop => return Ok(()),
        }
    }
    if command == "bridge" {
        let result = runtime.block_on(transport::bridge(&home));
        // Tokio stdin can still be blocked in a read after the daemon closes
        // its socket. Do not hold the SSH channel open waiting for more input.
        runtime.shutdown_background();
        return result;
    }
    runtime.block_on(async {
        match command.as_str() {
            "daemon" => supervisor::run(&home, flags.iter().any(|f| f == "--fake")).await,
            "update" => {
                let status = update::run(&home, flags.first().map_or("", String::as_str)).await?;
                println!("{}", serde_json::to_string(&status)?);
                Ok(())
            }
            "status" | "restart" | "stop" | "stop-if-idle" => {
                let result = control(&home, &command).await?;
                if !result.is_null() {
                    println!("{result}");
                }
                Ok(())
            }
            _ => bail!("unknown command; use --help"),
        }
    })
}

pub async fn control(home: &Path, action: &str) -> Result<serde_json::Value> {
    let socket = match helmr_client::connect_local(home).await {
        Err(e)
            if action == "stop-if-idle"
                && matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
        {
            return Ok(serde_json::Value::Null);
        }
        r => r.context("daemon not running")?,
    };
    let token = fs::read_to_string(home.join("core.token"))?;
    let reply = timeout(
        Duration::from_secs(5),
        ipc::control(socket, token.clone(), action),
    )
    .await??;
    if action == "restart" {
        // A successful restart means callers can immediately issue the next command.
        let ready = timeout(Duration::from_secs(15), async {
            loop {
                tokio::time::sleep(Duration::from_millis(50)).await;
                if let Ok(socket) = helmr_client::connect_local(home).await
                    && let Ok(status) = ipc::control(socket, token.clone(), "status").await
                    && status["pid"] != reply["pid"]
                    && status["holder_pid"] == reply["holder_pid"]
                {
                    break status;
                }
            }
        })
        .await
        .context("engine did not reconnect to the original holder")?;
        Ok(ready)
    } else {
        Ok(reply)
    }
}
async fn serve(home: PathBuf) -> Result<Exit> {
    ensure!(home.is_absolute(), "core home must be absolute");
    private_dir(&home)?;
    let mut options = helmr_protocol::private_file();
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW);
    let lock = options
        .create(true)
        .truncate(false)
        .open(home.join("core.lock"))?;
    lock.try_lock().context("another daemon holds core.lock")?;
    let dir = home.join("sessions");
    private_dir(&dir)?;
    let token_path = home.join("core.token");
    let token = if token_path.exists() {
        let meta = fs::symlink_metadata(&token_path)?;
        ensure!(meta.is_file(), "unsafe token file");
        #[cfg(unix)]
        ensure!(
            meta.mode() & 0o077 == 0 && meta.uid() == unsafe { libc::geteuid() },
            "unsafe token file"
        );
        let token = fs::read_to_string(&token_path)?;
        ensure!(token.len() >= 32, "invalid token file");
        token
    } else {
        let token = format!("{}{}", id(), id());
        helmr_protocol::private_file()
            .create_new(true)
            .write(true)
            .open(token_path)?
            .write_all(token.as_bytes())?;
        token
    };
    let (runtime, engine) = Runtime::open(dir).await?;
    let mut listener = local::Listener::bind(&home)?;
    let signal = local::shutdown_signal();
    tokio::pin!(signal);
    let mut task = tokio::task::spawn_blocking(engine);
    let mut clients = JoinSet::new();
    let result = loop {
        tokio::select! {
            r=&mut task=>break r?,
            _=&mut signal=>break shutdown(&runtime,task).await,
            Some(_)=clients.join_next()=>{},
            incoming=listener.accept()=>{
                let connection = incoming?;
                if clients.len()>=64 {continue;}
                let tx=runtime.clone();
                let token=token.clone();
                clients.spawn(async move{let _=ipc::connection(connection,&token,tx).await;});
            }
        }
    };
    drop(listener);
    let _ = timeout(Duration::from_millis(250), async {
        while clients.join_next().await.is_some() {}
    })
    .await;
    result
}

async fn shutdown(tx: &Runtime, task: tokio::task::JoinHandle<Result<Exit>>) -> Result<Exit> {
    tx.shutdown().await;
    task.await?
}
