use crate::{local, update};
use anyhow::{Context, Result, ensure};
use helmr_core::{holder::Holder, private_dir};
use std::{
    collections::VecDeque,
    path::Path,
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    process::Command,
    time::{sleep, timeout},
};

pub const RESTART: i32 = 75;
pub const UPGRADE: i32 = 76;

pub async fn run(home: &Path, fake: bool) -> Result<()> {
    private_dir(home)?;
    let mut options = helmr_protocol::private_file();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    // Keep the supervisor exclusive during the engine's restart gap.
    let lock = options
        .create(true)
        .truncate(false)
        .open(home.join("holder.lock"))?;
    lock.try_lock()
        .context("another daemon owns the providers")?;
    let exe = std::env::current_exe()?.canonicalize()?;
    let independent = update::independent(home, &exe);
    if independent {
        update::prune_bundled(home);
    }
    let mut engine = exe.clone();
    let mut previous = None;
    update::schedule(home);
    // Every engine this holder starts comes from its own executable or a
    // verified release in the same private directory.
    let mut holder = Holder::new(fake, independent);
    let mut failures = VecDeque::<Instant>::new();
    let signal = local::shutdown_signal();
    tokio::pin!(signal);
    loop {
        let mut command = Command::new(&engine);
        update::inherit_bundle(command.as_std_mut())?;
        #[cfg(windows)]
        command.creation_flags(0x08000000);
        let launch = command
            .arg("__engine")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        let mut child = match launch {
            Ok(child) => child,
            Err(e) => {
                if let Some(path) = previous.take() {
                    engine = path;
                    continue;
                }
                return Err(e.into());
            }
        };
        let started = Instant::now();
        // Dropping relay closes its pipes. The engine flushes and releases core.lock
        // before the next process can accept clients.
        let stopping = tokio::select! {
            _=&mut signal=>true,
            _=holder.relay(&mut child)=>false,
        };
        let status = match timeout(Duration::from_secs(5), child.wait()).await {
            Ok(status) => status?,
            Err(_) => {
                child.start_kill()?;
                child.wait().await?
            }
        };
        if stopping || status.success() {
            return Ok(());
        }
        if status.code() == Some(UPGRADE)
            && let Some(next) = update::selected(home)
        {
            // The engine made the idle decision on its serialized request queue.
            let mut cmd = std::process::Command::new(next);
            update::inherit_bundle(&mut cmd)?;
            cmd.arg("daemon");
            if fake {
                cmd.arg("--fake");
            }
            drop(lock);
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                return Err(cmd.exec().into());
            }
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x08000000).spawn()?;
                return Ok(());
            }
        }
        if matches!(status.code(), Some(RESTART | UPGRADE)) {
            let next = update::selected(home).unwrap_or_else(|| exe.clone());
            if next != engine {
                previous = Some(std::mem::replace(&mut engine, next));
            }
            continue;
        }
        if let Some(path) = previous.take()
            && started.elapsed() < Duration::from_secs(15)
        {
            // A candidate that dies before the update handshake must not take agents with it.
            engine = path;
            continue;
        }
        failures.retain(|t| t.elapsed() < Duration::from_secs(60));
        ensure!(
            failures.len() < 4,
            "engine restart limit exceeded after {status}"
        );
        failures.push_back(Instant::now());
        sleep(Duration::from_millis(100 << (failures.len() - 1))).await;
    }
}
