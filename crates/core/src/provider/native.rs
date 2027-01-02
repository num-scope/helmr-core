//! Discover native conversations by checkout. Opening one requires a handle issued by the daemon.
use super::{AppServer, acp, claude, limited, pi};
use anyhow::{Context, Result, bail, ensure};
use helmr_protocol::{Command, Kind, MAX_TEXT};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::sync::Semaphore;

static SLOTS: Semaphore = Semaphore::const_new(4);

#[derive(Clone)]
pub(crate) struct Origin {
    pub provider: String,
    pub reference: String,
    pub cwd: String,
    pub title: String,
}

#[derive(Default, Clone)]
pub(crate) struct History(Arc<Mutex<VecDeque<(String, Origin)>>>);

impl History {
    pub fn lookup(&self, key: &str) -> Option<Origin> {
        self.0
            .lock()
            .ok()?
            .iter()
            .rev()
            .find(|(h, _)| h == key)
            .map(|(_, row)| row.clone())
    }

    pub async fn read(&self, cmd: Command, agents: &crate::agents::Executables) -> Result<Value> {
        let _permit = SLOTS.acquire().await?;
        let home = std::env::home_dir().context("无法获取用户目录")?;
        if let Command::Preview { handle } = cmd {
            let row = self
                .lookup(&handle)
                .context("列表已过期，请重新打开 /resume")?;
            if row.provider == "claude" {
                return Ok(preview(claude::transcript(&row.cwd, &row.reference).await?));
            }
            ensure!(row.provider == "codex", "该智能体不提供独立预览");
            let path = agents.resolve("codex").context("找不到 Codex")?;
            let mut server = AppServer::start(path, &home, None).await?;
            let mut page = server
                .request(
                    2,
                    "thread/turns/list",
                    json!({
                        "threadId": row.reference, "limit": 3, "sortDirection": "desc",
                        "itemsView": "full", "deferImages": true
                    }),
                )
                .await?;
            let turns = page["data"].as_array_mut().context("无法预览对话")?;
            turns.reverse();
            return Ok(preview(codex_messages(turns)));
        }
        let Command::Threads {
            provider,
            folders,
            cursor,
            ..
        } = cmd
        else {
            bail!("无效请求")
        };
        ensure!(
            folders.len() <= 512 && cursor.as_ref().is_none_or(|s| s.len() <= 4096),
            "无效参数"
        );
        let all = folders.is_empty();
        let filter = (folders.len() == 1).then(|| folders[0].clone());
        let mut paths = HashMap::new();
        for folder in folders {
            let path = PathBuf::from(&folder);
            if path.is_absolute() && folder.len() <= 4096 && path.is_dir() {
                if let Ok(canonical) = path.canonicalize() {
                    paths.entry(canonical).or_insert_with(|| folder.clone());
                }
                paths.insert(path, folder);
            }
        }
        ensure!(all || !paths.is_empty(), "项目目录不可用");
        let path = agents.resolve(&provider).context("找不到智能体")?;
        // Start discovery outside project trees so listing never runs a project's startup hooks.
        let (rows, next) = match provider.as_str() {
            "codex" => {
                let mut server = AppServer::start(path, &home, None).await?;
                let dirs = paths.keys().collect::<Vec<_>>();
                let mut page = server
                    .request(
                        2,
                        "thread/list",
                        json!({
                            "cwd": (!all).then_some(dirs), "cursor": cursor, "limit": 100,
                            "sortKey": "updated_at", "archived": false, "modelProviders": []
                        }),
                    )
                    .await?;
                let data = page["data"]
                    .as_array_mut()
                    .context("Codex 未返回对话列表")?;
                for row in data.iter_mut() {
                    row["title"] = row["name"].take();
                    row["updated"] =
                        json!(row["updatedAt"].as_u64().unwrap_or(0).saturating_mul(1000));
                }
                (std::mem::take(data), page["nextCursor"].take())
            }
            "claude" | "pi" => {
                let dirs = paths.keys().cloned().collect::<HashSet<_>>();
                let sessions = if provider == "claude" {
                    claude::sessions
                } else {
                    pi::sessions
                };
                tokio::task::spawn_blocking(move || sessions(&dirs, cursor.as_deref())).await??
            }
            "grok" | "antigravity" => {
                acp::sessions(&provider, path, &home, filter.as_deref(), cursor).await?
            }
            _ => bail!("该智能体没有可恢复的历史记录"),
        };

        let mut items = Vec::new();
        let mut store = self
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("读取历史记录失败"))?;
        for row in rows.iter().take(256) {
            let Some(reference) = row["id"].as_str().or_else(|| row["sessionId"].as_str()) else {
                continue;
            };
            let Some(dir) = row["cwd"]
                .as_str()
                .filter(|d| d.len() <= 4096 && Path::new(d).is_absolute())
            else {
                continue;
            };
            let Some(folder) = paths
                .get(Path::new(dir))
                .map(String::as_str)
                .or(all.then_some(dir))
            else {
                continue;
            };
            if reference.is_empty() || reference.len() > 4096 {
                continue;
            }
            let preview = row["preview"].as_str().unwrap_or_default();
            let title = row["title"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(preview);
            let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
            let title = if title.is_empty() {
                "未命名对话".into()
            } else {
                title.chars().take(120).collect()
            };
            if store.len() >= 4096 {
                store.pop_front();
            }
            let handle = crate::id();
            let id = if provider == "pi" {
                Path::new(reference)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
            } else {
                reference
            };
            items.push(json!({
                "handle": handle, "title": title, "cwd": folder, "id": id,
                "preview": preview.chars().take(350).collect::<String>(),
                "updated_at": row["updated"].as_u64().unwrap_or(0)
            }));
            store.push_back((
                handle,
                Origin {
                    provider: provider.clone(),
                    reference: reference.into(),
                    cwd: folder.into(),
                    title,
                },
            ));
        }
        Ok(json!({"items":items,"cursor":next}))
    }
}
fn preview(mut messages: Vec<(Kind, String)>) -> Value {
    messages.drain(..messages.len().saturating_sub(8));
    for (_, text) in &mut messages {
        *text = limited(text, 4096);
    }
    json!({"messages":messages})
}

