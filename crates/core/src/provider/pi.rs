//! Pi RPC. Only discovery runs without a persistent session.
use super::activity::visible;
use super::{Input, Output, Sink, activity, limited, write};
use crate::{id, ipc::bounded_frame};
use anyhow::{Context, Result, ensure};
use helmr_protocol::{Kind, MAX_TEXT, State, Summary};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::{io::BufReader, process::Command, sync::mpsc, time::timeout};

// Pi echoes user images in several lifecycle events. Only the child pipe needs
// this larger limit. Only bounded tool previews are forwarded to the daemon.
const RPC_FRAME: usize = 28 * 1024 * 1024;

fn prompt(text: String, paths: Vec<String>) -> Result<Value> {
    let (text, images) = super::attachments(text, paths)?;
    Ok(json!({"id":id(),"type":"prompt","message":text,"images":images}))
}

fn dialog(event: &Value) -> bool {
    event["type"] == "extension_ui_request"
        && matches!(
            event["method"].as_str(),
            Some("confirm" | "input" | "select" | "editor")
        )
}

fn cancel(request: &Value) -> Value {
    json!({"type":"extension_ui_response","id":request,"cancelled":true})
}

struct Dialog {
    request: Value,
    deadline: Option<tokio::time::Instant>,
}

fn question(event: &Value) -> Option<Value> {
    let title = event["title"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Pi");
    let mut q = json!({"id":"value","question":title});
    match event["method"].as_str()? {
        "select" => {
            let choices = event["options"].as_array()?;
            if choices.is_empty() {
                return None;
            }
            q["options"] = choices.iter().map(|v| json!({"label":v})).collect();
            q["isOther"] = json!(false);
        }
        "editor" => {
            q["multiline"] = json!(true);
            q["prefill"] = event["prefill"].clone();
        }
        "input" => q["placeholder"] = event["placeholder"].clone(),
        _ => return None,
    }
    let questions = json!([q]);
    super::valid_questions(&questions).then(|| {
        json!({
            "method":event["method"], "questions":questions
        })
    })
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
            let mut reply: Value = if msg["type"] == "get_messages" {
                super::history::pi(stdout).await?
            } else {
                serde_json::from_slice(&bounded_frame(stdout, buf, RPC_FRAME).await?)?
            };
            // No turn is available to own an interactive prompt during setup.
            if dialog(&reply) {
                write(stdin, cancel(&reply["id"])).await?;
                continue;
            }
            if reply["type"] == "response" && reply["id"] == msg["id"] {
                ensure!(reply["success"] == true, "Pi 未能应用所选配置，未发送消息");
                return Ok(reply["data"].take());
            }
        }
    })
    .await
    .context("Pi 应用配置超时")?
}

fn command(path: &Path, cwd: &Path, mode: &str) -> Result<Command> {
    let mut cmd = Command::new(path);
    cmd.current_dir(cwd).args(["--mode", "rpc", "--offline"]);
    if mode != "pi-native" {
        cmd.args(["--no-extensions", "--no-mcp", "--no-approve"]);
        match mode {
            "discover" => cmd.args(["--no-session", "--no-tools"]),
            "read-only" => cmd.args(["--tools", "read,grep,find,ls"]),
            "on-request" | "danger-full-access" => {
                cmd.args(["--tools", "read,grep,find,ls,edit,write,bash"])
            }
            _ => anyhow::bail!("Pi 不支持此权限模式"),
        };
    }
    // GUI launches may not inherit the directory of the Node interpreter.
    cmd.env("PATH", std::env::join_paths(crate::agent_dirs(true))?);
    Ok(cmd)
}

