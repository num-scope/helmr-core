use super::{Kind, MAX_TEXT, Output, Sink, State, limited};
use anyhow::{Context, Result};
use serde_json::{Value, json};

fn field(item: &Value, key: &str) -> String {
    limited(item[key].as_str().unwrap_or_default(), 1024)
}

fn command_title(item: &Value) -> String {
    let action = &item["commandActions"][0];
    match action["type"].as_str() {
        Some("read") => format!("读取 {}", field(action, "name")),
        Some("search") => format!("搜索 {}", field(action, "query")),
        Some("listFiles") => format!("查看目录 {}", field(action, "path")),
        _ => format!("运行 {}", field(item, "command")),
    }
}

pub(super) async fn map_item(sink: &Sink, method: &str, p: &Value, turn: &str) -> Result<()> {
    if method == "turn/plan/updated" {
        let mut text = field(p, "explanation");
        for step in p["plan"].as_array().into_iter().flatten().take(64) {
            let mark = match step["status"].as_str() {
                Some("completed") => "[x]",
                Some("inProgress") => "[ ] **进行中**",
                _ => "[ ]",
            };
            text.push_str(&format!("\n- {mark} {}", field(step, "step")));
        }
        return sink
            .emit(Output::Item(
                format!("{turn}/@plan"),
                Kind::Plan,
                State::Streaming,
                text.trim().into(),
                json!({"title":"执行计划"}),
            ))
            .await;
    }
    let delta_kind = match method {
        "item/agentMessage/delta" => Some(Kind::Assistant),
        "item/reasoning/summaryTextDelta" | "item/reasoning/summaryPartAdded" => {
            Some(Kind::Progress)
        }
        "item/plan/delta" => Some(Kind::Plan),
        "item/commandExecution/outputDelta" => Some(Kind::ToolResult),
        _ => None,
    };
    if let Some(kind) = delta_kind {
        let Some(id) = p["itemId"].as_str() else {
            return Ok(());
        };
        let mut key = format!("{turn}/{id}");
        if kind == Kind::ToolResult {
            key.push_str("/result");
        }
        let text = if method == "item/reasoning/summaryPartAdded"
            && p["summaryIndex"].as_u64().unwrap_or(0) > 0
        {
            "\n\n"
        } else {
            p["delta"].as_str().unwrap_or_default()
        };
        if !text.is_empty() {
            sink.emit(Output::Delta(key, kind, text.into())).await?;
        }
        return Ok(());
    }
    if !matches!(method, "item/started" | "item/completed") {
        return Ok(());
    }
    let item = &p["item"];
    let item_id = item["id"].as_str().context("missing item id")?;
    let key = format!("{turn}/{item_id}");
    let done = method == "item/completed";
    let state = match item["status"].as_str() {
        Some("failed" | "declined") => State::Failed,
        Some("interrupted" | "cancelled") => State::Cancelled,
        _ if item["success"] == false || item["exitCode"].as_i64().is_some_and(|v| v != 0) => {
            State::Failed
        }
        _ if done => State::Done,
        _ => State::Streaming,
    };
    let ty = item["type"].as_str().unwrap_or_default();
    let (kind, text, meta) = match ty {
        "exitedReviewMode" if done => (
            Kind::Assistant,
            limited(item["review"].as_str().unwrap_or_default(), MAX_TEXT),
            json!({}),
        ),
        "agentMessage" => (
            Kind::Assistant,
            item["text"].as_str().unwrap_or("").into(),
            json!({"phase":item["phase"]}),
        ),
        "plan" => (
            Kind::Plan,
            limited(item["text"].as_str().unwrap_or_default(), MAX_TEXT),
            json!({"title":"计划"}),
        ),
        "reasoning" => {
            // Only the provider's public summary. Never persist raw reasoning or encrypted content.
            let parts = item["summary"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>();
            (
                Kind::Progress,
                limited(&parts.join("\n\n"), MAX_TEXT),
                json!({"title":"思考摘要"}),
            )
        }
        "commandExecution" => {
            let meta = json!({"call_id":key,"title":command_title(item),"exit_code":item["exitCode"],"duration_ms":item["durationMs"]});
            sink.emit(Output::Item(
                key.clone(),
                Kind::ToolCall,
                state,
                limited(item["command"].as_str().unwrap_or(""), MAX_TEXT),
                meta.clone(),
            ))
            .await?;
            if done {
                let output = item["aggregatedOutput"].as_str().unwrap_or("");
                sink.emit(Output::Item(
                    format!("{key}/result"),
                    Kind::ToolResult,
                    state,
                    limited(output, MAX_TEXT),
                    meta,
                ))
                .await?;
            }
            return Ok(());
        }
        "fileChange" => {
            let mut diff = String::new();
            let files = item["changes"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            for file in files {
                if diff.len() >= MAX_TEXT {
                    break;
                }
                if !diff.is_empty() {
                    diff.push('\n');
                }
                diff.push_str(&format!("--- {}\n", field(file, "path")));
                diff.push_str(file["diff"].as_str().unwrap_or_default());
            }
            let title = match files {
                [one] => format!("编辑 {}", field(one, "path")),
                [] => "文件变更".into(),
                _ => format!("编辑 {} 个文件", files.len()),
            };
            (
                Kind::Diff,
                limited(&diff, MAX_TEXT),
                json!({"title":title,"call_id":key}),
            )
        }
        "imageGeneration" if done && item["savedPath"].is_string() => (
            Kind::Attachment,
            String::new(),
            json!({"attachments":[{"type":"image","path":item["savedPath"]}]}),
        ),
        "imageGeneration"
        | "imageView"
        | "webSearch"
        | "mcpToolCall"
        | "dynamicToolCall"
        | "collabAgentToolCall"
        | "subAgentActivity"
        | "contextCompaction"
        | "enteredReviewMode"
        | "exitedReviewMode" => {
            let title = match ty {
                "imageGeneration" => "生成图片".to_string(),
                "imageView" => format!("查看图片 {}", field(item, "path")),
                "webSearch" => format!("搜索网页 {}", field(item, "query")),
                "mcpToolCall" => format!("{} · {}", field(item, "server"), field(item, "tool")),
                "dynamicToolCall" => format!("调用 {}", field(item, "tool")),
                "collabAgentToolCall" => format!("协作智能体 · {}", field(item, "tool")),
                "subAgentActivity" => format!("智能体 {}", field(item, "agentPath")),
                "enteredReviewMode" => "开始审查".into(),
                "exitedReviewMode" => "结束审查".into(),
                _ => "压缩上下文".into(),
            };
            let parts = if ty == "mcpToolCall" {
                &item["result"]["content"]
            } else {
                &item["contentItems"]
            };
            let mut detail = parts
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|part| part["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n");
            if let Some(e) = item["error"]["message"].as_str() {
                detail = e.into();
            }
            (
                Kind::ToolCall,
                limited(&detail, MAX_TEXT),
                json!({"title":title,"type":ty,"duration_ms":item["durationMs"]}),
            )
        }
        _ => return Ok(()),
    };
    sink.emit(Output::Item(key, kind, state, text, meta)).await
}
