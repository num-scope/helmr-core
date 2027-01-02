//! Shared stdio ACP transport. Each CLI owns auth, tools and session history.
pub(crate) mod antigravity;
pub(super) mod grok;
use super::{AppServer, Input, Output, Sink, activity, attachments, limited, write};
use crate::{id, ipc::bounded_frame};
use anyhow::{Context, Result, bail, ensure};
use helmr_protocol::{AgentCommand, Kind, MAX_TEXT, State, Summary};
use serde_json::{Value, json};
use std::{collections::HashMap, path::PathBuf, time::Duration};
use tokio::{process::Command, sync::mpsc, time::timeout};

pub(super) async fn sessions(
    provider: &str,
    path: PathBuf,
    cwd: &std::path::Path,
    filter: Option<&str>,
    cursor: Option<String>,
) -> Result<(Vec<Value>, Value)> {
    let mut cmd = Command::new(path);
    match provider {
        "antigravity" => cmd.args(["acp", "--stdio"]),
        "grok" => cmd.args(["agent", "--no-leader", "stdio"]),
        _ => bail!("不支持的 ACP 智能体"),
    };
    let mut client = Client::launch(cmd.current_dir(cwd), None)?;
    let hello = client.initialize(provider).await?;
    ensure!(
        hello["agentCapabilities"]["loadSession"] == true
            && hello["agentCapabilities"]["sessionCapabilities"]["list"].is_object(),
        "智能体未提供历史会话列表"
    );
    let mut params = json!({});
    if let Some(dir) = filter {
        params["cwd"] = json!(dir);
    }
    if let Some(cursor) = cursor {
        params["cursor"] = json!(cursor);
    }
    let mut result = client.request("session/list", params).await?;
    let rows = result["sessions"]
        .as_array_mut()
        .context("智能体未返回会话列表")?;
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

struct Client<'a> {
    io: AppServer,
    sink: Option<&'a Sink>,
    commands: Option<Vec<AgentCommand>>,
    seq: u64,
    negotiated: helmr_protocol::Capabilities,
}

impl<'a> Client<'a> {
    fn launch(cmd: &mut Command, sink: Option<&'a Sink>) -> Result<Self> {
        Ok(Self {
            io: AppServer::launch(cmd)?,
            sink,
            commands: None,
            seq: 0,
            negotiated: Default::default(),
        })
    }

    async fn process(&self) -> Result<()> {
        if let Some(sink) = self.sink {
            sink.emit(Output::Process(self.io._child.id().context("ACP exited")?))
                .await?;
        }
        Ok(())
    }

    async fn initialize(&mut self, agent: &str) -> Result<Value> {
        let mut params = json!({
            "protocolVersion":1, "clientCapabilities":{},
            "clientInfo":{"name":"helmr","version":env!("CARGO_PKG_VERSION")}
        });
        if agent == "grok" {
            params["_meta"] = json!({"startupHints":{"nonInteractive":false}});
        }
        let hello = self.request("initialize", params).await?;
        ensure!(hello["protocolVersion"] == 1, "ACP 版本不兼容");
        self.negotiated = super::capabilities(agent);
        self.negotiated.resume = hello["agentCapabilities"]["loadSession"] == true;
        self.negotiated.history = Some(
            self.negotiated.resume
                && hello["agentCapabilities"]["sessionCapabilities"]["list"].is_object(),
        );
        self.negotiated.permission_change &= self.negotiated.resume;
        self.negotiated.images = hello["agentCapabilities"]["promptCapabilities"]["image"] == true;
        Ok(hello)
    }

    async fn read(&mut self) -> Result<Value> {
        let server = &mut self.io;
        let line = bounded_frame(&mut server.stdout, &mut server.buf, 28 * 1024 * 1024)
            .await
            .context("ACP 连接已断开")?;
        let msg: Value = serde_json::from_slice(&line).context("智能体返回了无效的 ACP 消息")?;
        // The first list can arrive before the session/new response, and before any turn.
        let update = &msg["params"]["update"];
        if msg["method"] == "session/update"
            && update["sessionUpdate"] == "available_commands_update"
            && let Some(list) = update["availableCommands"].as_array()
        {
            let commands = list
                .iter()
                .filter_map(|entry| super::driver::command(entry, '/', false))
                .take(1024)
                .collect();
            if let Some(sink) = self.sink {
                sink.emit(Output::Commands(commands)).await?;
            } else {
                self.commands = Some(commands);
            }
        }
        Ok(msg)
    }

