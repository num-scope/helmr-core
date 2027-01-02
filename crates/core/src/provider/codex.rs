use super::{AppServer, Input, Kind, MAX_TEXT, Output, Sink, State, items, write};
use crate::{id, ipc::frame};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{collections::HashMap, path::PathBuf, time::Duration};
use tokio::{process::Command, sync::mpsc, time::timeout};

#[derive(Debug)]
struct ActiveWriter;

impl std::fmt::Display for ActiveWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("此会话已在其他地方打开")
    }
}

impl AppServer {
    pub(super) async fn start(
        path: PathBuf,
        cwd: &std::path::Path,
        profile: Option<&str>,
    ) -> Result<Self> {
        let mut command = Command::new(path);
        if let Some(profile) = profile {
            command.arg("--profile").arg(profile);
        }
        let mut server = Self::launch(command.arg("app-server").current_dir(cwd))?;
        server.request(1, "initialize", json!({
            "clientInfo":{"name":"helmr","title":"Helmr","version":env!("CARGO_PKG_VERSION")},
            "capabilities":{"experimentalApi":true}
        })).await?;
        write(&mut server.stdin, json!({"method":"initialized"})).await?;
        Ok(server)
    }

    pub(super) async fn request(&mut self, id: u64, method: &str, params: Value) -> Result<Value> {
        write(
            &mut self.stdin,
            json!({"id":id,"method":method,"params":params}),
        )
        .await?;
        loop {
            let mut msg: Value = if method == "thread/turns/list" {
                super::history::codex(&mut self.stdout).await?
            } else {
                serde_json::from_slice(
                    &crate::ipc::bounded_frame(&mut self.stdout, &mut self.buf, 32 * 1024 * 1024)
                        .await?,
                )?
            };
            if msg.get("method").is_some() {
                ensure!(
                    msg.get("id").is_none(),
                    "unexpected Codex request during {method}"
                );
                continue;
            }
            ensure!(msg["id"] == id, "unexpected Codex response during {method}");
            if !msg["error"].is_null() {
                let error = &msg["error"];
                let message = error["message"].as_str().unwrap_or_default().trim();
                if method == "thread/resume"
                    && error["code"] == -32600
                    && message.ends_with("already has an active writer")
                {
                    return Err(anyhow::Error::msg(ActiveWriter));
                }
                if !message.is_empty() {
                    bail!("Codex rejected {method}: {}", super::limited(message, 512));
                }
                bail!("Codex rejected {method}");
            }
            return Ok(msg["result"].take());
        }
    }
}

pub(super) async fn models(
    path: PathBuf,
    cwd: &std::path::Path,
) -> Result<Vec<helmr_protocol::ModelOption>> {
    let mut server = AppServer::start(path, cwd, None).await?;
    let mut rows = Vec::new();
    let mut cursor = Value::Null;
    for page in 0..8 {
        let data = server
            .request(2 + page, "model/list", json!({"limit":100,"cursor":cursor}))
            .await?;
        for item in data["data"].as_array().context("invalid Codex catalog")? {
            if item["hidden"] == true {
                continue;
            }
            let Some(id) = item["model"].as_str().or_else(|| item["id"].as_str()) else {
                continue;
            };
            let Some(mut row) =
                crate::models::live_model("codex", "openai", id, &item["displayName"])
            else {
                continue;
            };
            row.current = item["isDefault"] == true;
            row.controls = crate::codex_config::live_controls(item);
            rows.push(row);
            ensure!(rows.len() <= 512, "Codex 模型列表过长");
        }
        let Some(next) = data["nextCursor"].as_str().filter(|s| !s.is_empty()) else {
            return Ok(rows);
        };
        cursor = json!(next);
    }
    bail!("Codex 模型列表分页异常")
}

