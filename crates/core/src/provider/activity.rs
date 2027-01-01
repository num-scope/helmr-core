//! Provider-neutral activity metadata. Keep readable text for older clients.
use super::{Kind, MAX_TEXT, Output, Sink, State, limited};
use anyhow::Result;
use serde_json::{Value, json};
use std::time::Duration;

// Private thought events only contribute timing information.
#[derive(Default)]
pub(super) struct Progress(Option<(String, std::time::Instant)>);

impl Progress {
    pub async fn start(&mut self, sink: &Sink) -> Result<()> {
        if self.0.is_none() {
            let id = crate::id();
            self.0 = Some((id.clone(), std::time::Instant::now()));
            sink.emit(Output::Item(
                id,
                Kind::Progress,
                State::Streaming,
                String::new(),
                json!({"title":"正在思考","activity":"thinking"}),
            ))
            .await?;
        }
        Ok(())
    }

    pub async fn finish(&mut self, sink: &Sink) -> Result<()> {
        if let Some((id, start)) = self.0.take() {
            sink.emit(Output::Item(id, Kind::Progress, State::Done, String::new(),
                json!({"title":"已思考","activity":"thinking","duration_ms":start.elapsed().as_millis() as u64}))).await?;
        }
        Ok(())
    }
}

pub(super) fn plan(key: String, entries: &Value, explanation: &str) -> Output {
    let mut text = limited(explanation, 1024);
    let mut steps = vec![];
    for entry in entries.as_array().into_iter().flatten().take(64) {
        let Some(label) = entry["step"].as_str().or_else(|| entry["content"].as_str()) else {
            continue;
        };
        let label = limited(label, 768);
        let (status, mark) = match entry["status"].as_str() {
            Some("completed") => ("completed", "[x]"),
            Some("inProgress" | "in_progress") => ("inProgress", "[ ] **进行中**"),
            _ => ("pending", "[ ]"),
        };
        text.push_str(&format!("\n- {mark} {label}"));
        steps.push(json!({"step":label,"status":status}));
    }
    Output::Item(
        key,
        Kind::Plan,
        State::Streaming,
        text.trim().into(),
        json!({"title":"执行计划","plan":steps,"explanation":limited(explanation,1024)}),
    )
}

pub(super) fn visible(message: &Value) -> String {
    let content = &message["content"];
    if let Some(text) = content.as_str() {
        return text.into();
    }
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("")
}

pub(super) fn arguments(value: &Value) -> String {
    if value.is_null() {
        return String::new();
    }
    let text = serde_json::to_string_pretty(value).unwrap_or_default();
    limited(&text, MAX_TEXT)
}

// Keep image payloads out of tool text. No arbitrary URLs or paths are fetched by Core.
pub(super) fn images(parts: &Value, meta: &mut Value) {
    let mut remaining = 192 * 1024;
    let mut attachments = Vec::new();
    for part in parts.as_array().into_iter().flatten() {
        let image = if part["type"] == "content" {
            &part["content"]
        } else {
            part
        };
        if !matches!(
            image["type"].as_str(),
            Some("image" | "inputImage" | "image_url")
        ) {
            continue;
        }
        let url = image["imageUrl"]
            .as_str()
            .or_else(|| image["image_url"]["url"].as_str())
            .or_else(|| image["url"].as_str())
            .unwrap_or_default();
        let data = image["data"]
            .as_str()
            .or_else(|| image["source"]["data"].as_str())
            .or_else(|| {
                url.strip_prefix("data:image/")?
                    .split_once(";base64,")
                    .map(|(_, data)| data)
            });
        if attachments.len() >= helmr_protocol::MAX_ATTACHMENTS {
            meta["images_omitted"] = json!(true);
            break;
        }
        if let Some(data) = data.filter(|s| !s.is_empty() && s.len() <= remaining && s.is_ascii()) {
            remaining -= data.len();
            attachments.push(json!({"type":"image","data":data}));
        } else if url.len() < 4096 && (url.starts_with("https://") || url.starts_with("http://")) {
            attachments.push(json!({"type":"image","path":url}));
        } else {
            meta["images_omitted"] = json!(true);
        }
    }
    if !attachments.is_empty() {
        meta["attachments"] = Value::Array(attachments);
    }
}

#[derive(Default)]
pub(super) struct Changes {
    text: String,
    files: Vec<Value>,
    omitted: bool,
}

impl Changes {
    pub fn from_acp(parts: &Value) -> Option<Self> {
        let mut changes = Self::default();
        for edit in parts.as_array()?.iter().filter(|v| v["type"] == "diff") {
            if let (Some(path), Some(new)) = (edit["path"].as_str(), edit["newText"].as_str()) {
                let old = edit["oldText"].as_str();
                let kind = if old.is_some() { "update" } else { "add" };
                changes.edit(path, kind, old.unwrap_or_default(), new);
            }
        }
        (!changes.files.is_empty()).then_some(changes)
    }

    pub fn push(&mut self, path: &str, kind: &str, moved: Option<&str>, diff: &str) {
        if self.text.len() >= MAX_TEXT || self.files.len() >= 64 || path.is_empty() {
            self.omitted = true;
            return;
        }
        let path = limited(path, 1024);
        if self.text.len() + path.len() + 5 > MAX_TEXT {
            self.omitted = true;
            return;
        }
        self.text.push_str(&format!("--- {path}\n"));
        let start = self.text.len();
        let room = MAX_TEXT - start;
        let mut end = diff.len().min(room);
        if end < diff.len() {
            self.omitted = true;
            while !diff.is_char_boundary(end) {
                end -= 1;
            }
            end = diff[..end].rfind('\n').unwrap_or(end);
        }
        self.text.push_str(&diff[..end]);
        self.files.push(
            json!({"path":path, "kind":kind, "move_to":moved.map(|s| limited(s,1024)),
            "start":start, "end":self.text.len()}),
        );
        if self.text.len() < MAX_TEXT && !self.text.ends_with('\n') {
            self.text.push('\n');
        }
    }

    pub fn edit(&mut self, path: &str, kind: &str, old: &str, new: &str) {
        if self.files.len() >= 64 {
            self.omitted = true;
            return;
        }
        if self.text.len() >= MAX_TEXT || old.len() + new.len() > 4 * MAX_TEXT {
            self.omitted = true;
            self.push(path, kind, None, "");
            return;
        }
        let diff = similar::TextDiff::configure()
            .timeout(Duration::from_millis(40))
            .diff_lines(old, new);
        self.push(path, kind, None, &diff.unified_diff().to_string());
    }

    pub fn output(self, key: String, state: State) -> Output {
        let title = match self.files.as_slice() {
            [file] => format!("编辑 {}", file["path"].as_str().unwrap_or_default()),
            [] => "文件变更".into(),
            files => format!("编辑 {} 个文件", files.len()),
        };
        let meta = json!({"title":title,"changes":self.files,"truncated":self.omitted});
        Output::Item(key, Kind::Diff, state, self.text, meta)
    }
}