    async fn send(&mut self, method: &str, params: &Value) -> Result<()> {
        self.seq += 1;
        write(
            &mut self.io.stdin,
            json!({"jsonrpc":"2.0","id":self.seq,"method":method,"params":params}),
        )
        .await
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.send(method, &params).await?;
        let sink = self.sink;
        let mut transcript = Vec::<(Kind, String)>::new();
        loop {
            let mut msg = self.read().await?;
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
                    unsupported(&mut self.io, &msg).await?;
                }
                continue;
            }
            if msg["error"]["code"] == -32000 {
                bail!("智能体需要登录，请先在执行主机的终端中完成登录");
            }
            ensure!(
                msg["id"] == self.seq && msg.get("error").is_none() && msg["result"].is_object(),
                "ACP 无法完成 {method}，请检查执行主机的登录状态和模型配置"
            );
            if let Some(sink) = sink
                && !transcript.is_empty()
            {
                sink.emit(Output::Transcript(transcript)).await?;
            }
            return Ok(msg["result"].take());
        }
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
        select(server, self.request, choice).await
    }
}

async fn select(server: &mut AppServer, request: Value, choice: Option<String>) -> Result<()> {
    let outcome = match choice {
        Some(option) => json!({"outcome":"selected","optionId":option}),
        None => json!({"outcome":"cancelled"}),
    };
    write(
        &mut server.stdin,
        json!({"jsonrpc":"2.0","id":request,"result":{"outcome":outcome}}),
    )
    .await
}

struct Interview {
    request: Value,
    call: Option<String>,
    questions: Value,
    choices: Option<HashMap<String, String>>,
}

impl Interview {
    fn parse(config: &Config, msg: &Value) -> Option<Self> {
        let params = &msg["params"];
        if params.to_string().len() > MAX_TEXT {
            return None;
        }
        match config {
            Config::Grok(_) => grok::interview(msg),
            Config::Antigravity(_) => antigravity::interview(msg),
        }
    }

    async fn answer(self, server: &mut AppServer, reply: Option<Value>) -> Result<()> {
        if let Some(mut choices) = self.choices {
            let option = reply.and_then(|r| choices.remove(r["answer"]["answers"][0].as_str()?));
            return select(server, self.request, option).await;
        }
        let result = grok::answer(&self.questions, reply);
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
                    title: "ACP".into(),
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

enum Config {
    Grok(grok::Config),
    Antigravity(antigravity::Config),
}

impl Config {
    async fn apply(
        &mut self,
        client: &mut Client<'_>,
        session: &str,
        next: Option<&helmr_protocol::TurnOptions>,
    ) -> Result<()> {
        match self {
            Self::Grok(c) => c.apply(client, session, next).await,
            Self::Antigravity(c) => c.apply(client, session, next).await,
        }
    }

    fn question(&self, method: &str, params: &Value) -> bool {
        match self {
            Self::Grok(_) => grok::question(method),
            Self::Antigravity(_) => antigravity::question(method, params),
        }
    }
}

fn option<'a>(state: &'a Value, name: &str) -> Option<&'a str> {
    state["configOptions"]
        .as_array()?
        .iter()
        .find(|o| o["id"] == name)?["currentValue"]
        .as_str()
}

fn prompt_error(error: &Value) -> String {
    // Grok puts the API error in data.message and uses "Internal error" as the RPC message.
    [&error["data"]["message"], &error["message"]]
        .into_iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .find(|message| !message.is_empty())
        .map(|message| limited(message, 512))
        .unwrap_or_else(|| "智能体未正常完成请求，请检查登录和模型配置".into())
}