pub(super) async fn catalog(
    path: PathBuf,
    cwd: &std::path::Path,
    profile: Option<&str>,
) -> Result<Value> {
    let dir = tempfile::tempdir()?;
    let mut server = AppServer::start(path, dir.path(), profile).await?;
    let mut result = server
        .request(2, "skills/list", json!({"cwds":[cwd]}))
        .await?;
    result
        .pointer_mut("/data/0/skills")
        .map(Value::take)
        .context("missing Codex skills")
}

pub(crate) fn review(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("/review")?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim())
}

// Thread creation uses a sandbox name, while turns and settings use a policy.
fn sandbox_kind(name: &str) -> &'static str {
    match name {
        "danger-full-access" => "dangerFullAccess",
        "workspace-write" => "workspaceWrite",
        _ => "readOnly",
    }
}

fn codex_options(params: &mut Value, options: &helmr_protocol::RunSettings, thread: bool) {
    let mode = options.permission_mode.as_deref().unwrap_or("read-only");
    // Omit all overrides for native mode. Older sessions without a mode stay read-only.
    if mode != "native" {
        let sandbox = match mode {
            "danger-full-access" | "workspace-write" => mode,
            "auto-review" => "workspace-write",
            _ => "read-only",
        };
        params["approvalPolicy"] = json!(if mode == "danger-full-access" {
            "never"
        } else {
            "on-request"
        });
        params["approvalsReviewer"] = json!(if mode == "auto-review" {
            "auto_review"
        } else {
            "user"
        });
        if thread {
            params["sandbox"] = json!(sandbox);
        } else {
            params["sandboxPolicy"] = json!({"type":sandbox_kind(sandbox)});
        }
    }
    if !thread && let Some(effort) = &options.effort {
        params["effort"] = json!(effort);
    }
    if let Some(tier) = options.service_tier.as_deref() {
        params["serviceTier"] = if tier == "fast" {
            json!("priority")
        } else {
            Value::Null
        };
    }
}

// A resumed thread retains its last overrides when permission fields are omitted.
// Resolve project defaults through Codex itself without persisting a new thread.
async fn native_permissions(server: &mut AppServer, params: &mut Value) -> Result<()> {
    let mut start = json!({"cwd":params["cwd"],"ephemeral":true});
    for key in ["model", "modelProvider"] {
        if !params[key].is_null() {
            start[key] = params[key].clone();
        }
    }
    let defaults = server.request(3, "thread/start", start).await?;
    let id = defaults["thread"]["id"]
        .as_str()
        .context("无法读取 Codex 默认权限")?;
    server
        .request(4, "thread/unsubscribe", json!({"threadId":id}))
        .await?;
    ensure!(
        !defaults["approvalPolicy"].is_null(),
        "无法确认 Codex 审批策略"
    );
    params["approvalPolicy"] = defaults["approvalPolicy"].clone();
    params["approvalsReviewer"] = defaults["approvalsReviewer"].clone();
    if let Some(profile) = defaults["activePermissionProfile"]["id"].as_str() {
        params["permissions"] = json!(profile);
    } else {
        params["sandbox"] = json!(match defaults["sandbox"]["type"].as_str() {
            Some("readOnly") => "read-only",
            Some("workspaceWrite") => "workspace-write",
            Some("dangerFullAccess") => "danger-full-access",
            _ => bail!("无法确认 Codex 沙箱配置，请手动选择权限"),
        });
    }
    Ok(())
}

