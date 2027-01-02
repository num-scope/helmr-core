use super::*;
use helmr_protocol::{AgentCommand, CompletionSource, Completions};
use nucleo_matcher::{
    Config, Matcher, Utf32Str,
    pattern::{Atom, AtomKind, CaseMatching, Normalization},
};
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
        let (advertised, complete) = match &source {
            CompletionSource::Agent {
                session: Some(key),
                provider,
                ..
            } if self.sessions.get(key).is_some_and(|j| {
                j.info.summary.provider == *provider && j.info.summary.cwd == cwd
            }) =>
            {
                let commands = self
                    .runtimes
                    .get(key)
                    .map(|r| r.available.clone())
                    .unwrap_or_default();
                // Claude advertises its complete menu at startup. A second process could
                // offer commands disabled by this session's read-only tool policy.
                let complete = provider == "claude"
                    && (!commands.is_empty()
                        || self.sessions[key]
                            .info
                            .summary
                            .settings
                            .permission_mode
                            .as_deref()
                            == Some("read-only"));
                (commands, complete)
            }
            _ => (Vec::new(), false),
        };
        let agents = self.agents.clone();
        tokio::spawn(async move {
            let result = if complete {
                Ok(json!(Completions::Commands(advertised)))
            } else {
                match JOBS.try_acquire() {
                    Ok(_permit) => load(cwd, source, advertised, &agents).await,
                    Err(_) => Err(failure("busy", "正在加载其他候选项，请稍后重试")),
                }
            };
            let mut bytes = response(id.clone(), result);
            if bytes.len() > MAX_FRAME {
                bytes = response(id, Err(failure("oversize", "候选列表过大")));
            }
            let _ = out.send(bytes).await;
        });
    }
}

async fn load(
    cwd: String,
    source: CompletionSource,
    mut advertised: Vec<AgentCommand>,
    agents: &crate::agents::Executables,
) -> Reply {
    if !Path::new(&cwd).is_absolute() || !Path::new(&cwd).is_dir() {
        return Err(invalid("项目目录不可用"));
    }
    let result = match source {
        CompletionSource::Files { query, index } => {
            if query.len() > 4096 {
                return Err(invalid("路径过长"));
            }
            tokio::task::spawn_blocking(move || files(&cwd, &query, index))
                .await
                .map_err(|_| failure("search_failed", "无法搜索项目文件"))?
        }
        CompletionSource::Agent {
            provider: agent,
            profile,
            extended,
            ..
        } => {
            let mut commands = if agent == "antigravity" && !advertised.is_empty() {
                // The running session is authoritative for its current ACP menu.
                advertised
            } else {
                agents.resolve(&agent).ok_or_else(unsupported)?;
                let result = tokio::time::timeout(
                    Duration::from_secs(8),
                    agents.commands(&agent, &cwd, profile.as_deref()),
                )
                .await;
                let discovered = result
                    .map_err(|_| failure("timeout", "读取智能体命令超时"))?
                    .map_err(|_| failure("unavailable", "无法读取智能体命令和技能"));
                if advertised.is_empty() {
                    discovered?
                } else {
                    let mut commands = discovered.unwrap_or_default();
                    commands.append(&mut advertised);
                    commands.sort_by(|a, b| a.invocation.cmp(&b.invocation));
                    commands.dedup_by(|a, b| a.invocation == b.invocation);
                    commands
                }
            };
            if agent == "antigravity" {
                commands = tokio::task::spawn_blocking(move || {
                    provider::antigravity::classify(&cwd, commands)
                })
                .await
                .map_err(|_| failure("unavailable", "无法读取 Antigravity 技能"))?;
            }
            if agent == "codex" && !extended {
                commands.retain(|c| c.skill || c.invocation == "/review");
            }
            commands.sort_by_key(|c| c.skill);
            Completions::Commands(commands)
        }
    };
    Ok(json!(result))
}

fn files(cwd: &str, query: &str, index: bool) -> Completions {
    let query = query.trim_start_matches("./");
    let listing = index && query.is_empty();
    let limit = if listing { 8192 } else { 60 };
    let mut bytes = 0;
    let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
    let pattern = Atom::new(
        query,
        CaseMatching::Ignore,
        Normalization::Smart,
        AtomKind::Fuzzy,
        false,
    );
    let mut buf = Vec::new();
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
        let Some(ty) = entry.file_type() else {
            continue;
        };
        if entry.depth() == 0 || !(ty.is_file() || index && ty.is_dir()) {
            continue;
        }
        let Some(path) = entry.path().strip_prefix(cwd).ok().and_then(Path::to_str) else {
            continue;
        };
        if path.contains(char::is_control) || path.len() > 4096 {
            continue;
        }
        let mut path = if cfg!(windows) {
            path.replace('\\', "/")
        } else {
            path.to_owned()
        };
        if ty.is_dir() {
            path.push('/');
        }
        if listing {
            bytes += path.len();
            if bytes > 512 * 1024 || matches.len() == limit {
                truncated = true;
                break;
            }
        }
        let score = if query.is_empty() {
            0
        } else if let Some(score) = pattern.score(Utf32Str::new(&path, &mut buf), &mut matcher) {
            score
        } else {
            continue;
        };
        let rank = (
            std::cmp::Reverse(score),
            path.trim_end_matches('/').matches('/').count(),
            !ty.is_dir(),
            path.len(),
        );
        matches.push((rank, path));
        if matches.len() > limit {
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
