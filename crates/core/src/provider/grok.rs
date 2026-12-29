//! Grok Build's stdio ACP transport. The CLI owns auth, tools and session history.
use super::{AppServer, Input, Output, Sink, activity, attachments, limited, write};
use crate::{id, ipc::bounded_frame};
use anyhow::{Context, Result, bail, ensure};
use helmr_protocol::{Kind, MAX_TEXT, State, Summary};
use serde_json::{Value, json};
use std::{collections::HashMap, path::PathBuf, time::Duration};
use tokio::{process::Command, sync::mpsc, time::timeout};

pub(super) async fn skills(path: PathBuf, cwd: &std::path::Path) -> Result<Value> {
    let mut server = AppServer::launch(
        Command::new(path)
            .current_dir(cwd)
            .args(["inspect", "--json"]),
    )?;
    let mut output = Vec::new();
    use tokio::io::AsyncReadExt;
    (&mut server.stdout)
        .take(helmr_protocol::MAX_FRAME as u64)
        .read_to_end(&mut output)
        .await?;
    let mut result: Value = serde_json::from_slice(&output)?;
    result
        .get_mut("skills")
        .map(Value::take)
        .context("missing Grok skills")
}

pub(super) async fn sessions(
    path: PathBuf,
    cwd: &std::path::Path,
    filter: Option<&str>,
    cursor: Option<String>,
) -> Result<(Vec<Value>, Value)> {
    let mut server = AppServer::launch(Command::new(path).current_dir(cwd).args([
        "agent",
        "--no-leader",
        "stdio",
    ]))?;
    let hello = request(
        &mut server,
        None,
        1,
        "initialize",
        json!({"protocolVersion":1,"clientCapabilities":{}}),
    )
    .await?;
    ensure!(
        hello["agentCapabilities"]["loadSession"] == true
            && hello["agentCapabilities"]["sessionCapabilities"]["list"].is_object(),
        "Grok 未提供历史会话列表"
    );
    let mut result = request(
        &mut server,
        None,
        2,
        "session/list",
        json!({"cursor":cursor,"cwd":filter}),
    )
    .await?;
    let rows = result["sessions"]
        .as_array_mut()
        .context("Grok 未返回会话列表")?;
    for row in rows.iter_mut() {
        if let Some(date) = row["updatedAt"].as_str()
            && let Ok(time) =
                time::OffsetDateTime::parse(date, &time::format_description::well_known::Rfc3339)
        {
            row["updated"] = json!(time.unix_timestamp_nanos() / 1_000_000);
        }
    }
    Ok((std::mem::take(rows), result["nextCursor"].take()))
}

async fn read(server: &mut AppServer, sink: Option<&Sink>) -> Result<Value> {
    let line = bounded_frame(&mut server.stdout, &mut server.buf, 28 * 1024 * 1024)
        .await
        .context("Grok 连接已断开")?;
    let msg: Value = serde_json::from_slice(&line).context("Grok 返回了无效的 ACP 消息")?;
    // The first list can arrive before the session/new response, and before any turn.
    let update = &msg["params"]["update"];
    if msg["method"] == "session/update"
        && let Some(sink) = sink
        && update["sessionUpdate"] == "available_commands_update"
        && let Some(list) = update["availableCommands"].as_array()
    {
        let commands = list
            .iter()
            .filter_map(|entry| super::driver::command(entry, '/', false))
            .take(1024)
            .collect();
        sink.emit(Output::Commands(commands)).await?;
    }
    Ok(msg)
}