// Never render private reasoning, tool payloads or base64 attachments as chat messages.
pub(super) fn codex_messages(turns: &[Value]) -> Vec<(Kind, String)> {
    let mut messages = Vec::new();
    for item in turns
        .iter()
        .filter_map(|turn| turn["items"].as_array())
        .flatten()
    {
        let (kind, text) = match item["type"].as_str() {
            Some("userMessage") => {
                let blocks = item["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|b| match b["type"].as_str() {
                        Some("text") => b["text"].as_str(),
                        Some("image" | "localImage") => Some("[图片]"),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                (Kind::User, blocks.join("\n"))
            }
            Some("agentMessage") => {
                let questions = super::items::message_questions(item);
                // Imported transcripts have no phase metadata to fold progress into steps.
                if item["phase"] == "commentary"
                    && item["delivery"] != "async"
                    && questions.is_empty()
                {
                    continue;
                }
                let mut lines = vec![item["text"].as_str().unwrap_or_default().to_owned()];
                for q in questions {
                    lines.push(q["question"].as_str().unwrap().to_owned());
                    for option in q["options"].as_array().into_iter().flatten() {
                        lines.push(format!("- {}", option["label"].as_str().unwrap()));
                    }
                }
                (Kind::Assistant, lines.join("\n").trim().to_owned())
            }
            _ => continue,
        };
        if !text.trim().is_empty() {
            messages.push((kind, limited(&text, MAX_TEXT)));
        }
    }
    messages
}

#[test]
fn codex_history_skips_progress_but_keeps_replies_and_questions() {
    let turn = json!({"items": [
        {"type":"userMessage","content":[{"type":"text","text":"Review"}]},
        {"type":"agentMessage","phase":"commentary","text":"Checking files"},
        {"type":"commandExecution","command":"ls"},
        {"type":"agentMessage","phase":"commentary","text":"Reading results","questions":[]},
        {"type":"agentMessage","phase":"commentary","delivery":"async","text":"One update"},
        {"type":"agentMessage","phase":"commentary","questions":[{"title":"Proceed?","options":["Yes"]}]},
        {"type":"agentMessage","phase":"final_answer","text":"Done"},
        {"type":"agentMessage","text":"Legacy reply"}
    ]});
    assert_eq!(
        codex_messages(&[turn]),
        vec![
            (Kind::User, "Review".into()),
            (Kind::Assistant, "One update".into()),
            (Kind::Assistant, "Proceed?\n- Yes".into()),
            (Kind::Assistant, "Done".into()),
            (Kind::Assistant, "Legacy reply".into()),
        ]
    );
}
