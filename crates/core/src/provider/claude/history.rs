//! Only top-level, UUID-named Claude transcripts are eligible for /resume.
//! Never import API request blobs, sidechains, tool payloads or hidden reasoning.
use super::{Kind, MAX_TEXT, limited};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

pub(super) fn valid_id(s: &str) -> bool {
    s.len() == 36 && uuid::Uuid::try_parse(s).is_ok()
}

fn projects() -> Result<PathBuf> {
    Ok(crate::claude_config::directory()
        .map_err(anyhow::Error::msg)?
        .join("projects"))
}

fn project_dirs(dirs: &HashSet<PathBuf>) -> Result<Vec<PathBuf>> {
    let root = projects()?;
    let mut paths = Vec::new();
    let mut long = Vec::new();
    for dir in dirs {
        let slug = dir
            .to_string_lossy()
            .replace(|c: char| !c.is_ascii_alphanumeric(), "-");
        if slug.len() <= 200 {
            paths.push(root.join(slug));
        } else {
            long.push(slug[..200].to_owned());
        }
    }
    if (dirs.is_empty() || !long.is_empty())
        && let Ok(entries) = fs::read_dir(root)
    {
        for entry in entries.flatten() {
            if dirs.is_empty()
                || long
                    .iter()
                    .any(|s| entry.file_name().to_string_lossy().starts_with(s))
            {
                paths.push(entry.path());
            }
        }
    }
    paths.retain(|path| !path.is_symlink() && path.is_dir());
    paths.sort_unstable();
    paths.dedup();
    Ok(paths)
}

fn message(row: &Value) -> Option<(Kind, String)> {
    if row["isSidechain"] == true || row["isMeta"] == true || row["isCompactSummary"] == true {
        return None;
    }
    let kind = match row["type"].as_str()? {
        "user" => Kind::User,
        "assistant" => Kind::Assistant,
        _ => return None,
    };
    let content = &row["message"]["content"];
    let text = if let Some(s) = content.as_str() {
        s.into()
    } else {
        content
            .as_array()?
            .iter()
            .filter_map(|part| match part["type"].as_str()? {
                "text" => part["text"].as_str(),
                "image" => Some("[图片]"),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    (!text.trim().is_empty()).then(|| (kind, limited(&text, MAX_TEXT)))
}

fn describe(path: &Path, modified: u64, dirs: &HashSet<PathBuf>) -> Option<Value> {
    let id = path.file_stem()?.to_str()?;
    let mut file = helmr_protocol::open_input(path).ok()?;
    let mut cwd = None;
    let mut preview = None;
    let mut title = None;
    // An explicit /rename is often near the end of a long session.
    for offset in [0, file.metadata().ok()?.len().saturating_sub(64 * 1024)] {
        if offset != 0 {
            file.seek(SeekFrom::Start(offset)).ok()?;
        } else if cwd.is_some() {
            break;
        }
        for line in BufReader::new((&mut file).take(256 * 1024))
            .lines()
            .map_while(Result::ok)
        {
            let Ok(row) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if row["isSidechain"] == true || row["sessionId"].as_str().is_some_and(|s| s != id) {
                continue;
            }
            if row["type"] == "custom-title" {
                title = row["customTitle"].as_str().map(str::to_owned);
            } else if row["type"] == "user" || row["type"] == "assistant" {
                if cwd.is_none() {
                    cwd = row["cwd"].as_str().map(str::to_owned);
                }
                if preview.is_none()
                    && let Some((Kind::User, text)) = message(&row)
                {
                    preview = Some(limited(&text, 512));
                }
            }
        }
    }
    let cwd = cwd?;
    if !dirs.is_empty() && !dirs.contains(Path::new(&cwd)) {
        return None;
    }
    Some(json!({"id":id,"cwd":cwd,"updated":modified,"title":title,"preview":preview}))
}

pub(in crate::provider) fn sessions(
    dirs: &HashSet<PathBuf>,
    cursor: Option<&str>,
) -> Result<(Vec<Value>, Value)> {
    let mut files = Vec::new();
    for dir in project_dirs(dirs)? {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "jsonl")
                || !path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(valid_id)
                || !entry.file_type().is_ok_and(|ty| ty.is_file())
            {
                continue;
            }
            if let Ok(time) = entry.metadata().and_then(|m| m.modified()) {
                files.push((
                    time.duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64,
                    path,
                ));
            }
        }
    }
    files.sort_unstable_by(|a, b| b.cmp(a));
    let start = cursor
        .map(str::parse::<usize>)
        .transpose()?
        .unwrap_or(0)
        .min(files.len());
    let end = (start + 100).min(files.len());
    let rows = files[start..end]
        .iter()
        .filter_map(|(time, path)| describe(path, *time, dirs))
        .collect();
    Ok((rows, json!((end < files.len()).then(|| end.to_string()))))
}

pub(in crate::provider) async fn transcript(
    cwd: &str,
    reference: &str,
) -> Result<Vec<(Kind, String)>> {
    ensure!(valid_id(reference), "Claude Code 会话 ID 无效");
    let cwd = PathBuf::from(cwd);
    let reference = reference.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut dirs = HashSet::from([cwd.clone()]);
        if let Ok(path) = cwd.canonicalize() {
            dirs.insert(path);
        }
        let path = project_dirs(&dirs)?
            .into_iter()
            .map(|dir| dir.join(format!("{reference}.jsonl")))
            .find(|p| !p.is_symlink() && p.is_file())
            .context("Claude Code 原会话文件已不可用")?;
        let file = helmr_protocol::open_input(&path)?;
        ensure!(file.metadata()?.is_file(), "Claude Code 会话文件无效");
        let mut reader = BufReader::new(file);
        let mut messages = Vec::new();
        let mut line = Vec::new();
        let mut total = 0;
        let mut matched = false;
        loop {
            line.clear();
            let n = reader
                .by_ref()
                .take(28 * 1024 * 1024)
                .read_until(b'\n', &mut line)?;
            if n == 0 {
                break;
            }
            ensure!(n < 28 * 1024 * 1024, "Claude Code 会话记录过大");
            let Ok(row) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            if row["sessionId"].as_str().is_some_and(|s| s != reference) {
                continue;
            }
            let Some((kind, text)) = message(&row) else {
                continue;
            };
            matched |= row["cwd"]
                .as_str()
                .is_some_and(|s| dirs.contains(Path::new(s)));
            total += text.len();
            ensure!(
                total <= 32 * 1024 * 1024 && messages.len() < 100_000,
                "Claude Code 历史对话过长"
            );
            messages.push((kind, text));
        }
        ensure!(matched, "无法读取此项目的 Claude Code 对话");
        Ok(messages)
    })
    .await?
}