async fn request(
    server: &mut AppServer,
    sink: Option<&Sink>,
    n: u64,
    method: &str,
    params: Value,
) -> Result<Value> {
    write(
        &mut server.stdin,
        json!({"jsonrpc":"2.0","id":n,"method":method,"params":params}),
    )
    .await?;
    let mut transcript = Vec::<(Kind, String)>::new();
    loop {
        let mut msg = read(server, sink).await?;
        if method == "session/load"
            && sink.is_some_and(|s| s.importing)
            && msg["method"] == "session/update"
            && msg["params"]["sessionId"] == params["sessionId"]
        {
            let update = &msg["params"]["update"];
            let kind = match update["sessionUpdate"].as_str() {
                Some("user_message_chunk") => Some(Kind::User),
                Some("agent_message_chunk") => Some(Kind::Assistant),
                _ => None,
            };
            if let Some(kind) = kind
                && update["content"]["type"] == "text"
                && let Some(text) = update["content"]["text"].as_str()
            {
                if let Some((_, last)) = transcript.last_mut().filter(|(k, _)| *k == kind) {
                    if last.len() < MAX_TEXT {
                        last.push_str(&limited(text, MAX_TEXT - last.len()));
                    }
                } else {
                    transcript.push((kind, limited(text, MAX_TEXT)));
                }
            }
        }
        if msg.get("method").is_some() {
            if msg.get("id").is_some() {
                unsupported(server, &msg).await?;
            }
            continue;
        }
        ensure!(
            msg["id"] == n && msg.get("error").is_none(),
            "Grok 无法完成 {method}，请检查本机登录状态及模型配置"
        );
        if let Some(sink) = sink
            && !transcript.is_empty()
        {
            sink.emit(Output::Transcript(transcript)).await?;
        }
        return Ok(msg["result"].take());
    }
}

async fn unsupported(server: &mut AppServer, msg: &Value) -> Result<()> {
    write(&mut server.stdin,json!({"jsonrpc":"2.0","id":msg["id"],"error":{"code":-32601,"message":"Unsupported ACP request"}})).await
}

struct Permission {
    request: Value,
    allow: String,
    reject: Option<String>,
}

impl Permission {
    fn parse(msg: &Value) -> Option<Self> {
        let p = &msg["params"];
        let options = p["options"].as_array()?;
        let option = |kind: &str| {
            options.iter().find(|v| v["kind"] == kind)?["optionId"]
                .as_str()
                .map(String::from)
        };
        if p["toolCall"].to_string().len() > MAX_TEXT {
            return None;
        }
        Some(Self {
            request: msg["id"].clone(),
            allow: option("allow_once")?,
            reject: option("reject_once"),
        })
    }

    async fn answer(self, server: &mut AppServer, allow: bool) -> Result<()> {
        let choice = if allow { Some(self.allow) } else { self.reject };
        let outcome = match choice {
            Some(option) => json!({"outcome":"selected","optionId":option}),
            None => json!({"outcome":"cancelled"}),
        };
        write(
            &mut server.stdin,
            json!({"jsonrpc":"2.0","id":self.request,"result":{"outcome":outcome}}),
        )
        .await
    }
}

struct Interview {
    request: Value,
    call: Option<String>,
    questions: Value,
}

impl Interview {
    fn parse(msg: &Value) -> Option<Self> {
        let params = &msg["params"];
        if params.to_string().len() > MAX_TEXT {
            return None;
        }
        // Grok keys the response by the exact question text, even when it supplies IDs.
        let mut questions = params["questions"].clone();
        for q in questions.as_array_mut()? {
            let title = q["question"].as_str()?.to_owned();
            q["id"] = json!(title);
            q["multiSelect"] = json!(q["multiSelect"] == true || q["multi_select"] == true);
            q["isOther"] = json!(true);
        }
        super::valid_questions(&questions).then(|| Self {
            request: msg["id"].clone(),
            call: params["toolCallId"].as_str().map(String::from),
            questions,
        })
    }

    async fn answer(self, server: &mut AppServer, reply: Option<Value>) -> Result<()> {
        let mut result = json!({"outcome":"cancelled"});
        if let Some(reply) = reply {
            result = json!({"outcome":"accepted","answers":{}});
            for q in self.questions.as_array().unwrap() {
                let key = q["id"].as_str().unwrap();
                let field = &reply[key];
                let mut labels = vec![];
                let mut notes = vec![];
                for value in field["answers"].as_array().into_iter().flatten() {
                    let option = q["options"]
                        .as_array()
                        .and_then(|opts| opts.iter().find(|o| o["label"] == *value));
                    if let Some(option) = option {
                        labels.push(value.clone());
                        if q["multiSelect"] != true && option["preview"].is_string() {
                            result["annotations"][key]["preview"] = option["preview"].clone();
                        }
                    } else if let Some(text) = value.as_str() {
                        notes.push(text);
                    }
                }
                if labels.is_empty() {
                    labels.push(json!("Other"));
                }
                result["answers"][key] = labels.into();
                if !notes.is_empty() {
                    result["annotations"][key]["notes"] = json!(notes.join("\n"));
                }
            }
        }
        write(
            &mut server.stdin,
            json!({"jsonrpc":"2.0","id":self.request,"result":result}),
        )
        .await
    }
}