async fn confirm_permissions(
    server: &mut AppServer,
    thread: &str,
    params: &Value,
    result: &Value,
) -> Result<()> {
    let policy = &params["approvalPolicy"];
    if policy.is_null() {
        // A new native thread uses the project's own settings.
        return Ok(());
    }
    let reviewer = &params["approvalsReviewer"];
    let profile = &params["permissions"];
    let sandbox = params["sandbox"].as_str().map(sandbox_kind);
    let verify = |reply: &Value| -> Result<()> {
        ensure!(
            reply["approvalPolicy"] == *policy,
            "Codex 未应用所选审批策略，未发送消息"
        );
        let approved = &reply["approvalsReviewer"];
        ensure!(
            reviewer.is_null()
                || approved == reviewer
                || (reviewer == "user" && approved.is_null())
                || (reviewer == "auto_review" && approved == "guardian_subagent"),
            "Codex 未确认所选审批方式，请升级 Codex 或更改权限"
        );
        if let Some(kind) = sandbox {
            ensure!(
                reply["sandbox"]["type"] == kind,
                "Codex 未应用所选沙箱，未发送消息"
            );
        } else {
            ensure!(
                profile.is_string() && reply["activePermissionProfile"]["id"] == *profile,
                "Codex 未恢复项目权限配置，未发送消息"
            );
        }
        Ok(())
    };
    if verify(result).is_ok() {
        return Ok(());
    }

    // Rejoining a loaded thread can ignore resume overrides. An update only
    // acknowledges the request, so read back the same thread before sending.
    let mut update = json!({
        "threadId":thread, "approvalPolicy":policy, "approvalsReviewer":reviewer
    });
    if let Some(kind) = sandbox {
        update["sandboxPolicy"] = json!({"type":kind});
    } else {
        update["permissions"] = profile.clone();
    }
    server
        .request(5, "thread/settings/update", update)
        .await
        .context("Codex 无法应用所选权限，请检查版本和权限配置，未发送消息")?;
    let actual = server
        .request(
            6,
            "thread/resume",
            json!({"threadId":thread,"excludeTurns":true}),
        )
        .await
        .context("无法核对 Codex 会话权限，未发送消息")?;
    ensure!(actual["thread"]["id"] == thread, "Codex 返回了其他会话");
    verify(&actual)
}

fn turn_input(text: String, paths: Vec<String>) -> Vec<Value> {
    let mut input = Vec::new();
    for path in paths {
        if helmr_protocol::image_path(&path) {
            input.push(json!({"type":"localImage","path":path}));
        } else {
            // Codex reads local file references within its own sandbox.
            input.push(json!({"type":"text","text":format!("Attached file: {path:?}\n"),"text_elements":[]}));
        }
    }
    if !text.is_empty() {
        input.push(json!({"type":"text","text":text,"text_elements":[]}));
    }
    input
}

fn turn_error_message(error: &Value) -> Option<String> {
    error["message"]
        .as_str()
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .map(|message| super::limited(message, 512))
}

async fn import_history(server: &mut AppServer, sink: &Sink, thread: &str) -> Result<()> {
    let mut cursor = Value::Null;
    loop {
        let page = server
            .request(
                3,
                "thread/turns/list",
                json!({
                    "threadId":thread,"cursor":cursor,"limit":8,"deferImages":true,
                    "sortDirection":"asc","itemsView":"full"
                }),
            )
            .await?;
        let turns = page["data"].as_array().context("无法读取 Codex 历史对话")?;
        sink.emit(Output::Transcript(super::native::codex_messages(turns)))
            .await?;
        if page["nextCursor"].is_null() || page["nextCursor"] == cursor {
            break;
        }
        cursor = page["nextCursor"].clone();
    }
    Ok(())
}

