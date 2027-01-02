//! Claude Code's bidirectional stream-json protocol. One process owns the session
//! until a launch-only setting changes or the engine evicts it.
mod history;
mod tools;
pub(super) use history::{sessions, transcript};

use super::{AppServer, Input, Output, Sink, activity, driver, limited, write};
use crate::{id, ipc::bounded_frame};
use anyhow::{Context, Result, bail, ensure};
use helmr_protocol::{AgentCommand, Kind, MAX_TEXT, State, Summary};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{process::Command, sync::mpsc, time::timeout};

fn command(path: &Path, cwd: &Path) -> Result<Command> {
    let mut cmd = Command::new(path);
    cmd.current_dir(cwd)
        .env("PATH", std::env::join_paths(crate::agent_dirs(true))?)
        .args([
            "--print",
            "--verbose",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--include-partial-messages",
            "--permission-prompt-tool",
            "stdio",
        ]);
    Ok(cmd)
}

fn prompt(text: String, paths: Vec<String>) -> Result<Value> {
    let (text, images) = super::attachments(text, paths)?;
    let mut content = Vec::new();
    if !text.is_empty() {
        content.push(json!({"type":"text","text":text}));
    }
    for mut image in images {
        content.push(json!({"type":"image","source":{
            "type":"base64","media_type":image["mimeType"],"data":image["data"].take()
        }}));
    }
    Ok(json!({"type":"user","message":{"role":"user","content":content}}))
}

async fn read(server: &mut AppServer) -> Result<Value> {
    // Image tool results can be larger than Helmr's own IPC frames.
    let line = bounded_frame(&mut server.stdout, &mut server.buf, 28 * 1024 * 1024)
        .await
        .context("Claude Code 连接已断开，请检查 CLI 版本和登录状态")?;
    serde_json::from_slice(&line).context("Claude Code 消息格式错误")
}

fn catalog(entries: &Value) -> Vec<AgentCommand> {
    let mut seen = HashSet::new();
    let mut commands = Vec::new();
    for entry in entries.as_array().into_iter().flatten().take(1024) {
        let Some(item) = driver::command(entry, '/', entry["builtin"] != true) else {
            continue;
        };
        // Session identity and launch settings are managed by Helmr.
        if !matches!(
            item.invocation.as_str(),
            "/clear"
                | "/reset"
                | "/new"
                | "/resume"
                | "/fork"
                | "/model"
                | "/effort"
                | "/fast"
                | "/permissions"
                | "/config"
                | "/exit"
        ) && !item.invocation.starts_with("/__")
            && seen.insert(item.invocation.clone())
        {
            commands.push(item);
        }
    }
    commands.sort_by(|a, b| (a.skill, &a.invocation).cmp(&(b.skill, &b.invocation)));
    commands
}

async fn initialize(server: &mut AppServer, expected: Option<&str>) -> Result<Value> {
    let key = id();
    write(
        &mut server.stdin,
        json!({
            "type":"control_request","request_id":key,"request":{"subtype":"initialize"}
        }),
    )
    .await?;
    timeout(Duration::from_secs(30), async {
        loop {
            let frame = read(server).await?;
            match frame["type"].as_str() {
                Some("control_response") if frame["response"]["request_id"] == key => {
                    let reply = &frame["response"];
                    ensure!(reply["subtype"] == "success", "Claude Code 初始化失败");
                    let data = &reply["response"];
                    if let Some(want) = expected {
                        let actual = data["current_permission_mode"]
                            .as_str()
                            .context("Claude Code 未确认所选权限，未发送消息")?;
                        ensure!(
                            actual == want || (actual == "manual" && want == "default"),
                            "Claude Code 未应用所选权限，未发送消息"
                        );
                    }
                    return Ok(data.clone());
                }
                Some("result") => bail!("Claude Code 无法启动或恢复会话，请检查配置和原会话"),
                Some("control_request") => tools::reject(&mut server.stdin, &frame).await?,
                _ => {}
            }
        }
    })
    .await
    .context("Claude Code 初始化超时")?
}

