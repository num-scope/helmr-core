//! Pi RPC. Keep the agent process alive across turns, without persisting a Pi session.
use super::{Input, Output, ProcessGroup, Sink, limited, write};
use crate::{id, ipc::bounded_frame};
use anyhow::{Context, Result, ensure};
use helmr_protocol::{Kind, MAX_TEXT, State, Summary};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{io::BufReader, process::Command, sync::mpsc, time::timeout};

// Pi echoes user images in several lifecycle events. Only the child pipe needs
// this larger limit; the daemon protocol and journal remain text-only.
const RPC_FRAME: usize = 28 * 1024 * 1024;

fn prompt(text: String, paths: Vec<String>) -> Result<Value> {
    let (text, images) = super::attachments(text, paths)?;
    Ok(json!({"id":id(),"type":"prompt","message":text,"images":images}))
}

fn visible(message: &Value) -> String {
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

async fn rpc(
    stdin: &mut tokio::process::ChildStdin,
    stdout: &mut BufReader<tokio::process::ChildStdout>,
    buf: &mut Vec<u8>,
    msg: Value,
) -> Result<Value> {
    write(stdin, msg.clone()).await?;
    timeout(Duration::from_secs(30), async {
        loop {
            let line = bounded_frame(stdout, buf, RPC_FRAME).await?;
            let mut reply: Value = serde_json::from_slice(&line)?;
            if reply["type"] == "response" && reply["id"] == msg["id"] {
                ensure!(reply["success"] == true, "Pi 未能应用所选配置，未发送消息");
                return Ok(reply["data"].take());
            }
        }
    })
    .await
    .context("Pi 应用配置超时")?
}

fn command(path: &Path, cwd: &Path) -> Result<Command> {
    let mut cmd = Command::new(path);
    cmd.current_dir(cwd).args([
        "--mode",
        "rpc",
        "--no-session",
        "--no-extensions",
        "--no-mcp",
        "--no-approve",
        "--offline",
        "--tools",
        "read,grep,find,ls",
    ]);
    // GUI launches may not inherit the directory of the Node interpreter.
    cmd.env("PATH", std::env::join_paths(crate::agent_dirs(true))?);
    Ok(cmd)
}

pub(super) async fn commands(path: &Path, cwd: &Path) -> Result<Value> {
    let mut server = super::AppServer::launch(&mut command(path, cwd)?)?;
    let mut data = rpc(
        &mut server.stdin,
        &mut server.stdout,
        &mut server.buf,
        json!({"id":id(), "type":"get_commands"}),
    )
    .await?;
    data.get_mut("commands")
        .map(Value::take)
        .context("missing Pi commands")
}

pub(super) async fn run(
    sink: &Sink,
    mut rx: mpsc::Receiver<Input>,
    path: PathBuf,
    summary: Summary,
    instructions: Option<String>,
) -> Result<()> {
    let mut provider = summary
        .model_source
        .context("Pi 未指定供应商")?
        .model_provider;
    let mut model = summary.model.context("Pi 未指定模型")?;
    let mut cmd = command(&path, Path::new(&summary.cwd))?;
    cmd.args(["--provider", &provider, "--model", &model]);
    if let Some(effort) = &summary.settings.effort {
        cmd.arg("--thinking").arg(effort);
    }
    if let Some(text) = instructions {
        cmd.arg("--append-system-prompt")
            .arg(format!("Helmr instructions:\n{text}"));
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .context("无法启动 Pi")?;
    let _group = ProcessGroup(child.id().context("Pi 未启动")? as i32);
    let mut stdin = child.stdin.take().context("Pi 输入通道不可用")?;
    let mut stdout = BufReader::new(child.stdout.take().context("Pi 输出通道不可用")?);
    let mut buf = Vec::new();
    let state = rpc(
        &mut stdin,
        &mut stdout,
        &mut buf,
        json!({"id":"init","type":"get_state"}),
    )
    .await?;
    ensure!(
        state["model"]["id"] == model
            && state["model"]["provider"] == provider
            && summary
                .settings
                .effort
                .as_ref()
                .is_none_or(|e| state["thinkingLevel"] == *e),
        "Pi 返回的供应商、模型或思考强度与选择不一致，未发送消息"
    );

    let mut active = false;
    let mut interrupted = false;
    let mut failed = false;
    let mut message = id();
    let mut calls = std::collections::HashMap::new();
    loop {
        let line = tokio::select! {
            cmd=rx.recv()=>{
                match cmd{
                    None=>return Ok(()),
                    Some(Input::Start(text,paths,options))=>{
                        ensure!(!active,"上一轮 Pi 对话尚未结束");
                        if let Some(options)=options {
                        let target=options.source.model_provider;
                        if target!=provider || options.model!=model {
                            let changed=rpc(&mut stdin,&mut stdout,&mut buf,json!({"id":id(),"type":"set_model","provider":target,"modelId":options.model})).await?;
                            ensure!(changed["id"]==options.model && changed["provider"]==target,"Pi 切换模型失败，未发送消息");
                            model=options.model;
                            provider=target;
                        }
                        if let Some(effort)=options.settings.effort {
                            rpc(&mut stdin,&mut stdout,&mut buf,json!({"id":id(),"type":"set_thinking_level","level":effort})).await?;
                            let state=rpc(&mut stdin,&mut stdout,&mut buf,json!({"id":id(),"type":"get_state"})).await?;
                            ensure!(state["thinkingLevel"]==effort,"Pi 未应用所选思考强度，未发送消息");
                        }
                    }
                    let request=tokio::task::spawn_blocking(move||prompt(text,paths)).await??;
                        write(&mut stdin,request).await?;
                        active=true;
                        failed=false;
                        interrupted=false;
                        calls.clear();
                        message=id();
                    },
                    Some(Input::Interrupt) if active=>{
                        interrupted=true;
                        write(&mut stdin,json!({"type":"abort","id":id()})).await?;
                    },
                    _=>{}
                }
                continue;
            }
            line=bounded_frame(&mut stdout,&mut buf,RPC_FRAME)=>line.context("Pi 连接已断开")?,
        };
        if !active {
            continue;
        }
        let event: Value = serde_json::from_slice(&line).context("Pi RPC 消息格式错误")?;
        let kind = event["type"].as_str().unwrap_or("");
        let msg = &event["message"];
        match kind {
            "response" if event["command"] == "prompt" => {
                ensure!(
                    event["success"] == true,
                    "Pi 拒绝消息，请检查本机模型与登录状态"
                );
                if event["data"]["disposition"] != "handled" {
                    continue;
                }
            }
            "message_update" => {
                let update = &event["assistantMessageEvent"];
                if update["type"] == "text_delta"
                    && let Some(delta) = update["delta"].as_str()
                {
                    sink.emit(Output::Delta(
                        message.clone(),
                        Kind::Assistant,
                        delta.into(),
                    ))
                    .await?;
                }
                continue;
            }
            "message_end" if msg["role"] == "assistant" => {
                let stop = &msg["stopReason"];
                failed = stop == "error";
                interrupted |= stop == "aborted";
                let text = visible(msg);
                if !text.is_empty() {
                    let phase = if stop == "toolUse" {
                        "commentary"
                    } else {
                        "final_answer"
                    };
                    sink.emit(Output::Item(
                        message,
                        Kind::Assistant,
                        State::Done,
                        limited(&text, 4 * MAX_TEXT - 64),
                        json!({"phase":phase}),
                    ))
                    .await?;
                }
                message = id();
                continue;
            }
            "tool_execution_start" | "tool_execution_end" => {
                let Some(key) = event["toolCallId"].as_str() else {
                    continue;
                };
                let name = event["toolName"].as_str().unwrap_or("Pi");
                let done = kind == "tool_execution_end";
                let (call, args) = if done {
                    calls.remove(key).unwrap_or_else(|| (id(), String::new()))
                } else {
                    let entry = (id(), limited(&event["args"].to_string(), MAX_TEXT));
                    calls.insert(key.to_owned(), entry.clone());
                    entry
                };
                let meta = json!({"call_id":call,"title":limited(name,128),"duration_ms":event["durationMs"].as_u64()});
                let state = if !done {
                    State::Streaming
                } else if event["isError"] == true {
                    State::Failed
                } else {
                    State::Done
                };
                sink.emit(Output::Item(
                    call.clone(),
                    Kind::ToolCall,
                    state,
                    args,
                    meta.clone(),
                ))
                .await?;
                if done {
                    sink.emit(Output::Item(
                        format!("{call}/result"),
                        Kind::ToolResult,
                        state,
                        limited(&visible(&event["result"]), MAX_TEXT),
                        meta,
                    ))
                    .await?;
                }
                continue;
            }
            "agent_settled" => interrupted |= event["aborted"] == true,
            "agent_end" if event.get("willRetry").is_none() => {}
            _ => continue,
        }
        active = false;
        let outcome = if interrupted {
            Output::End("interrupted", None)
        } else if failed {
            Output::End(
                "failed",
                Some("Pi 请求失败，请检查供应商配置和登录状态".into()),
            )
        } else {
            Output::End("completed", None)
        };
        sink.emit(outcome).await?;
    }
}