pub(super) async fn models(path: &Path, cwd: &Path) -> Result<Vec<helmr_protocol::ModelOption>> {
    let mut server = super::AppServer::launch(&mut command(path, cwd, "discover")?)?;
    let data = rpc(
        &mut server.stdin,
        &mut server.stdout,
        &mut server.buf,
        json!({"id":id(), "type":"get_available_models"}),
    )
    .await?;
    let entries = data["models"].as_array().context("missing Pi models")?;
    ensure!(entries.len() <= 512, "Pi 模型列表过长");
    let state = rpc(
        &mut server.stdin,
        &mut server.stdout,
        &mut server.buf,
        json!({"id":id(), "type":"get_state"}),
    )
    .await
    .unwrap_or_default();
    let levels = if state["model"]["reasoning"] == true {
        rpc(
            &mut server.stdin,
            &mut server.stdout,
            &mut server.buf,
            json!({"id":id(),"type":"get_available_thinking_levels"}),
        )
        .await
        .unwrap_or_default()
    } else {
        Value::Null
    };
    Ok(entries
        .iter()
        .filter_map(|item| {
            let mut row = crate::models::live_model(
                "pi",
                item["provider"].as_str()?,
                item["id"].as_str()?,
                &item["name"],
            )?;
            row.current = state["model"]["id"] == row.id
                && state["model"]["provider"] == row.source.model_provider;
            if let Some(inputs) = item["input"].as_array() {
                row.controls.capabilities.as_mut()?.images = inputs.iter().any(|i| i == "image");
            }
            if item["reasoning"] == true {
                row.controls.effort_levels =
                    ["off", "minimal", "low", "medium", "high", "xhigh", "max"]
                        .into_iter()
                        .filter(|level| {
                            if row.current
                                && let Some(values) = levels["levels"].as_array()
                            {
                                return values.iter().any(|v| v == level);
                            }
                            item["thinkingLevelMap"]
                                .get(*level)
                                .map_or(!matches!(*level, "xhigh" | "max"), |v| !v.is_null())
                        })
                        .map(str::to_owned)
                        .collect();
            }
            Some(row)
        })
        .collect())
}

