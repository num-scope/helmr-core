use super::{Kind, MAX_TEXT, Output, Sink, State, Summary, activity, id, limited, write};
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{collections::HashMap, time::Instant};
use tokio::process::ChildStdin;

#[derive(Default)]
pub(super) struct Tools {
    calls: HashMap<String, Call>,
    pending: HashMap<String, Request>,
}

struct Call {
    key: String,
    start: Instant,
    args: String,
    meta: Value,
}

struct Request {
    request_id: String,
    input: Value,
    question: bool,
}

fn response(request_id: &str, reply: Value) -> Value {
    json!({"type":"control_response",
        "response":{"subtype":"success","request_id":request_id,"response":reply}})
}

fn deny() -> Value {
    json!({"behavior":"deny","message":"Permission denied by Helmr"})
}

pub(super) async fn reject(stdin: &mut ChildStdin, frame: &Value) -> Result<()> {
    let Some(key) = frame["request_id"].as_str() else {
        return Ok(());
    };
    let reply = if frame["request"]["subtype"] == "can_use_tool" {
        response(key, deny())
    } else {
        json!({"type":"control_response","response":{"subtype":"error",
            "request_id":key,"error":"Unsupported control request"}})
    };
    write(stdin, reply).await
}

impl Tools {
    pub async fn request(
        &mut self,
        sink: &Sink,
        stdin: &mut ChildStdin,
        mut frame: Value,
        summary: &Summary,
    ) -> Result<()> {
        let Some(request_id) = frame["request_id"].as_str().map(str::to_owned) else {
            return Ok(());
        };
        if self.pending.values().any(|p| p.request_id == request_id) {
            return Ok(());
        }
        let request = &frame["request"];
        let name = request["tool_name"].as_str().unwrap_or_default();
        let input = &request["input"];
        let question = name == "AskUserQuestion";
        if request["subtype"] != "can_use_tool"
            || name.is_empty()
            || !input.is_object()
            || self.pending.len() >= 8
            || frame.to_string().len() > MAX_TEXT * 4
            || (!question
                && matches!(
                    summary.settings.permission_mode.as_deref(),
                    Some("read-only" | "dont-ask")
                ))
        {
            return reject(stdin, &frame).await;
        }
        let (kind, meta) = if question {
            let mut questions = input["questions"].clone();
            let mut seen = std::collections::HashSet::new();
            for (index, q) in questions.as_array_mut().into_iter().flatten().enumerate() {
                if !q.is_object() || !seen.insert(q["question"].as_str().unwrap_or("").to_owned()) {
                    return reject(stdin, &frame).await;
                }
                q["id"] = json!(format!("q{index}"));
            }
            if !super::super::valid_questions(&questions) || questions.to_string().len() > MAX_TEXT
            {
                return reject(stdin, &frame).await;
            }
            (Kind::Question, json!({"questions":questions}))
        } else {
            // Never grant suggested rule updates. A decision applies only to this exact call.
            (
                Kind::Approval,
                json!({"method":"session/request_permission","options":["accept","decline"],
                "detail":{"cwd":summary.cwd,"tool":name,"input":input,
                    "reason":request["decision_reason"],"path":request["blocked_path"]}}),
            )
        };
        let key = id();
        self.pending.insert(
            key.clone(),
            Request {
                request_id,
                input: frame["request"]["input"].take(),
                question,
            },
        );
        sink.emit(Output::Item(key, kind, State::Pending, String::new(), meta))
            .await
    }

