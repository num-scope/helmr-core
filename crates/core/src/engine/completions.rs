use super::*;
use helmr_protocol::{AgentCommand, CompletionSource, Completions};
use std::{
    collections::BinaryHeap,
    path::Path,
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

// Don't block the session engine on a large checkout or an agent starting up.
static JOBS: Semaphore = Semaphore::const_new(4);

impl Engine {
    pub(super) fn complete(
        &self,
        out: mpsc::Sender<Vec<u8>>,
        id: Value,
        cwd: String,
        source: CompletionSource,
    ) {
        let advertised = match &source {
            CompletionSource::Agent {
                session: Some(key),
                provider,
                ..
            } if self.sessions.get(key).is_some_and(|j| {
                j.info.summary.provider == *provider && j.info.summary.cwd == cwd
            }) =>
            {
                self.runtimes
                    .get(key)
                    .map(|r| r.available.clone())
                    .unwrap_or_default()
            }
            _ => Vec::new(),
        };
        tokio::spawn(async move {
            let result = match JOBS.try_acquire() {
                Ok(_permit) => load(cwd, source, advertised).await,
                Err(_) => Err(failure("busy", "正在加载其他候选项，请稍后重试")),
            };
            let mut bytes = response(id.clone(), result);
            if bytes.len() > MAX_FRAME {
                bytes = response(id, Err(failure("oversize", "候选列表过大")));
            }
            let _ = out.send(bytes).await;
        });
    }
}

async fn load(cwd: String, source: CompletionSource, mut advertised: Vec<AgentCommand>) -> Reply {
    if !Path::new(&cwd).is_absolute() || !Path::new(&cwd).is_dir() {
        return Err(invalid("项目目录不可用"));
    }
    let result = match source {
        CompletionSource::Files { query } => {
            if query.len() > 4096 {
                return Err(invalid("路径过长"));
            }
            tokio::task::spawn_blocking(move || files(&cwd, &query))
                .await
                .map_err(|_| failure("search_failed", "无法搜索项目文件"))?
        }
        CompletionSource::Agent {
            provider: agent,
            profile,
            ..
        } => {
            let driver = provider::driver(&agent).ok_or_else(unsupported)?;
            let path = crate::executable(&agent, false).ok_or_else(unsupported)?;
            let result = tokio::time::timeout(
                Duration::from_secs(8),
                driver.commands(path, Path::new(&cwd), profile.as_deref()),
            )
            .await;
            let discovered = result
                .map_err(|_| failure("timeout", "读取智能体命令超时"))?
                .map_err(|_| failure("unavailable", "无法读取智能体命令和技能"));
            if advertised.is_empty() {
                Completions::Commands(discovered?)
            } else {
                let mut commands = discovered.unwrap_or_default();
                commands.append(&mut advertised);
                commands.sort_by(|a, b| a.invocation.cmp(&b.invocation));
                commands.dedup_by(|a, b| a.invocation == b.invocation);
                commands.sort_by_key(|c| c.skill);
                Completions::Commands(commands)
            }
        }
    };
    Ok(json!(result))
}

fn files(cwd: &str, query: &str) -> Completions {
    const LIMIT: usize = 60;
    let query = query.trim_start_matches("./").to_lowercase();
    let mut matches = BinaryHeap::new();
    let mut truncated = false;
    let start = Instant::now();
    let walk = ignore::WalkBuilder::new(cwd)
        .require_git(false)
        .hidden(false)
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            if e.depth() == 0 {
                return true;
            }
            if e.file_type().is_some_and(|ty| ty.is_dir()) {
                return !name.starts_with('.')
                    && !matches!(name.as_ref(), "node_modules" | "target");
            }
            !matches!(name.as_ref(), ".git" | ".DS_Store")
        })
        .build();
    for (i, entry) in walk.enumerate() {
        if i >= 100_000 || start.elapsed() > Duration::from_secs(2) {
            truncated = true;
            break;
        }
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|ty| ty.is_file()) {
            continue;
        }
        let Some(path) = entry.path().strip_prefix(cwd).ok().and_then(Path::to_str) else {
            continue;
        };
        if path.contains(char::is_control) || path.len() > 4096 {
            continue;
        }
        let folded = path.to_lowercase();
        if !folded.contains(&query) {
            continue;
        }
        let name = folded.rsplit('/').next().unwrap();
        let rank = (
            !name.starts_with(&query),
            !name.contains(&query),
            !folded.starts_with(&query),
            path.len(),
        );
        matches.push((rank, path.to_string()));
        if matches.len() > LIMIT {
            matches.pop();
            truncated = true;
        }
    }
    let paths = matches
        .into_sorted_vec()
        .into_iter()
        .map(|(_, path)| path)
        .collect();
    Completions::Files { paths, truncated }
}