pub(super) async fn commands(path: &Path, cwd: &Path) -> Result<Value> {
    let mut server = super::AppServer::launch(&mut command(path, cwd, "discover")?)?;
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
    resume: Option<String>,
) -> Result<()> {
    let mut provider = summary
        .model_source
        .context("Pi 未指定供应商")?
        .model_provider;
    let mut model = summary.model.context("Pi 未指定模型")?;
    // Sessions created before Pi supported permission selection were read-only.
    let mode = summary
        .settings
        .permission_mode
        .as_deref()
        .unwrap_or("read-only");
    let mut cmd = command(&path, Path::new(&summary.cwd), mode)?;
    // Keep the extension available for the entire child lifetime, including reloads.
    let guard;
    if mode == "on-request" {
        guard = tempfile::Builder::new()
            .prefix("helmr-pi-")
            .suffix(".mjs")
            .tempfile()?;
        guard
            .as_file()
            .write_all(include_bytes!("pi-approval.mjs"))?;
        cmd.arg("--extension").arg(guard.path());
    }
    if let Some(file) = &resume {
        let path = Path::new(file);
        ensure!(
            path.is_absolute() && path.is_file() && !path.is_symlink(),
            "Pi 原会话文件已不可用"
        );
        cmd.arg("--session").arg(path);
    }
    cmd.args(["--provider", &provider, "--model", &model]);
    if let Some(effort) = &summary.settings.effort {
        cmd.arg("--thinking").arg(effort);
    }
    if let Some(text) = instructions {
        cmd.arg("--append-system-prompt")
            .arg(format!("Helmr instructions:\n{text}"));
    }
    let (mut child, _group) = super::spawn_agent(&mut cmd).context("无法启动 Pi")?;
    sink.emit(Output::Process(child.id().context("Pi exited")?))
        .await?;
    let mut stdin = child.stdin.take().context("Pi 输入通道不可用")?;
    let mut stdout = BufReader::new(child.stdout.take().context("Pi 输出通道不可用")?);
    let mut buf = Vec::new();
    if mode == "on-request" {
        // Pi may still start if an extension fails to load. Never send it a prompt then.
        let line = timeout(
            Duration::from_secs(15),
            bounded_frame(&mut stdout, &mut buf, RPC_FRAME),
        )
        .await
        .context("Pi 审批扩展未响应，未发送消息")??;
        let ready: Value = serde_json::from_slice(&line)?;
        ensure!(
            ready["type"] == "extension_ui_request"
                && ready["method"] == "notify"
                && ready["message"] == "helmr:approval-ready",
            "Pi 未加载审批扩展，未发送消息"
        );
    }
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

    if let Some(file) = resume.as_deref() {
        ensure!(
            state["sessionFile"].as_str() == Some(file),
            "Pi 未能打开原会话"
        );
        if sink.importing {
            let data = rpc(
                &mut stdin,
                &mut stdout,
                &mut buf,
                json!({"id":id(),"type":"get_messages"}),
            )
            .await?;
            let messages = data["messages"]
                .as_array()
                .context("无法读取 Pi 历史对话")?
                .iter()
                .filter_map(|msg| {
                    let kind = match msg["role"].as_str()? {
                        "user" => Kind::User,
                        "assistant" => Kind::Assistant,
                        _ => return None,
                    };
                    let text = visible(msg);
                    (!text.trim().is_empty()).then(|| (kind, limited(&text, MAX_TEXT)))
                })
                .collect();
            sink.emit(Output::Transcript(messages)).await?;
        }
    }
    if let Some(file) = state["sessionFile"]
        .as_str()
        .filter(|v| Path::new(v).is_absolute())
    {
        sink.ready(file).await?;
    }
    let mut images = state["model"]["input"]
        .as_array()
        .is_none_or(|v| v.iter().any(|i| i == "image"));
    let mut active = false;
    let mut interrupted = false;
    let mut failed = false;
    let mut message = id();
    let mut progress = activity::Progress::default();
    let mut calls = HashMap::<String, (_, Option<Instant>)>::new();
    let mut dialogs = HashMap::<String, Dialog>::new();
    loop {
        let expiry = dialogs
            .iter()
            .filter_map(|(key, d)| Some((d.deadline?, key.clone())))
            .min();
        let line = tokio::select! {
            // Pi resolves timed dialogs itself, without a matching notification.
            _=async { tokio::time::sleep_until(expiry.as_ref().unwrap().0).await }, if expiry.is_some()=>{
                let (_, action) = expiry.unwrap();
                dialogs.remove(&action);
                sink.emit(Output::Resolved(action)).await?;
                continue;
            }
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
                            images=changed["input"].as_array().is_none_or(|v| v.iter().any(|i| i == "image"));
                            model=options.model;
                            provider=target;
                        }
                        if let Some(effort)=options.settings.effort {
                            rpc(&mut stdin,&mut stdout,&mut buf,json!({"id":id(),"type":"set_thinking_level","level":effort})).await?;
                            let state=rpc(&mut stdin,&mut stdout,&mut buf,json!({"id":id(),"type":"get_state"})).await?;
                            ensure!(state["thinkingLevel"]==effort,"Pi 未应用所选思考强度，未发送消息");
                        }
                    }
                    ensure!(images || paths.is_empty(), "Pi 当前模型不支持图片，未发送消息");
                    let request=tokio::task::spawn_blocking(move||prompt(text,paths)).await??;
                        write(&mut stdin,request).await?;
                        active=true;
                        failed=false;
                        interrupted=false;
                        calls.clear();
                        progress=activity::Progress::default();
                        message=id();
                    },
                    Some(Input::Steer(item,text,paths))=>{
                        if !active || interrupted {
                            sink.emit(Output::Steered(item, false)).await?;
                            continue;
                        }
                        let Ok(mut request)=tokio::task::spawn_blocking(move||prompt(text,paths)).await? else {
                            sink.emit(Output::Steered(item, false)).await?;
                            continue;
                        };
                        request["type"]=json!("steer");
                        request["id"]=json!(item);
                        write(&mut stdin,request).await?;
                    },
                    Some(Input::Interrupt) if active=>{
                        interrupted=true;
                        write(&mut stdin,json!({"type":"abort","id":id()})).await?;
                        for (action, dialog) in dialogs.drain() {
                            write(&mut stdin, cancel(&dialog.request)).await?;
                            sink.emit(Output::Resolved(action)).await?;
                        }
                    },
                    Some(Input::Answer(action, answer))=>{
                        if let Some(dialog) = dialogs.remove(&action) {
                            let mut reply = json!({"type":"extension_ui_response","id":dialog.request});
                            if answer.is_string() {
                                reply["confirmed"] = json!(answer == "accept" && !interrupted);
                            } else {
                                reply["value"] = answer["value"]["answers"][0].clone();
                            }
                            write(&mut stdin, reply).await?;
                        }
                    },
                    _=>{}
                }
                continue;
            }
            line=bounded_frame(&mut stdout,&mut buf,RPC_FRAME)=>line.context("Pi 连接已断开")?,
        };
        let event: Value = serde_json::from_slice(&line).context("Pi RPC 消息格式错误")?;
        if dialog(&event) {
            let request = &event["id"];
            if dialogs.values().any(|d| d.request == *request) {
                continue;
            }
            if !active || interrupted || !request.is_string() || line.len() > MAX_TEXT * 4 {
                write(&mut stdin, cancel(request)).await?;
                continue;
            }
            let (kind, meta) = if event["method"] == "confirm"
                && matches!(mode, "on-request" | "pi-native")
            {
                let title = event["title"].as_str().unwrap_or("Pi");
                let message = event["message"].as_str().unwrap_or_default();
                let detail = json!({"reason":format!("{title}\n{message}"),"cwd":summary.cwd});
                (
                    Kind::Approval,
                    json!({"method":"session/request_permission","options":["accept","decline"],"detail":detail}),
                )
            } else if line.len() <= MAX_TEXT
                && let Some(meta) = question(&event)
            {
                (Kind::Question, meta)
            } else {
                write(&mut stdin, cancel(request)).await?;
                continue;
            };
            let action = id();
            let deadline = event["timeout"]
                .as_u64()
                .and_then(|ms| tokio::time::Instant::now().checked_add(Duration::from_millis(ms)));
            dialogs.insert(
                action.clone(),
                Dialog {
                    request: request.clone(),
                    deadline,
                },
            );
            sink.emit(Output::Item(
                action,
                kind,
                State::Pending,
                String::new(),
                meta,
            ))
            .await?;
            continue;
        }
        if !active {
            continue;
        }
        let kind = event["type"].as_str().unwrap_or("");
        let msg = &event["message"];
        match kind {
            "response" if event["command"] == "steer" => {
                if let Some(item) = event["id"].as_str() {
                    sink.emit(Output::Steered(item.into(), event["success"] == true))
                        .await?;
                }
                continue;
            }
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
                if update["type"] == "thinking_delta" {
                    progress.start(sink).await?;
                } else if update["type"] == "thinking_end" {
                    progress.finish(sink).await?;
                } else if update["type"] == "text_delta"
                    && let Some(delta) = update["delta"].as_str()
                {
                    progress.finish(sink).await?;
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
                progress.finish(sink).await?;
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
            "tool_execution_start" | "tool_execution_update" | "tool_execution_end" => {
                progress.finish(sink).await?;
                let Some(key) = event["toolCallId"].as_str() else {
                    continue;
                };
                let name = event["toolName"].as_str().unwrap_or("Pi");
                if kind == "tool_execution_update" {
                    if let Some(((call, _, _), last)) = calls.get_mut(key)
                        && last.is_none_or(|t| t.elapsed() >= Duration::from_millis(120))
                    {
                        let partial = visible(&event["partialResult"]);
                        if !partial.is_empty() {
                            *last = Some(Instant::now());
                            sink.emit(Output::Item(
                                format!("{call}/result"),
                                Kind::ToolResult,
                                State::Streaming,
                                limited(&partial, MAX_TEXT),
                                json!({"call_id":call}),
                            ))
                            .await?;
                        }
                    }
                    continue;
                }
                let done = kind == "tool_execution_end";
                let (call, args, path) = if done {
                    calls
                        .remove(key)
                        .map(|(call, _)| call)
                        .unwrap_or_else(|| (id(), String::new(), String::new()))
                } else {
                    let path = limited(event["args"]["path"].as_str().unwrap_or_default(), 1024);
                    let entry = (id(), activity::arguments(&event["args"]), path);
                    calls.insert(key.to_owned(), (entry.clone(), None));
                    entry
                };
                let mut meta = json!({"call_id":call,"type":"pi","activity":limited(name,128),
                    "title":limited(name,128),"path":path,"duration_ms":event["durationMs"].as_u64()});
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
                    args.clone(),
                    meta.clone(),
                ))
                .await?;
                if done {
                    if state == State::Done && !path.is_empty() && matches!(name, "edit" | "write")
                    {
                        let mut changes = activity::Changes::default();
                        let args: Value = serde_json::from_str(&args).unwrap_or_default();
                        if let Some(patch) = event["result"]["details"]["diff"].as_str() {
                            changes.push(&path, "numbered", None, patch);
                        } else if let (Some(old), Some(new)) =
                            (args["oldText"].as_str(), args["newText"].as_str())
                        {
                            changes.edit(&path, "fragment", old, new);
                        } else {
                            changes.push(&path, "write", None, "");
                        }
                        sink.emit(changes.output(format!("{call}/changes"), state))
                            .await?;
                    }
                    meta = json!({"call_id":call});
                    activity::images(&event["result"]["content"], &mut meta);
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
        for (action, _) in dialogs.drain() {
            sink.emit(Output::Resolved(action)).await?;
        }
        let outcome = if interrupted {
            Output::End("interrupted".into(), None)
        } else if failed {
            Output::End(
                "failed".into(),
                Some("Pi 请求失败，请检查供应商配置和登录状态".into()),
            )
        } else {
            Output::End("completed".into(), None)
        };
        sink.emit(outcome).await?;
    }
}

