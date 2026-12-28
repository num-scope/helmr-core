use super::{AppServer, Input, Kind, MAX_TEXT, Output, Sink, State, items, write};
use crate::{id, ipc::frame};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{collections::HashMap, path::PathBuf, time::Duration};
use tokio::{process::Command, sync::mpsc, time::timeout};

impl AppServer {
    async fn start(path: PathBuf, cwd: &std::path::Path, profile: Option<&str>) -> Result<Self> {
        let mut command = Command::new(path);
        if let Some(profile) = profile {
            command.arg("--profile").arg(profile);
        }
        let mut server = Self::launch(command.arg("app-server").current_dir(cwd))?;
        server.request(1, "initialize", json!({
            "clientInfo":{"name":"helmr","title":"Helmr","version":env!("CARGO_PKG_VERSION")}
        })).await?;
        write(&mut server.stdin, json!({"method":"initialized"})).await?;
        Ok(server)
    }

    async fn request(&mut self, id: u64, method: &str, params: Value) -> Result<Value> {
        write(
            &mut self.stdin,
            json!({"id":id,"method":method,"params":params}),
        )
        .await?;
        loop {
            let mut msg: Value =
                serde_json::from_slice(&frame(&mut self.stdout, &mut self.buf).await?)?;
            if msg.get("method").is_some() {
                ensure!(
                    msg.get("id").is_none(),
                    "unexpected Codex request during {method}"
                );
                continue;
            }
            ensure!(
                msg["id"] == id && msg.get("error").is_none(),
                "Codex rejected {method}"
            );
            return Ok(msg["result"].take());
        }
    }
}

pub(super) async fn catalog(
    path: PathBuf,
    cwd: &std::path::Path,
    profile: Option<&str>,
) -> Result<Value> {
    let mut server = AppServer::start(path, cwd, profile).await?;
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

fn codex_options(params: &mut Value, options: &helmr_protocol::RunSettings, thread: bool) {
    let mode = options.permission_mode.as_deref().unwrap_or("read-only");
    params["approvalPolicy"] = json!(if mode == "danger-full-access" {
        "never"
    } else {
        "on-request"
    });
    if thread {
        params["sandbox"] = json!(mode);
    } else {
        let policy = match mode {
            "danger-full-access" => "dangerFullAccess",
            "workspace-write" => "workspaceWrite",
            _ => "readOnly",
        };
        params["sandboxPolicy"] = json!({"type":policy});
        if let Some(effort) = &options.effort {
            params["effort"] = json!(effort);
        }
    }
    if let Some(tier) = options.service_tier.as_deref() {
        params["serviceTier"] = if tier == "fast" {
            json!("priority")
        } else {
            Value::Null
        };
    }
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
    if let Some(reference) = resume {
        method = "thread/resume";
        params["threadId"] = json!(reference);
    }
    let (server, thread) = timeout(Duration::from_secs(30), async {
        let mut server = AppServer::start(
            path,
            std::path::Path::new(&cwd),
            model_source.as_ref().and_then(|s| s.profile.as_deref()),
        )
        .await?;
        let result = server.request(2, method, params).await?;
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
        Ok::<_, anyhow::Error>((server, thread))
    })
    .await
    .context("Codex initialization timeout")??;
    let AppServer {
        _group,
        _child,
        mut stdin,
        mut stdout,
        mut buf,
    } = server;
    sink.emit(Output::Ready(thread.clone())).await?;
    let mut turn = None::<String>;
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
            cmd=rx.recv()=>Next::Command(cmd),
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
                        let mut params = json!({"threadId":thread,"input":input,"model":model});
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
                sink.emit(Output::End("interrupted", None)).await?;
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
            let (outcome, error) = match p["turn"]["status"].as_str() {
                Some("completed") => ("completed", None),
                Some("interrupted") => ("interrupted", None),
                _ if continuing || compacting => {
                    let reason = p["turn"]["error"]["message"]
                        .as_str()
                        .unwrap_or("操作未完成，请检查 Codex 配置");
                    sink.emit(Output::Item(
                        id(),
                        Kind::Error,
                        State::Failed,
                        super::limited(reason, 512),
                        json!({}),
                    ))
                    .await?;
                    ("interrupted", None)
                }
                _ => ("failed", Some("Codex turn failed".into())),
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
            sink.emit(Output::End(outcome, error)).await?;
        } else if p["turnId"] == current {
            items::map_item(sink, method, p, current).await?;
        }
    }
}
