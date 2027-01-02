//! Headless Helmr session runtime. The executable and OS listener live in helmr-daemon.
pub use helmr_protocol as protocol;
mod agents;
mod claude_config;
mod codex_config;
mod discovery;
mod engine;
pub use engine::Exit;
pub mod git;
mod grok_config;
pub mod holder;
mod ipc;
mod journal;
mod models;
mod pi_config;
mod provider;
pub use ipc::{failure, frame, response};

use anyhow::{Result, ensure};
use engine::{Engine, EngineMsg};
use std::{
    env, fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
#[cfg(unix)]
use std::{
    fs::Permissions,
    os::unix::fs::{MetadataExt, PermissionsExt},
};
use tokio::sync::mpsc;
use uuid::Uuid;

fn id() -> String {
    Uuid::new_v4().to_string()
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

pub fn private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    let meta = fs::symlink_metadata(path)?;
    ensure!(meta.is_dir(), "unsafe data directory");
    #[cfg(unix)]
    ensure!(
        meta.uid() == unsafe { libc::geteuid() },
        "unsafe data directory"
    );
    #[cfg(unix)]
    if meta.mode() & 0o077 != 0 {
        ensure!(
            fs::read_dir(path)?.next().is_none(),
            "HELMR_HOME must be a dedicated private directory (0700)"
        );
        fs::set_permissions(path, Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn agent_dirs(fallback: bool) -> Vec<PathBuf> {
    let mut dirs = env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .filter(|dir| dir.is_absolute())
        .collect::<Vec<_>>();
    if fallback {
        if let Some(home) = std::env::home_dir().filter(|h| h.is_absolute()) {
            for sub in [
                ".local/bin",
                ".vite-plus/bin",
                ".pi/agent/bin",
                ".grok/bin",
                ".npm-global/bin",
                ".bun/bin",
                ".volta/bin",
            ] {
                dirs.push(home.join(sub));
            }
        }
        #[cfg(unix)]
        dirs.extend(["/opt/homebrew/bin".into(), "/usr/local/bin".into()]);
        #[cfg(windows)]
        if let Some(appdata) = env::var_os("APPDATA") {
            dirs.push(PathBuf::from(appdata).join("npm"));
        }
    }
    dirs
}

fn executable(agent: &str, fake: bool) -> Option<PathBuf> {
    let agent = provider::driver(agent)?.executable();
    #[cfg(windows)]
    return agent_dirs(!fake)
        .into_iter()
        .chain(
            (agent == "agy" && !fake)
                .then(|| env::var_os("LOCALAPPDATA"))
                .flatten()
                .map(|root| PathBuf::from(root).join("agy").join("bin")),
        )
        .flat_map(|dir| ["exe", "cmd", "bat"].map(|ext| dir.join(agent).with_extension(ext)))
        .find(|path| path.is_file());
    #[cfg(unix)]
    agent_dirs(!fake)
        .into_iter()
        .map(|d| d.join(agent))
        .find(|p| {
            p.metadata()
                .is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
        })
}

/// One serialized owner for all sessions on this host. The caller owns the
/// home lock, authentication, and the lifetime of the blocking actor.
#[derive(Clone)]
pub struct Runtime(mpsc::Sender<EngineMsg>);

impl Runtime {
    pub async fn open(dir: PathBuf) -> Result<(Self, impl FnOnce() -> Result<Exit> + Send)> {
        let (tx, rx) = mpsc::channel(256);
        let welcome = holder::attach(tx.clone()).await?;
        let worker = tx.clone();
        let engine =
            tokio::task::spawn_blocking(move || Engine::load(dir, worker, welcome)).await??;
        Ok((Self(tx), move || engine.run(rx)))
    }

    pub async fn connect(
        &self,
        key: String,
        out: mpsc::Sender<Vec<u8>>,
        relay: bool,
    ) -> Result<()> {
        self.0.send(EngineMsg::Connect(key, out, relay)).await?;
        Ok(())
    }

    pub async fn request(&self, key: String, request: protocol::Request) -> Result<()> {
        self.0.send(EngineMsg::Request(key, request)).await?;
        Ok(())
    }

    pub async fn remote_activity(
        &self,
        host: &str,
        link: &str,
        counts: Option<protocol::workspace::Activity>,
    ) {
        let _ = self
            .0
            .send(EngineMsg::Activity(host.into(), link.into(), counts))
            .await;
    }

    pub async fn disconnect(&self, key: String) {
        let _ = self.0.send(EngineMsg::Disconnect(key)).await;
    }

    pub async fn shutdown(&self) {
        let _ = self.0.send(EngineMsg::Shutdown).await;
    }
}
