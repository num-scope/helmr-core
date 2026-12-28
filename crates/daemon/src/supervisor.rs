use crate::local;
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
    let exe = std::env::current_exe()?;
    let mut holder = Holder::new(fake);
    let mut failures = VecDeque::<Instant>::new();
    let signal = local::shutdown_signal();
    tokio::pin!(signal);
    loop {
        let mut command = Command::new(&exe);
        #[cfg(windows)]
        command.creation_flags(0x08000000);
        let mut child = command
            .arg("__engine")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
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
        if status.code() == Some(RESTART) {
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