    pub async fn answer(&mut self, stdin: &mut ChildStdin, key: &str, answer: Value) -> Result<()> {
        let Some(mut req) = self.pending.remove(key) else {
            return Ok(());
        };
        let reply = if req.question {
            let mut answers = json!({});
            for (index, q) in req.input["questions"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
            {
                let values = answer[format!("q{index}")]["answers"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>();
                ensure!(!values.is_empty(), "Claude Code 问题缺少回答");
                answers[q["question"].as_str().unwrap()] = json!(values.join(", "));
            }
            req.input["answers"] = answers;
            json!({"behavior":"allow","updatedInput":req.input})
        } else if answer == "accept" {
            json!({"behavior":"allow","updatedInput":req.input})
        } else {
            deny()
        };
        write(stdin, response(&req.request_id, reply)).await
    }

    pub async fn cancel(&mut self, sink: &Sink, request: &Value) -> Result<()> {
        if let Some((key, _)) = self.pending.iter().find(|(_, p)| *request == p.request_id) {
            let key = key.clone();
            self.pending.remove(&key);
            sink.emit(Output::Resolved(key)).await?;
        }
        Ok(())
    }

    pub async fn start(&mut self, sink: &Sink, block: &Value) -> Result<()> {
        let Some(tool_id) = block["id"].as_str() else {
            return Ok(());
        };
        if self.calls.contains_key(tool_id) {
            return Ok(());
        }
        ensure!(
            self.calls.len() < 128 && tool_id.len() <= 512,
            "Claude Code 工具请求过多"
        );
        let name = block["name"].as_str().unwrap_or("Claude Code");
        let input = &block["input"];
        let activity = match name {
            "Read" => "read",
            "Edit" | "MultiEdit" | "NotebookEdit" => "edit",
            "Write" => "write",
            "Glob" => "find",
            "Grep" => "grep",
            "Bash" | "PowerShell" => "bash",
            _ => "tool",
        };
        let path = input["file_path"]
            .as_str()
            .or_else(|| input["path"].as_str())
            .or_else(|| input["notebook_path"].as_str())
            .unwrap_or_default();
        let key = id();
        let args = activity::arguments(input);
        let meta = json!({"call_id":key, "type":"claude", "title":limited(name,128),
            "activity":activity, "path":limited(path,1024)});
        sink.emit(Output::Item(
            key.clone(),
            Kind::ToolCall,
            State::Streaming,
            args.clone(),
            meta.clone(),
        ))
        .await?;
        self.calls.insert(
            tool_id.into(),
            Call {
                key,
                args,
                meta,
                start: Instant::now(),
            },
        );
        Ok(())
    }

    pub async fn finish(&mut self, sink: &Sink, block: &Value, result: &Value) -> Result<()> {
        let Some(tool_id) = block["tool_use_id"].as_str() else {
            return Ok(());
        };
        let Some(Call {
            key,
            args,
            mut meta,
            start,
        }) = self.calls.remove(tool_id)
        else {
            return Ok(());
        };
        let state = if block["is_error"] == true {
            State::Failed
        } else {
            State::Done
        };
        meta["duration_ms"] = json!(start.elapsed().as_millis() as u64);
        if state == State::Done {
            let name = meta["title"].as_str().unwrap_or_default();
            let path = meta["path"].as_str().unwrap_or_default();
            let input: Value = serde_json::from_str(&args).unwrap_or_default();
            if name == "TodoWrite" && input["todos"].is_array() {
                sink.emit(activity::plan(format!("{key}/plan"), &input["todos"], ""))
                    .await?;
            } else if !path.is_empty()
                && matches!(name, "Edit" | "MultiEdit" | "Write" | "NotebookEdit")
            {
                let mut changes = activity::Changes::default();
                // Use the CLI's actual write result, never reread a path supplied by a tool.
                if result["filePath"] == path
                    && result["type"] == "create"
                    && let Some(content) = result["content"].as_str()
                {
                    changes.edit(path, "add", "", content);
                } else if result["filePath"] == path
                    && let (Some(old), Some(new)) =
                        (result["originalFile"].as_str(), result["content"].as_str())
                {
                    changes.edit(path, "update", old, new);
                } else {
                    let edits = input["edits"]
                        .as_array()
                        .map(Vec::as_slice)
                        .unwrap_or(std::slice::from_ref(&input));
                    for edit in edits.iter().take(64) {
                        if let (Some(old), Some(new)) =
                            (edit["old_string"].as_str(), edit["new_string"].as_str())
                        {
                            changes.edit(path, "fragment", old, new);
                        } else {
                            changes.push(path, "write", None, "");
                        }
                    }
                }
                sink.emit(changes.output(format!("{key}/changes"), state))
                    .await?;
            }
        }
        sink.emit(Output::Item(key.clone(), Kind::ToolCall, state, args, meta))
            .await?;
        let mut meta = json!({"call_id":key});
        activity::images(&block["content"], &mut meta);
        let text = activity::visible(block);
        sink.emit(Output::Item(
            format!("{key}/result"),
            Kind::ToolResult,
            state,
            limited(&text, MAX_TEXT),
            meta,
        ))
        .await
    }
}