struct Call {
    id: String,
    title: String,
    kind: String,
    args: String,
    path: String,
    changes: Option<activity::Changes>,
}

#[derive(Default)]
struct Turn {
    progress: activity::Progress,
    message: Option<String>,
    plan: Option<String>,
    calls: HashMap<String, Call>,
    permissions: HashMap<String, Permission>,
    interviews: HashMap<String, Interview>,
    stopping: bool,
}

impl Turn {
    async fn finish_text(&mut self, sink: &Sink, phase: &str) -> Result<()> {
        if let Some(key) = self.message.take() {
            sink.emit(Output::Item(
                key,
                Kind::Assistant,
                State::Done,
                String::new(),
                json!({"phase":phase}),
            ))
            .await?;
        }
        Ok(())
    }
    async fn update(&mut self, sink: &Sink, u: &Value) -> Result<()> {
        if u["sessionUpdate"] == "agent_thought_chunk" {
            return self.progress.start(sink).await;
        }
        self.progress.finish(sink).await?;
        match u["sessionUpdate"].as_str().unwrap_or("") {
            "agent_message_chunk" if u["content"]["type"] == "text" => {
                if let Some(delta) = u["content"]["text"].as_str().filter(|s| !s.is_empty()) {
                    sink.emit(Output::Delta(
                        self.message.get_or_insert_with(id).clone(),
                        Kind::Assistant,
                        delta.into(),
                    ))
                    .await?;
                }
            }
            "plan" => {
                sink.emit(activity::plan(
                    self.plan.get_or_insert_with(id).clone(),
                    &u["entries"],
                    "",
                ))
                .await?;
            }
            "tool_call" | "tool_call_update" => {
                let Some(key) = u["toolCallId"].as_str() else {
                    return Ok(());
                };
                self.finish_text(sink, "commentary").await?;
                let call = self.calls.entry(key.into()).or_insert_with(|| Call {
                    id: id(),
                    title: "Grok".into(),
                    kind: String::new(),
                    args: String::new(),
                    path: String::new(),
                    changes: None,
                });
                if let Some(name) = u["title"].as_str() {
                    call.title = limited(name, 256);
                }
                if let Some(kind) = u["kind"].as_str() {
                    call.kind = limited(kind, 64);
                }
                if !u["rawInput"].is_null() {
                    call.args = activity::arguments(&u["rawInput"]);
                }
                if let Some(path) = u["locations"][0]["path"].as_str() {
                    call.path = limited(path, 1024);
                }
                if let Some(changes) = activity::Changes::from_acp(&u["content"]) {
                    call.changes = Some(changes);
                }
                let state = match u["status"].as_str() {
                    Some("completed") => State::Done,
                    Some("failed") => State::Failed,
                    _ => State::Streaming,
                };
                let meta = json!({"call_id":call.id,"title":call.title,"activity":call.kind,"path":call.path,"type":"acp"});
                sink.emit(Output::Item(
                    call.id.clone(),
                    Kind::ToolCall,
                    state,
                    call.args.clone(),
                    meta,
                ))
                .await?;
                if state == State::Done
                    && let Some(changes) = call.changes.take()
                {
                    sink.emit(changes.output(format!("{}/changes", call.id), state))
                        .await?;
                }
                let mut meta = json!({"call_id":call.id});
                activity::images(&u["content"], &mut meta);
                let text = u["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|v| v["type"] == "content" && v["content"]["type"] == "text")
                    .filter_map(|v| v["content"]["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                if !text.is_empty()
                    || meta.get("attachments").is_some()
                    || meta["images_omitted"] == true
                {
                    sink.emit(Output::Item(
                        format!("{}/result", call.id),
                        Kind::ToolResult,
                        state,
                        limited(&text, MAX_TEXT),
                        meta,
                    ))
                    .await?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

pub(super) async fn run(
    sink: &Sink,
    mut rx: mpsc::Receiver<Input>,
    path: PathBuf,
    summary: Summary,
    instructions: Option<String>,
    resume: Option<String>,
) -> Result<()> {
    let source = summary.model_source.context("未指定 Grok 模型")?;
    let mut key = source.model_provider;
    let mut cmd = Command::new(path);
    let approve = summary.settings.permission_mode.as_deref() == Some("always-approve");
    cmd.current_dir(&summary.cwd)
        .args(["agent", "--no-leader", "--model", &key]);
    if approve {
        cmd.arg("--always-approve");
    }
    if let Some(effort) = &summary.settings.effort {
        cmd.arg("--reasoning-effort").arg(effort);
    }
    let auto = summary.settings.permission_mode.as_deref() == Some("auto");
    cmd.arg("stdio");
    let mut server = AppServer::launch(&mut cmd)?;
    sink.emit(Output::Process(server._child.id().context("Grok exited")?))
        .await?;
    let session=timeout(Duration::from_secs(30),async{
        let hello=request(&mut server,Some(sink),1,"initialize",json!({"protocolVersion":1,"clientCapabilities":{},"_meta":{"startupHints":{"nonInteractive":false}},"clientInfo":{"name":"helmr","version":env!("CARGO_PKG_VERSION")}})).await?;
        ensure!(hello["protocolVersion"]==1,"Grok ACP 版本不兼容");
        let mut params=json!({"cwd":summary.cwd,"mcpServers":[]});
        if summary.settings.permission_mode.as_deref() != Some("native") {
            params["_meta"]=json!({"yoloMode":approve,"autoMode":auto});
        }
        let method=if let Some(s)=&resume{
            params["sessionId"]=json!(s);
            "session/load"
        }else{
            if let Some(rules)=instructions{params["_meta"]["rules"]=json!(rules);}
            "session/new"
        };
        let state=request(&mut server,Some(sink),2,method,params).await?;
        let selected=state["models"]["currentModelId"].as_str().or_else(||{
            state["configOptions"].as_array()?.iter().find(|o|o["id"]=="model")?["currentValue"].as_str()
        });
        ensure!(selected==Some(key.as_str()),"Grok 实际使用的模型与选择不一致，未发送消息");
        if let Some(effort)=&summary.settings.effort {
            ensure!(state["configOptions"].as_array().is_some_and(|list|list.iter().any(|v|v["id"]=="reasoning_effort" && v["currentValue"]==*effort)),"Grok 未确认所选思考强度，未发送消息");
        }
        let session=resume.or_else(||state["sessionId"].as_str().map(String::from)).context("Grok 未返回会话 ID")?;
        Ok::<_,anyhow::Error>(session)
    }).await.context("Grok 启动超时")??;
    sink.ready(&session).await?;
    let mut turn = None::<Turn>;
    let mut n = 2u64;
    loop {
        let msg = tokio::select! {
            cmd=rx.recv()=>{
                match cmd{
                    None=>return Ok(()),
                    Some(Input::Start(text,paths,options))=>{
                        ensure!(turn.is_none(),"上一轮 Grok 对话尚未结束");
                        if let Some(next)=options {
                        let target=next.source.model_provider;
                        for (name,value) in [("model",(target!=key).then_some(&target)),("reasoning_effort",next.settings.effort.as_ref())] {
                            let Some(value)=value else {continue};
                            n+=1;
                            let params=json!({"sessionId":session,"configId":name,"value":{"value":value}});
                            let result=timeout(Duration::from_secs(30),request(&mut server,Some(sink),n,"session/set_config_option",params)).await.context("Grok 应用配置超时")??;
                            ensure!(result["configOptions"].as_array().is_some_and(|list|list.iter().any(|v|v["id"]==name && v["currentValue"]==*value)),"Grok 未确认所选模型或思考强度，未发送消息");
                        }
                        key=target;
                    }
                    let (text,mut prompt)=tokio::task::spawn_blocking(move||attachments(text,paths)).await??;
                        if !text.is_empty(){prompt.insert(0,json!({"type":"text","text":text}));}
                        n+=1;
                        write(&mut server.stdin,json!({"jsonrpc":"2.0","id":n,"method":"session/prompt","params":{"sessionId":session,"prompt":prompt}})).await?;
                        turn=Some(Turn::default());
                    }
                    Some(Input::Steer(item,_,_))=>{
                        sink.emit(Output::Steered(item, false)).await?;
                    }
                    Some(Input::Interrupt)=>{
                        if let Some(t)=&mut turn{
                            t.stopping=true;
                            write(&mut server.stdin,json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}})).await?;
                            for (action,request) in t.permissions.drain(){
                                request.answer(&mut server,false).await?;
                                sink.emit(Output::Resolved(action)).await?;
                            }
                            for (action,request) in t.interviews.drain(){
                                request.answer(&mut server,None).await?;
                                sink.emit(Output::Resolved(action)).await?;
                            }
                        }
                    }
                    Some(Input::Answer(action,answer))=>{
                        if let Some(request)=turn.as_mut().and_then(|t|t.permissions.remove(&action)){
                            request.answer(&mut server,answer=="accept").await?;
                        } else if let Some(request)=turn.as_mut().and_then(|t|t.interviews.remove(&action)){
                            request.answer(&mut server, Some(answer)).await?;
                        }
                    }
                }
                continue;
            }
            msg=read(&mut server,Some(sink))=>msg?,
        };
        if let Some(method) = msg["method"].as_str() {
            let params = &msg["params"];
            if msg.get("id").is_some() {
                if matches!(method, "_x.ai/ask_user_question" | "x.ai/ask_user_question")
                    && params["sessionId"] == session
                    && let Some(t) = &mut turn
                    && let Some(request) = Interview::parse(&msg)
                {
                    if t.stopping {
                        request.answer(&mut server, None).await?;
                        continue;
                    }
                    t.progress.finish(sink).await?;
                    let action = id();
                    let meta = json!({"method":method, "questions":request.questions});
                    t.interviews.insert(action.clone(), request);
                    sink.emit(Output::Item(
                        action,
                        Kind::Question,
                        State::Pending,
                        String::new(),
                        meta,
                    ))
                    .await?;
                } else if method == "session/request_permission"
                    && params["sessionId"] == session
                    && let Some(t) = &mut turn
                    && !t.stopping
                    && let Some(request) = Permission::parse(&msg)
                {
                    t.progress.finish(sink).await?;
                    let action = id();
                    t.permissions.insert(action.clone(), request);
                    let call = &params["toolCall"];
                    let detail = json!({"reason":call["title"],"参数":call["rawInput"],"位置":call["locations"]});
                    sink.emit(Output::Item(
                        action,
                        Kind::Approval,
                        State::Pending,
                        String::new(),
                        json!({"method":method,"options":["accept","decline"],"detail":detail}),
                    ))
                    .await?;
                } else {
                    unsupported(&mut server, &msg).await?;
                }
            } else if method == "session/update"
                && params["sessionId"] == session
                && let Some(t) = &mut turn
            {
                let update = &params["update"];
                if update["sessionUpdate"] == "tool_call_update"
                    && matches!(update["status"].as_str(), Some("completed" | "failed"))
                    && let Some(call) = update["toolCallId"].as_str()
                    && let Some(action) = t.interviews.iter().find_map(|(key, req)| {
                        (req.call.as_deref() == Some(call)).then(|| key.clone())
                    })
                {
                    t.interviews.remove(&action);
                    sink.emit(Output::Resolved(action)).await?;
                }
                t.update(sink, update).await?;
            }
        } else if msg["id"] == n
            && let Some(mut t) = turn.take()
        {
            for pending in t.permissions.keys().chain(t.interviews.keys()).cloned() {
                sink.emit(Output::Resolved(pending)).await?;
            }
            let reason = msg["result"]["stopReason"].as_str();
            let status = if t.stopping || reason == Some("cancelled") {
                "interrupted"
            } else if msg.get("error").is_none() && reason == Some("end_turn") {
                "completed"
            } else {
                bail!("Grok 未正常完成请求，请检查登录和模型配置")
            };
            t.progress.finish(sink).await?;
            t.finish_text(sink, "final_answer").await?;
            sink.emit(Output::End(status.into(), None)).await?;
        }
    }
}