pub(super) async fn run(
    sink: &Sink,
    mut rx: mpsc::Receiver<Input>,
    path: PathBuf,
    summary: Summary,
    instructions: Option<String>,
    resume: Option<String>,
) -> Result<()> {
    let (mut client, session, mut config) = timeout(Duration::from_secs(30), async {
        if summary.provider == "antigravity" {
            let (client, session, config) =
                antigravity::open(sink, path, &summary, instructions, resume).await?;
            Ok::<_, anyhow::Error>((client, session, Config::Antigravity(config)))
        } else if summary.provider == "grok" {
            let (client, session, config) =
                grok::open(sink, path, &summary, instructions, resume).await?;
            Ok((client, session, Config::Grok(config)))
        } else {
            bail!("不支持的 ACP 智能体")
        }
    })
    .await
    .context("ACP 启动超时")??;
    sink.emit(Output::Ready {
        reference: session.clone(),
        imported: sink.importing,
        negotiated: Some(Box::new(client.negotiated.clone())),
    })
    .await?;
    let mut turn = None::<Turn>;
    loop {
        let msg = tokio::select! {
            cmd=rx.recv()=>{
                match cmd{
                    None=>return Ok(()),
                    Some(Input::Start(text,paths,options))=>{
                        ensure!(turn.is_none(),"上一轮对话尚未结束");
                        ensure!(paths.is_empty() || client.negotiated.images, "当前 ACP 智能体不支持图片，未发送消息");
                        timeout(Duration::from_secs(30), config.apply(&mut client, &session, options.as_deref()))
                            .await.context("ACP 应用配置超时")??;
                        let (text,mut prompt)=tokio::task::spawn_blocking(move||attachments(text,paths)).await??;
                        if !text.is_empty(){prompt.insert(0,json!({"type":"text","text":text}));}
                        client.send("session/prompt", &json!({"sessionId":session,"prompt":prompt})).await?;
                        turn=Some(Turn::default());
                    }
                    Some(Input::Steer(item,_,_))=>{
                        sink.emit(Output::Steered(item, false)).await?;
                    }
                    Some(Input::Interrupt)=>{
                        if let Some(t)=&mut turn{
                            t.stopping=true;
                            write(&mut client.io.stdin,json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}})).await?;
                            for (action,request) in t.permissions.drain(){
                                request.answer(&mut client.io,false).await?;
                                sink.emit(Output::Resolved(action)).await?;
                            }
                            for (action,request) in t.interviews.drain(){
                                request.answer(&mut client.io,None).await?;
                                sink.emit(Output::Resolved(action)).await?;
                            }
                        }
                    }
                    Some(Input::Answer(action,answer))=>{
                        if let Some(request)=turn.as_mut().and_then(|t|t.permissions.remove(&action)){
                            request.answer(&mut client.io,answer=="accept").await?;
                        } else if let Some(request)=turn.as_mut().and_then(|t|t.interviews.remove(&action)){
                            request.answer(&mut client.io, Some(answer)).await?;
                        }
                    }
                }
                continue;
            }
            msg=client.read()=>msg?,
        };
        if let Some(method) = msg["method"].as_str() {
            let params = &msg["params"];
            if msg.get("id").is_some() {
                let interaction = config.question(method, params);
                if interaction
                    && params["sessionId"] == session
                    && let Some(t) = &mut turn
                    && let Some(request) = Interview::parse(&config, &msg)
                {
                    if t.stopping {
                        request.answer(&mut client.io, None).await?;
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
                    && !interaction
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
                } else if method == "session/request_permission" {
                    select(&mut client.io, msg["id"].clone(), None).await?;
                } else {
                    unsupported(&mut client.io, &msg).await?;
                }
            } else if method == "session/update" && params["sessionId"] == session {
                let update = &params["update"];
                if let Config::Antigravity(config) = &mut config {
                    config.update(update);
                }
                let Some(t) = &mut turn else { continue };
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
        } else if msg["id"] == client.seq
            && let Some(mut t) = turn.take()
        {
            for pending in t.permissions.keys().chain(t.interviews.keys()).cloned() {
                sink.emit(Output::Resolved(pending)).await?;
            }
            let reason = msg["result"]["stopReason"].as_str();
            let (outcome, error) = match (msg.get("error"), reason) {
                _ if t.stopping || reason == Some("cancelled") => ("interrupted", None),
                (Some(error), _) if error.is_object() => ("failed", Some(prompt_error(error))),
                (None, Some("end_turn")) => ("completed", None),
                (None, Some(reason)) => {
                    let message = match reason {
                        "max_tokens" => "已达到本轮的输出长度上限",
                        "max_turn_requests" => "已达到本轮的请求次数上限",
                        "refusal" => "智能体拒绝了本次请求",
                        _ => "智能体未正常完成本次请求",
                    };
                    ("failed", Some(message.into()))
                }
                _ => bail!("智能体返回了无效的 ACP 请求结果"),
            };
            t.progress.finish(sink).await?;
            if outcome != "failed" {
                t.finish_text(sink, "final_answer").await?;
            }
            sink.emit(Output::End(outcome.into(), error)).await?;
        }
    }
}