pub(super) async fn run(
    sink: &Sink,
    mut rx: mpsc::Receiver<Input>,
    path: PathBuf,
    summary: helmr_protocol::Summary,
    instructions: Option<String>,
    resume: Option<String>,
) -> Result<()> {
    let helmr_protocol::Summary {
        cwd,
        mut model,
        mut settings,
        model_source,
        ..
    } = summary;
    let mut method = "thread/start";
    let mut params = json!({"cwd":cwd});
    codex_options(&mut params, &settings, true);
    if let Some(model) = &model {
        params["model"] = json!(model);
    }
    if let Some(source) = &model_source {
        params["modelProvider"] = json!(source.model_provider);
    }
    if let Some(instructions) = instructions {
        params["developerInstructions"] = json!(instructions);
    }
    if let Some(reference) = sink.fork_from.as_ref().or(resume.as_ref()) {
        method = if sink.fork_from.is_some() {
            params["deferGoalContinuation"] = json!(true);
            "thread/fork"
        } else {
            "thread/resume"
        };
        params["threadId"] = json!(reference);
        params["excludeTurns"] = json!(true);
    }
    let connection = timeout(Duration::from_secs(30), async {
        let mut server = AppServer::start(
            path,
            std::path::Path::new(&cwd),
            model_source.as_ref().and_then(|s| s.profile.as_deref()),
        )
        .await?;
        sink.emit(Output::Process(server._child.id().context("Codex exited")?))
            .await?;
        if method != "thread/start" && settings.permission_mode.as_deref() == Some("native") {
            native_permissions(&mut server, &mut params).await?;
        }
        let result = match server.request(2, method, params.clone()).await {
            Err(e) if e.is::<ActiveWriter>() => {
                if sink.importing {
                    let thread = resume.as_deref().context("invalid thread id")?;
                    import_history(&mut server, sink, thread).await?;
                }
                sink.emit(Output::OpenElsewhere).await?;
                return Ok(None);
            }
            result => result?,
        };
        if let (Some(expected), Some(actual)) = (&model, result["model"].as_str()) {
            ensure!(
                expected == actual,
                "Codex 返回的模型与选择不一致，未发送消息"
            );
        }
        if let Some(source) = &model_source
            && let Some(actual) = result["modelProvider"]
                .as_str()
                .or_else(|| result["thread"]["modelProvider"].as_str())
        {
            ensure!(
                actual == source.model_provider,
                "Codex 返回的供应商与所选配置不符"
            );
        }
        let thread = result["thread"]["id"]
            .as_str()
            .context("invalid thread id")?
            .to_owned();
        ensure!(
            resume.as_ref().is_none_or(|id| id == &thread),
            "Codex 返回了其他会话"
        );
        ensure!(
            !thread.is_empty() && sink.fork_from.as_ref() != Some(&thread),
            "Codex 未创建独立的聊天分支"
        );
        confirm_permissions(&mut server, &thread, &params, &result).await?;
        if sink.importing {
            let turns = result["thread"]["turns"]
                .as_array()
                .filter(|t| !t.is_empty());
            if let Some(turns) = turns {
                sink.emit(Output::Transcript(super::native::codex_messages(turns)))
                    .await?;
            } else {
                import_history(&mut server, sink, &thread).await?;
            }
        }
        Ok::<_, anyhow::Error>(Some((server, thread)))
    })
    .await
    .context("Codex initialization timeout")??;
    let Some((server, thread)) = connection else {
        return Ok(());
    };
    let AppServer {
        _group,
        _child,
        mut stdin,
        mut stdout,
        mut buf,
    } = server;
    sink.ready(&thread).await?;
    let mut turn = None::<String>;
    let mut turn_diff = None;
    let mut notified_error = None;
    let mut interrupt = false;
    let mut requests = HashMap::<String, (Value, bool)>::new();
    let mut starting = None;
    let mut compacting = false;
    let mut continuing = false;
    let mut number = 2u64;
    loop {
        if interrupt && let Some(current) = &turn {
            interrupt = false;
            number += 1;
            write(
                &mut stdin,
                json!({"id":number,"method":"turn/interrupt",
                "params":{"threadId":thread,"turnId":current}}),
            )
            .await?;
        }
        enum Next {
            Command(Option<Input>),
            Line(Vec<u8>),
        }
        let next = tokio::select! {
            // A steer must be addressed to Codex's turn ID, including during startup.
            cmd=rx.recv(), if starting.is_none()=>Next::Command(cmd),
            line=frame(&mut stdout,&mut buf)=>Next::Line(line?),
        };
        let line = match next {
            Next::Line(line) => line,
            Next::Command(cmd) => {
                match cmd {
                    Some(Input::Start(text, paths, options)) => {
                        ensure!(
                            starting.is_none() && turn.is_none(),
                            "overlapping Codex turns"
                        );
                        let reset_tier = options.as_ref().is_some_and(|opt| {
                            settings.service_tier.is_some() && opt.settings.service_tier.is_none()
                        });
                        if let Some(options) = options {
                            model = Some(options.model);
                            settings = options.settings;
                        }
                        number += 1;
                        starting = Some(number);
                        if text.trim() == "/compact" {
                            compacting = true;
                            write(
                                &mut stdin,
                                json!({"id":number,"method":"thread/compact/start",
                                "params":{"threadId":thread}}),
                            )
                            .await?;
                            continue;
                        }
                        if let Some(instructions) = review(&text) {
                            let target = if instructions.is_empty() {
                                json!({"type":"uncommittedChanges"})
                            } else {
                                json!({"type":"custom","instructions":instructions})
                            };
                            write(
                                &mut stdin,
                                json!({"id":number,"method":"review/start",
                                "params":{"threadId":thread,"target":target}}),
                            )
                            .await?;
                            continue;
                        }
                        let input = turn_input(text, paths);
                        let mut params =
                            json!({"threadId":thread,"input":input,"model":model,"summary":"auto"});
                        codex_options(&mut params, &settings, false);
                        if reset_tier {
                            params["serviceTier"] = Value::Null;
                        }
                        write(
                            &mut stdin,
                            json!({"id":number,"method":"turn/start","params":params}),
                        )
                        .await?;
                    }
                    Some(Input::Steer(item, text, paths)) => {
                        if let Some(current) = turn.as_ref().filter(|_| !compacting) {
                            write(
                                &mut stdin,
                                json!({
                                    "id":format!("steer:{item}"), "method":"turn/steer",
                                    "params":{"threadId":thread, "expectedTurnId":current,
                                        "input":turn_input(text,paths)}
                                }),
                            )
                            .await?;
                        } else {
                            sink.emit(Output::Steered(item, false)).await?;
                        }
                    }
                    Some(Input::Interrupt) => {
                        if starting.is_some() || turn.is_some() {
                            interrupt = true;
                        }
                    }
                    Some(Input::Answer(key, value)) => {
                        if let Some((rpc_id, question)) = requests.remove(&key) {
                            let result = if question {
                                json!({"answers":value})
                            } else {
                                json!({"decision":value})
                            };
                            write(&mut stdin, json!({"id":rpc_id,"result":result})).await?;
                        }
                    }
                    None => return Ok(()),
                }
                continue;
            }
        };
        let msg: Value = serde_json::from_slice(&line).context("invalid Codex frame")?;
        if msg.get("method").is_none()
            && let Some(item) = msg["id"].as_str().and_then(|s| s.strip_prefix("steer:"))
        {
            let accepted = msg.get("error").is_none()
                && turn.as_ref().is_some_and(|t| msg["result"]["turnId"] == *t);
            sink.emit(Output::Steered(item.into(), accepted)).await?;
            continue;
        }
        if compacting
            && msg.get("method").is_none()
            && starting.is_some()
            && msg["id"].as_u64() == starting
        {
            // An empty acknowledgement is followed by actual turn notifications.
            if let Some(error) = msg.get("error") {
                compacting = false;
                starting = None;
                interrupt = false;
                let message = error["message"].as_str().unwrap_or("Codex 未能压缩上下文");
                sink.emit(Output::Item(
                    id(),
                    Kind::Error,
                    State::Failed,
                    super::limited(message, 512),
                    json!({}),
                ))
                .await?;
                sink.emit(Output::End("interrupted".into(), None)).await?;
            }
            continue;
        }
        if msg.get("error").is_some() {
            bail!("Codex rejected request");
        }
        let Some(method) = msg["method"].as_str() else {
            if starting.is_some() && msg["id"].as_u64() == starting {
                turn = Some(
                    msg["result"]["turn"]["id"]
                        .as_str()
                        .context("missing turn id")?
                        .into(),
                );
                starting = None;
            }
            continue;
        };
        let p = &msg["params"];
        if msg.get("id").is_some() {
            let question = method == "item/tool/requestUserInput";
            if (question
                || matches!(
                    method,
                    "item/commandExecution/requestApproval" | "item/fileChange/requestApproval"
                ))
                && p["threadId"] == thread
                && turn.as_deref().is_some_and(|t| p["turnId"] == t)
                && p.to_string().len() <= MAX_TEXT
                && (!question || super::valid_questions(&p["questions"]))
            {
                let key = id();
                requests.insert(key.clone(), (msg["id"].clone(), question));
                let kind = if question {
                    Kind::Question
                } else {
                    Kind::Approval
                };
                let mut meta = json!({"method":method,"detail":p});
                if question {
                    meta["questions"] = p["questions"].clone();
                    meta["blocking"] = json!(p["isBlocking"] != false);
                } else {
                    meta["options"] = json!(["accept", "decline"]);
                }
                sink.emit(Output::Item(key, kind, State::Pending, String::new(), meta))
                    .await?;
            } else {
                write(
                    &mut stdin,
                    json!({"id":msg["id"],"error":{"code":-32601,"message":"unsupported request"}}),
                )
                .await?;
            }
            continue;
        }
        if p["threadId"] != thread {
            continue;
        }
        if method == "serverRequest/resolved" {
            let key = requests
                .iter()
                .find(|(_, v)| v.0 == p["requestId"])
                .map(|(k, _)| k.clone());
            if let Some(key) = key {
                requests.remove(&key);
                sink.emit(Output::Resolved(key)).await?;
            }
            continue;
        }
        if method == "turn/started" && turn.is_none() {
            turn_diff = None;
            if starting.is_none() {
                continuing = true;
                sink.emit(Output::Continuation).await?;
            }
            turn = p["turn"]["id"].as_str().map(String::from);
            starting = None;
        }
        let Some(current) = turn.as_deref() else {
            continue;
        };
        if method == "turn/completed" && p["turn"]["id"] == current {
            if let Some((diff, truncated)) = turn_diff.take() {
                sink.emit(Output::Item(
                    format!("{current}/@review"),
                    Kind::Diff,
                    State::Done,
                    diff,
                    json!({"title":"本轮变更","aggregate":true,"truncated":truncated}),
                ))
                .await?;
            }
            // A terminal error notification can carry the only reason for this turn.
            let reason = turn_error_message(&p["turn"]["error"]).or(notified_error.take());
            let (outcome, error) = match p["turn"]["status"].as_str() {
                Some("completed") => ("completed", None),
                Some("interrupted") => ("interrupted", None),
                _ if continuing || compacting => {
                    sink.emit(Output::Item(
                        id(),
                        Kind::Error,
                        State::Failed,
                        reason.unwrap_or_else(|| "操作未完成，请检查 Codex 配置".into()),
                        json!({}),
                    ))
                    .await?;
                    ("interrupted", None)
                }
                _ => (
                    "failed",
                    Some(reason.unwrap_or_else(|| "Codex turn failed".into())),
                ),
            };
            if compacting && outcome == "completed" {
                sink.emit(Output::Item(
                    id(),
                    Kind::Notice,
                    State::Done,
                    "上下文已压缩，聊天记录已保留".into(),
                    json!({}),
                ))
                .await?;
            }
            compacting = false;
            continuing = false;
            turn = None;
            interrupt = false;
            requests.clear();
            sink.emit(Output::End(outcome.into(), error)).await?;
        } else if p["turnId"] == current && method == "error" {
            if p["willRetry"] == false
                && let Some(message) = turn_error_message(&p["error"])
            {
                notified_error = Some(message);
            }
        } else if p["turnId"] == current && method == "turn/diff/updated" {
            // The notification replaces the previous turn diff, including a full revert.
            if let Some(diff) = p["diff"].as_str() {
                turn_diff = Some((super::limited(diff, MAX_TEXT), diff.len() > MAX_TEXT));
            }
        } else if p["turnId"] == current {
            items::map_item(sink, method, p, current).await?;
        }
    }
}