pub(super) async fn commands(path: &Path, cwd: &Path) -> Result<Vec<AgentCommand>> {
    // Asking for completions must not run project startup hooks or start MCP servers.
    let mut cmd = command(path, cwd)?;
    cmd.args([
        "--no-session-persistence",
        "--strict-mcp-config",
        "--settings",
        r#"{"disableAllHooks":true}"#,
    ]);
    Ok(catalog(
        &initialize(&mut AppServer::launch(&mut cmd)?, None).await?["commands"],
    ))
}

pub(super) async fn models(path: &Path, cwd: &Path) -> Result<Vec<helmr_protocol::ModelOption>> {
    let mut cmd = command(path, cwd)?;
    cmd.args([
        "--safe-mode",
        "--no-session-persistence",
        "--strict-mcp-config",
    ]);
    let data = initialize(&mut AppServer::launch(&mut cmd)?, None).await?;
    let entries = data["models"].as_array().context("missing Claude models")?;
    ensure!(entries.len() <= 512, "Claude Code 模型列表过长");
    Ok(entries
        .iter()
        .filter_map(|item| {
            let mut row = crate::models::live_model(
                "claude",
                "anthropic",
                item["value"].as_str()?,
                &item["displayName"],
            )?;
            if item["supportsAutoMode"] == false {
                row.controls
                    .capabilities
                    .as_mut()?
                    .permission_modes
                    .retain(|v| v != "auto");
            }
            if item["supportsEffort"] != false {
                row.controls.effort_levels = item["supportedEffortLevels"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .filter(|s| crate::claude_config::LEVELS.contains(s))
                    .take(16)
                    .map(str::to_owned)
                    .collect();
            }
            Some(row)
        })
        .collect())
}

async fn launch(
    sink: &Sink,
    path: &Path,
    summary: &Summary,
    instructions: Option<&str>,
    reference: &str,
    resume: bool,
) -> Result<AppServer> {
    let mut cmd = command(path, Path::new(&summary.cwd))?;
    let mode = match summary
        .settings
        .permission_mode
        .as_deref()
        .unwrap_or("on-request")
    {
        "native" => None,
        "on-request" => Some("default"),
        "read-only" => {
            cmd.args([
                "--safe-mode",
                "--strict-mcp-config",
                "--disable-slash-commands",
                "--tools",
                "Read,Glob,Grep,AskUserQuestion",
            ]);
            Some("dontAsk")
        }
        "plan" => Some("plan"),
        "workspace-write" => Some("acceptEdits"),
        "auto" => Some("auto"),
        "dont-ask" => Some("dontAsk"),
        "danger-full-access" => Some("bypassPermissions"),
        _ => bail!("Claude Code 不支持此权限模式"),
    };
    if let Some(mode) = mode {
        cmd.args(["--permission-mode", mode]);
    }
    if let Some(model) = summary.model.as_deref().filter(|m| *m != "default") {
        cmd.args(["--model", model]);
    }
    if let Some(effort) = &summary.settings.effort {
        cmd.args(["--effort", effort]);
    }
    if let Some(text) = instructions {
        cmd.arg("--append-system-prompt")
            .arg(format!("Helmr instructions:\n{text}"));
    }
    cmd.args([if resume { "--resume" } else { "--session-id" }, reference]);
    let mut server = AppServer::launch(&mut cmd).context("无法启动 Claude Code")?;
    sink.emit(Output::Process(
        server._child.id().context("Claude Code exited")?,
    ))
    .await?;
    let data = initialize(&mut server, mode).await?;
    if let Some(entry) = data["models"].as_array().and_then(|models| {
        models
            .iter()
            .find(|m| m["value"] == summary.model.as_deref().unwrap_or("default"))
    }) {
        ensure!(
            mode != Some("auto") || entry["supportsAutoMode"] != false,
            "Claude Code 当前模型不支持自动模式，未发送消息"
        );
        if let Some(effort) = &summary.settings.effort {
            ensure!(
                entry["supportsEffort"] != false
                    && entry["supportedEffortLevels"]
                        .as_array()
                        .is_none_or(|v| v.iter().any(|x| x == effort)),
                "Claude Code 当前模型不支持所选思考强度，未发送消息"
            );
        }
    }
    sink.emit(Output::Commands(catalog(&data["commands"])))
        .await?;
    Ok(server)
}

pub(super) async fn run(
    sink: &Sink,
    mut rx: mpsc::Receiver<Input>,
    path: PathBuf,
    mut summary: Summary,
    instructions: Option<String>,
    resume: Option<String>,
) -> Result<()> {
    let mut persisted = resume.is_some();
    let reference = resume.unwrap_or_else(id);
    ensure!(history::valid_id(&reference), "Claude Code 会话 ID 无效");
    let mut server = launch(
        sink,
        &path,
        &summary,
        instructions.as_deref(),
        &reference,
        persisted,
    )
    .await?;
    if sink.importing {
        let messages = transcript(&summary.cwd, &reference).await?;
        sink.emit(Output::Transcript(messages)).await?;
    }
    sink.ready(&reference).await?;
    let mut turn: Option<Turn> = None;
    let mut interrupt = None;
    loop {
        let frame = tokio::select! {
            cmd = rx.recv() => {
                match cmd {
                    None => return Ok(()),
                    Some(Input::Start(text, paths, options)) => {
                        ensure!(turn.is_none(), "上一轮 Claude Code 对话尚未结束");
                        if let Some(next) = options
                            && (summary.model.as_ref() != Some(&next.model)
                                || summary.settings.effort != next.settings.effort)
                        {
                            summary.model = Some(next.model);
                            summary.settings = next.settings;
                            // Effort is a launch option. Rebind the same native session before sending.
                            drop(server);
                            server = launch(sink, &path, &summary, instructions.as_deref(), &reference, persisted).await?;
                        }
                        let msg = tokio::task::spawn_blocking(move || prompt(text, paths)).await??;
                        write(&mut server.stdin, msg).await?;
                        turn = Some(Turn::default());
                    }
                    Some(Input::Interrupt) if turn.is_some() && interrupt.is_none() => {
                        write(&mut server.stdin, json!({"type":"control_request","request_id":id(),
                            "request":{"subtype":"interrupt"}})).await?;
                        interrupt = Some(tokio::time::Instant::now() + Duration::from_secs(10));
                    }
                    Some(Input::Answer(action, answer)) if interrupt.is_none() => {
                        if let Some(t) = &mut turn {
                            t.tools.answer(&mut server.stdin, &action, answer).await?;
                        }
                    }
                    Some(Input::Steer(item, _, _)) => sink.emit(Output::Steered(item, false)).await?,
                    _ => {}
                }
                continue;
            }
            _ = async { tokio::time::sleep_until(interrupt.unwrap()).await }, if interrupt.is_some() => {
                drop(server);
                sink.emit(Output::End("interrupted".into(), None)).await?;
                // The engine can wake a sleeping session on the next turn.
                return Err(anyhow::anyhow!("Claude Code 中断超时，已停止进程"));
            }
            frame = read(&mut server) => frame?,
        };
        let ty = frame["type"].as_str().unwrap_or_default();
        if ty == "control_request" {
            if let Some(t) = &mut turn
                && interrupt.is_none()
            {
                t.tools
                    .request(sink, &mut server.stdin, frame, &summary)
                    .await?;
            } else {
                tools::reject(&mut server.stdin, &frame).await?;
            }
            continue;
        }
        let Some(t) = &mut turn else { continue };
        if ty == "control_cancel_request" {
            t.tools.cancel(sink, &frame["request_id"]).await?;
        } else if ty == "result" {
            let stopped = interrupt.take().is_some();
            t.finish(sink, &frame, stopped).await?;
            turn = None;
            persisted = true;
        } else if interrupt.is_none() && frame["parent_tool_use_id"].is_null() {
            if ty == "system" && frame["subtype"] == "init" {
                ensure!(
                    frame["session_id"].as_str().is_none_or(|s| s == reference),
                    "Claude Code 返回了其他会话"
                );
            }
            t.update(sink, &frame).await?;
        }
    }
}

#[derive(Default)]
struct Turn {
    tools: tools::Tools,
    progress: activity::Progress,
    text: Option<String>,
    streamed: bool,
}

impl Turn {
    async fn flush(&mut self, sink: &Sink, phase: &str) -> Result<()> {
        if let Some(key) = self.text.take() {
            sink.emit(Output::Item(
                key,
                Kind::Assistant,
                State::Done,
                String::new(),
                json!({"phase":phase}),
            ))
            .await?;
        }
        self.streamed = false;
        Ok(())
    }

    async fn update(&mut self, sink: &Sink, frame: &Value) -> Result<()> {
        match frame["type"].as_str() {
            Some("stream_event") => {
                let event = &frame["event"];
                match event["type"].as_str() {
                    Some("content_block_start") => match event["content_block"]["type"].as_str() {
                        Some("thinking" | "redacted_thinking") => self.progress.start(sink).await?,
                        Some("text") => self.flush(sink, "final_answer").await?,
                        _ => {}
                    },
                    Some("content_block_delta") if event["delta"]["type"] == "text_delta" => {
                        if let Some(delta) =
                            event["delta"]["text"].as_str().filter(|s| !s.is_empty())
                        {
                            self.progress.finish(sink).await?;
                            let key = self.text.get_or_insert_with(id);
                            sink.emit(Output::Delta(key.clone(), Kind::Assistant, delta.into()))
                                .await?;
                            self.streamed = true;
                        }
                    }
                    Some("content_block_stop") => self.progress.finish(sink).await?,
                    _ => {}
                }
            }
            Some("assistant") => {
                self.progress.finish(sink).await?;
                for block in frame["message"]["content"].as_array().into_iter().flatten() {
                    match block["type"].as_str() {
                        Some("text") => {
                            let Some(text) = block["text"].as_str().filter(|s| !s.is_empty())
                            else {
                                continue;
                            };
                            // Claude sends the complete block as well as its deltas.
                            if !self.streamed {
                                self.flush(sink, "final_answer").await?;
                            }
                            let key = self.text.get_or_insert_with(id);
                            sink.emit(Output::Item(
                                key.clone(),
                                Kind::Assistant,
                                State::Streaming,
                                limited(text, MAX_TEXT * 4 - 64),
                                json!({}),
                            ))
                            .await?;
                            self.streamed = false;
                        }
                        Some("tool_use") => {
                            self.flush(sink, "commentary").await?;
                            self.tools.start(sink, block).await?;
                        }
                        _ => {}
                    }
                }
            }
            Some("user") => {
                for block in frame["message"]["content"].as_array().into_iter().flatten() {
                    if block["type"] == "tool_result" {
                        self.tools
                            .finish(sink, block, &frame["tool_use_result"])
                            .await?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn finish(&mut self, sink: &Sink, frame: &Value, stopped: bool) -> Result<()> {
        self.progress.finish(sink).await?;
        let end = if stopped {
            Output::End("interrupted".into(), None)
        } else if frame["is_error"] == true
            || frame["subtype"].as_str().is_some_and(|s| s != "success")
        {
            Output::End(
                "failed".into(),
                Some("Claude Code 请求失败，请检查登录状态、模型和权限配置".into()),
            )
        } else {
            if self.text.is_none()
                && let Some(text) = frame["result"].as_str().filter(|s| !s.is_empty())
            {
                sink.emit(Output::Item(
                    id(),
                    Kind::Assistant,
                    State::Done,
                    limited(text, MAX_TEXT * 4 - 64),
                    json!({"phase":"final_answer"}),
                ))
                .await?;
            }
            self.flush(sink, "final_answer").await?;
            Output::End("completed".into(), None)
        };
        sink.emit(end).await
    }
}