// Pi's RPC has no list operation. Restrict metadata reads to the requested checkouts.
pub(super) fn sessions(
    dirs: &std::collections::HashSet<PathBuf>,
    cursor: Option<&str>,
) -> Result<(Vec<Value>, Value)> {
    use std::{
        env, fs,
        io::{BufRead, BufReader, Read},
        time::UNIX_EPOCH,
    };
    let home = crate::pi_config::directory().map_err(anyhow::Error::msg)?;
    let settings = crate::models::read(&home.join("settings.json"), 1024 * 1024)
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok());
    let custom = env::var_os("PI_CODING_AGENT_SESSION_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            settings
                .as_ref()?
                .get("sessionDir")?
                .as_str()
                .map(PathBuf::from)
        });
    let roots = if let Some(mut path) = custom {
        if let Ok(relative) = path.strip_prefix("~/") {
            path = std::env::home_dir()
                .context("无法读取 Pi 目录")?
                .join(relative);
        }
        ensure!(path.is_absolute(), "Pi 会话目录必须为绝对路径");
        vec![path]
    } else if dirs.is_empty() {
        fs::read_dir(home.join("sessions"))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.path())
            .collect()
    } else {
        dirs.iter()
            .map(|dir| {
                let name = dir
                    .to_string_lossy()
                    .trim_start_matches('/')
                    .replace(['/', '\\', ':'], "-");
                home.join("sessions").join(format!("--{name}--"))
            })
            .collect()
    };
    let mut files = Vec::new();
    for dir in roots {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "jsonl")
                || !entry.file_type().is_ok_and(|v| v.is_file())
            {
                continue;
            }
            let Some(modified) = entry.metadata().ok().and_then(|m| m.modified().ok()) else {
                continue;
            };
            files.push((
                modified
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64,
                path,
            ));
        }
    }
    files.sort_unstable_by(|a, b| b.cmp(a));
    let start = cursor
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or_default()
        .min(files.len());
    let end = (start + 100).min(files.len());
    let mut rows = Vec::new();
    for (modified, path) in &files[start..end] {
        let Ok(file) = fs::File::open(path) else {
            continue;
        };
        let mut lines = BufReader::new(file.take(64 * 1024)).lines();
        let Some(header) = lines
            .next()
            .and_then(Result::ok)
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        else {
            continue;
        };
        let Some(cwd) = header["cwd"].as_str() else {
            continue;
        };
        if header["type"] != "session" || (!dirs.is_empty() && !dirs.contains(Path::new(cwd))) {
            continue;
        }
        let mut row = json!({"id":path,"cwd":cwd,"updated":modified});
        for line in lines.take(24).map_while(Result::ok) {
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if v["type"] == "session_info" && v["name"].is_string() {
                row["title"] = v["name"].clone();
                break;
            }
            if v["type"] == "message" && v["message"]["role"] == "user" {
                row["preview"] = json!(visible(&v["message"]));
                break;
            }
        }
        rows.push(row);
    }
    Ok((rows, json!((end < files.len()).then(|| end.to_string()))))
}
