//! One cache per engine. Only normalized display data crosses the probe boundary.
//! Concurrent callers share a probe. Refresh detaches in-flight cells too.
use crate::{agents::Executables, failure, provider, response};
use helmr_protocol::{AgentCommand, MAX_FRAME, ModelOption};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::{OnceCell, Semaphore, mpsc};

#[derive(PartialEq)]
enum Query {
    Models(Option<String>),
    Commands(Option<String>),
}

#[derive(PartialEq)]
struct Key {
    agent: String,
    cwd: String,
    path: PathBuf,
    modified: Option<SystemTime>,
    query: Query,
}

enum Listing {
    Models(Vec<ModelOption>),
    Commands(Vec<AgentCommand>),
}

type Slot = Arc<OnceCell<Listing>>;

#[derive(Clone, Default)]
pub(crate) struct Cache(Arc<Mutex<VecDeque<(Key, Instant, Slot)>>>);

impl Cache {
    fn slot(&self, key: Key, refresh: bool) -> Slot {
        let mut entries = self.0.lock().unwrap();
        if refresh {
            entries.retain(|(k, _, _)| k.agent != key.agent || k.cwd != key.cwd);
        }
        entries.retain(|(k, time, _)| k != &key || time.elapsed() < Duration::from_secs(60));
        if let Some((_, _, slot)) = entries.iter().find(|(k, _, _)| k == &key) {
            return slot.clone();
        }
        if entries.len() >= 48 {
            entries.pop_front();
        }
        let slot = Slot::default();
        entries.push_back((key, Instant::now(), slot.clone()));
        slot
    }
}

impl Executables {
    // A picker can remain open beyond the refresh interval. Reapply local restrictions
    // on every use, then have the actual agent confirm the selection before prompting.
    pub fn known(&self, agent: &str, cwd: Option<&str>, model: Option<&str>) -> Vec<ModelOption> {
        let Some(mut wanted) = self.key(agent, cwd, Query::Models(model.map(str::to_owned))) else {
            return Vec::new();
        };
        let entries = self.discovery.0.lock().unwrap();
        let lookup = |query: &Key| {
            entries.iter().rev().find_map(|(key, _, slot)| {
                if key == query
                    && let Some(Listing::Models(rows)) = slot.get()
                {
                    return Some(rows.clone());
                }
                None
            })
        };
        if model.is_some()
            && let Some(rows) = lookup(&wanted)
        {
            return rows;
        }
        wanted.query = Query::Models(None);
        lookup(&wanted).unwrap_or_default()
    }

    fn key(&self, agent: &str, cwd: Option<&str>, query: Query) -> Option<Key> {
        let path = self.resolve(agent)?;
        Some(Key {
            agent: agent.into(),
            cwd: cwd.unwrap_or_default().into(),
            modified: path.metadata().ok().and_then(|m| m.modified().ok()),
            path,
            query,
        })
    }

    pub async fn commands(
        &self,
        agent: &str,
        cwd: &str,
        profile: Option<&str>,
    ) -> anyhow::Result<Vec<AgentCommand>> {
        let key = self
            .key(
                agent,
                Some(cwd),
                Query::Commands(profile.map(str::to_owned)),
            )
            .ok_or_else(|| anyhow::anyhow!("智能体不可用"))?;
        let path = key.path.clone();
        let slot = self.discovery.slot(key, false);
        let listing = slot
            .get_or_try_init(|| async {
                let driver = provider::driver(agent).unwrap();
                let commands = driver.commands(path, Path::new(cwd), profile).await?;
                anyhow::ensure!(commands.len() <= 2048, "命令列表过长");
                Ok::<_, anyhow::Error>(Listing::Commands(commands))
            })
            .await?;
        let Listing::Commands(commands) = listing else {
            unreachable!()
        };
        Ok(commands.clone())
    }

    pub fn discover(
        &self,
        command: helmr_protocol::Command,
        steer: bool,
        out: mpsc::Sender<Vec<u8>>,
        id: Value,
    ) {
        static JOBS: Semaphore = Semaphore::const_new(3);
        let helmr_protocol::Command::Models {
            provider: agent,
            cwd,
            model,
            refresh,
        } = command
        else {
            unreachable!()
        };
        let cache = self.discovery.clone();
        let key = self.key(&agent, cwd.as_deref(), Query::Models(model.clone()));
        tokio::spawn(async move {
            let result = async {
                let Some(key) = key else {
                    return Err(failure("unsupported_capability", "智能体不可用"));
                };
                if cwd
                    .as_deref()
                    .is_some_and(|dir| dir.len() > 4096 || !Path::new(dir).is_absolute())
                {
                    return Err(failure("invalid_params", "请指定绝对路径"));
                }
                if model
                    .as_deref()
                    .is_some_and(|m| agent != "antigravity" || !crate::models::valid_id(m))
                {
                    return Err(failure("invalid_params", "不支持所选模型"));
                }
                let driver = provider::driver(&agent).unwrap();
                let path = key.path.clone();
                let slot = cache.slot(key, refresh);
                let live = tokio::time::timeout(
                    Duration::from_secs(if agent == "pi" { 3 } else { 15 }),
                    slot.get_or_try_init(|| async {
                        if agent == "codex" && !crate::codex_config::can_probe(cwd.as_deref()) {
                            return Ok(Listing::Models(Vec::new()));
                        }
                        let _permit = JOBS.acquire().await?;
                        let dir = tempfile::tempdir()?;
                        let models = driver.probe(path, dir.path(), model.as_deref()).await?;
                        anyhow::ensure!(!models.is_empty() && models.len() <= 512, "模型列表无效");
                        Ok::<_, anyhow::Error>(Listing::Models(models))
                    }),
                )
                .await;
                let rows = match live {
                    Ok(Ok(Listing::Models(rows))) => rows.as_slice(),
                    _ if agent != "antigravity" => &[],
                    Err(_) => return Err(failure("timeout", "读取模型超时，请检查智能体登录状态")),
                    _ => {
                        return Err(failure(
                            "models_unavailable",
                            "无法读取 Antigravity 模型，请检查 agy 登录状态和模型选择",
                        ));
                    }
                };
                let mut models = (driver.catalog)(cwd.as_deref(), rows)
                    .map_err(|e| failure("models_unavailable", e))?;
                for m in &mut models {
                    if let Some(caps) = &mut m.controls.capabilities {
                        caps.steer &= steer;
                    }
                }
                Ok(json!({"models":models, "live":!rows.is_empty()}))
            }
            .await;
            let mut bytes = response(id.clone(), result);
            if bytes.len() > MAX_FRAME {
                bytes = response(id, Err(failure("oversize", "模型列表过大")));
            }
            let _ = out.send(bytes).await;
        });
    }
}
