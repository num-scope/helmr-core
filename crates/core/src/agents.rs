//! Host-local CLI paths shared by sessions, bots, history and completions.
use crate::{failure, provider, response};
use helmr_protocol::Error;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    process::Command,
    sync::{Semaphore, mpsc},
};

#[derive(Clone)]
pub(crate) struct Executables {
    pub(crate) discovery: crate::discovery::Cache,
    paths: HashMap<String, PathBuf>,
    fake: bool,
}

fn valid(path: &Path) -> bool {
    if !path.is_absolute() || !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        path.metadata().is_ok_and(|m| m.mode() & 0o111 != 0)
    }
    #[cfg(windows)]
    {
        path.extension()
            .and_then(|p| p.to_str())
            .is_some_and(|ext| {
                ["exe", "cmd", "bat"]
                    .iter()
                    .any(|s| ext.eq_ignore_ascii_case(s))
            })
    }
}

impl Executables {
    pub fn load(dir: &Path, fake: bool) -> anyhow::Result<Self> {
        let paths = match fs::read(dir.with_file_name("agent-paths.json")) {
            Ok(data) => serde_json::from_slice(&data)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => HashMap::new(),
            Err(e) => return Err(e.into()),
        };
        Ok(Self {
            paths,
            fake,
            discovery: Default::default(),
        })
    }

    pub fn resolve(&self, id: &str) -> Option<PathBuf> {
        provider::driver(id)?;
        match self.paths.get(id) {
            // Don't silently substitute a different installation for a broken override.
            Some(path) => valid(path).then(|| path.clone()),
            None => crate::executable(id, self.fake),
        }
    }

    pub fn set_path(
        &mut self,
        dir: &Path,
        id: String,
        path: Option<String>,
    ) -> Result<Value, Error> {
        let invalid = || {
            failure(
                "invalid_agent_path",
                "Expected an absolute path to an installed agent executable",
            )
        };
        provider::driver(&id).ok_or_else(invalid)?;
        let mut next = self.paths.clone();
        if let Some(value) = path {
            if value.len() > 4096 || value.contains(char::is_control) || !valid(Path::new(&value)) {
                return Err(invalid());
            }
            next.insert(id, value.into());
        } else {
            next.remove(&id);
        }
        let dest = dir.with_file_name("agent-paths.json");
        let save = || -> anyhow::Result<()> {
            let mut file = tempfile::NamedTempFile::new_in(dest.parent().unwrap())?;
            serde_json::to_writer(&mut file, &next)?;
            file.as_file().sync_all()?;
            file.persist(&dest)?;
            Ok(())
        };
        save().map_err(|_| failure("storage", "Could not save agent paths"))?;
        self.paths = next;
        self.discovery = Default::default();
        Ok(json!({}))
    }

    // Version probes are opt-in and never run as part of provider.list or launch.
    pub fn inspect(&self, out: mpsc::Sender<Vec<u8>>, id: Value) {
        static JOBS: Semaphore = Semaphore::const_new(2);
        let agents = self.clone();
        tokio::spawn(async move {
            let Ok(_permit) = JOBS.try_acquire() else {
                let _ = out
                    .send(response(id, Err(failure("busy", "Agent detection busy"))))
                    .await;
                return;
            };
            let mut jobs = tokio::task::JoinSet::new();
            for driver in provider::DRIVERS {
                let path = agents.resolve(driver.id);
                let custom = agents.paths.get(driver.id).cloned();
                jobs.spawn(async move {
                    let version = match &path {
                        Some(bin) => tokio::time::timeout(Duration::from_secs(4), version(bin))
                            .await
                            .ok()
                            .flatten(),
                        None => None,
                    };
                    (
                        driver.id,
                        json!({"path":path, "custom":custom, "version":version}),
                    )
                });
            }
            let mut result = serde_json::Map::new();
            while let Some(job) = jobs.join_next().await {
                if let Ok((agent, info)) = job {
                    result.insert(agent.into(), info);
                }
            }
            let _ = out.send(response(id, Ok(Value::Object(result)))).await;
        });
    }
}

async fn version(bin: &Path) -> Option<String> {
    let mut cmd = Command::new(bin);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    let mut child = cmd
        .arg("--version")
        .current_dir(std::env::home_dir()?)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut buf = String::new();
    child
        .stdout
        .take()?
        .take(4096)
        .read_to_string(&mut buf)
        .await
        .ok()?;
    if !child.wait().await.ok()?.success() {
        return None;
    }
    buf.split_whitespace()
        .map(|part| part.trim_start_matches('v'))
        .find(|s| {
            s.len() <= 48
                && s.as_bytes().first().is_some_and(u8::is_ascii_digit)
                && s.contains('.')
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
        })
        .map(str::to_owned)
}
