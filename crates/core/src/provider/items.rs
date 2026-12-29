use super::{Kind, MAX_TEXT, Output, Sink, State, activity, limited};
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

// Questions attached to a message have no RPC request ID. A reply is a normal
// user message, so keep these separate from pending requestUserInput actions.
pub(super) fn message_questions(item: &Value) -> Vec<Value> {
    let Some(questions) = item["questions"].as_array() else {
        return vec![];
    };
    if item["questions"].to_string().len() > MAX_TEXT {
        return vec![];
    }
    questions
        .iter()
        .enumerate()
        .filter_map(|(i, q)| {
            let title = q["title"].as_str().filter(|s| !s.trim().is_empty())?;
            let options = q["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(|label| json!({"label":label}))
                .collect::<Vec<_>>();
            Some(json!({"id":i.to_string(),"question":title,"options":options,"isOther":true}))
        })
        .collect()
}

pub(super) async fn map_item(sink: &Sink, method: &str, p: &Value, turn: &str) -> Result<()> {
    if method == "turn/plan/updated" {
        return sink
            .emit(activity::plan(
                format!("{turn}/@plan"),
                &p["plan"],
                &field(p, "explanation"),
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
        "agentMessage" => {
            let mut meta = json!({"phase":item["phase"]});
            if item["delivery"] == "async" {
                meta["delivery"] = json!("async");
            }
            let questions = message_questions(item);
            if !questions.is_empty() {
                meta["questions"] = questions.into();
            }
            (
                Kind::Assistant,
                item["text"].as_str().unwrap_or("").into(),
                meta,
            )
        }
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
            let action = &item["commandActions"][0];
            let meta = json!({"call_id":key,"title":command_title(item),"type":"commandExecution",
                "activity":field(action,"type"),"path":field(action,"path"), "cwd":field(item,"cwd"),
                "exit_code":item["exitCode"],"duration_ms":item["durationMs"]});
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
            let mut changes = activity::Changes::default();
            for file in item["changes"].as_array().into_iter().flatten() {
                let kind = &file["kind"];
                changes.push(
                    &field(file, "path"),
                    kind["type"]
                        .as_str()
                        .or_else(|| kind.as_str())
                        .unwrap_or("update"),
                    kind["movePath"].as_str(),
                    file["diff"].as_str().unwrap_or_default(),
                );
            }
            return sink.emit(changes.output(key, state)).await;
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
        | "collabToolCall"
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
                "collabToolCall" | "collabAgentToolCall" => {
                    format!("协作智能体 · {}", field(item, "tool"))
                }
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
            let mut meta = json!({"title":title,"type":ty,"duration_ms":item["durationMs"]});
            if matches!(ty, "mcpToolCall" | "dynamicToolCall") {
                let args = activity::arguments(&item["arguments"]);
                meta["call_id"] = json!(key);
                sink.emit(Output::Item(
                    key.clone(),
                    Kind::ToolCall,
                    state,
                    args,
                    meta.clone(),
                ))
                .await?;
                activity::images(parts, &mut meta);
                if done
                    && (!detail.is_empty()
                        || meta.get("attachments").is_some()
                        || meta["images_omitted"] == true)
                {
                    sink.emit(Output::Item(
                        format!("{key}/result"),
                        Kind::ToolResult,
                        state,
                        limited(&detail, MAX_TEXT),
                        meta,
                    ))
                    .await?;
                }
                return Ok(());
            }
            if ty == "imageView" && done {
                meta["attachments"] = json!([{"type":"image","path":field(item,"path")}]);
            }
            (Kind::ToolCall, limited(&detail, MAX_TEXT), meta)
        }
        _ => return Ok(()),
    };
    sink.emit(Output::Item(key, kind, state, text, meta)).await
}
