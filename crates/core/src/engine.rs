use crate::{
    holder::{Binding, Control, Live, Welcome},
    id,
    ipc::{failure, response},
    journal::{Journal, Operation},
    now,
    provider::{self, Input, Output},
};
use anyhow::Result;
use helmr_protocol::{
    ChatLocation, Command, Error, Event, Kind, MAX_FRAME, MAX_QUEUED, MAX_TEXT, Request, Session,
    State, Status, Summary,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};
use tokio::sync::mpsc;

mod attachments;
mod bots;
mod completions;
mod lifecycle;
mod machines;
mod work;
mod workspace;
mod worktrees;
pub enum Exit {
    Stop,
    Restart,
    UpgradeHolder,
}

pub enum EngineMsg {
    UpgradeHolder,
    Schedule,
    Work(work::Signal),
    DiffDone(String, Value, Reply),
    GitDone(
        String,
        Value,
        bool,
        String,
        Result<helmr_protocol::git::Loaded, Error>,
    ),
    Connect(String, mpsc::Sender<Vec<u8>>, bool),
    Activity(String, String, Option<helmr_protocol::workspace::Activity>),
    Request(String, Request),
    Disconnect(String),
    Provider(crate::holder::Event),
    Flush,
    Reap,
    Shutdown,
}

struct Client {
    out: mpsc::Sender<Vec<u8>>,
    watch: bool,
    workspace_watch: bool,
    machine_watch: bool,
    relay: bool,
    upload: Option<attachments::Upload>,
    subscriptions: HashSet<String>,
}

pub struct Engine {
    agents: crate::agents::Executables,
    links: HashMap<String, Vec<(String, helmr_protocol::workspace::Activity)>>,
    registry: helmr_protocol::workspace::Registry,
    dir: PathBuf,
    sessions: HashMap<String, Journal>,
    history: provider::native::History,
    operations: HashMap<String, Operation>,
    clients: HashMap<String, Client>,
    runtimes: HashMap<String, Live>,
    holder_pid: u32,
    holder_version: String,
    desktop_independent: bool,
    holder_steer: bool,
    limits: lifecycle::Limits,
    pending: HashMap<String, (usize, usize)>,
    flushing: bool,
    reaper: Option<tokio::task::JoinHandle<()>>,
    tx: mpsc::Sender<EngineMsg>,
    bots: Vec<helmr_protocol::Bot>,
    bots_enabled: bool,
    work: work::Hub,
    timer: Option<tokio::task::JoinHandle<()>>,
    git_jobs: usize,
    removing: Option<PathBuf>,
    fake: bool,
}

type Reply = Result<Value, Error>;

// A repaired import can have the bot ID in later records but still lack
// instructions in its first record. Prefer a complete source when reopening.
fn history_rank(j: &Journal) -> (bool, bool, bool, bool, u64, &str) {
    let s = &j.info.summary;
    (
        s.status != Status::Closed,
        s.bot_id.is_some(),
        s.chat,
        j.instructions.is_some(),
        j.info.created_at,
        &s.id,
    )
}

// Older imports omitted chat and bot ownership. Use only the exact native
// thread on this host, leaving live status, timestamps and settings intact.
fn repair_imports(sessions: &mut HashMap<String, Journal>) {
    let mut closed = HashMap::<_, &Journal>::new();
    let mut homes = HashSet::new();
    let mut open = Vec::new();
    for j in sessions.values_mut() {
        if j.info.summary.status != Status::Closed {
            let s = &j.info.summary;
            if s.bot_home
                && let Some(id) = &s.bot_id
            {
                homes.insert(id.clone());
            }
            open.push(j);
            continue;
        }
        let s = &j.info.summary;
        if (s.chat || s.bot_id.is_some())
            && let Some(thread) = &j.thread
        {
            let source = closed.entry((&s.provider, thread)).or_insert(j);
            if history_rank(j) > history_rank(source) {
                *source = j;
            }
        }
    }
    let mut repairs = open
        .into_iter()
        .filter_map(|j| {
            let source = *closed.get(&(&j.info.summary.provider, j.thread.as_ref()?))?;
            Some((j, source))
        })
        .collect::<Vec<_>>();
    // If multiple former homes were imported, prefer the most recent one.
    repairs.sort_unstable_by(|(a, _), (b, _)| {
        b.info
            .created_at
            .cmp(&a.info.created_at)
            .then_with(|| b.info.summary.id.cmp(&a.info.summary.id))
    });
    for (j, source) in repairs {
        let s = &mut j.info.summary;
        let original = &source.info.summary;
        s.chat |= original.chat;
        if s.bot_id.is_none()
            && let Some(id) = &original.bot_id
        {
            s.bot_id = Some(id.clone());
            s.bot_name.clone_from(&original.bot_name);
            s.bot_home = original.bot_home && homes.insert(id.clone());
        }
        if s.bot_id.is_some() && s.bot_id == original.bot_id && j.instructions.is_none() {
            j.instructions.clone_from(&source.instructions);
        }
    }
}

fn chat_directory(root: &str) -> Result<String, Error> {
    let root = if root.is_empty() {
        helmr_protocol::default_chat_root().ok_or_else(|| invalid("Cannot locate Documents"))?
    } else {
        PathBuf::from(root)
    };
    if !root.is_absolute() {
        return Err(invalid("Chat folder must be an absolute path"));
    }
    let date = time::OffsetDateTime::now_local()
        .map_err(|_| invalid("Cannot determine local date"))?
        .date();
    let path = root.join(date.to_string());
    let cwd = path
        .to_str()
        .filter(|s| s.len() <= 4096)
        .ok_or_else(|| invalid("Invalid chat folder"))?;
    std::fs::create_dir_all(&path).map_err(|e| failure("chat_folder", &format!("{cwd}: {e}")))?;
    Ok(cwd.to_owned())
}

fn invalid(message: &str) -> Error {
    failure("invalid_params", message)
}
fn unsupported() -> Error {
    failure("unsupported_capability", "operation not supported")
}
fn event_bytes(event: &Event) -> Vec<u8> {
    let mut line = serde_json::to_vec(event).unwrap();
    line.push(b'\n');
    line
}

// An engine upgrade can leave an older holder running the existing agents.
fn capabilities(agent: &str, holder_steer: bool) -> helmr_protocol::Capabilities {
    let mut caps = provider::capabilities(agent);
    caps.steer &= holder_steer;
    caps
}

impl Engine {
    pub fn load(dir: PathBuf, tx: mpsc::Sender<EngineMsg>, mut host: Welcome) -> Result<Self> {
        let limits = lifecycle::Limits::load()?;
        let mut operations = HashMap::new();
        let (bots, bots_enabled) = bots::load(&dir)?;
        let mut sessions = Journal::load(&dir, &mut operations)?;
        repair_imports(&mut sessions);
        let mut runtimes = HashMap::new();
        for (key, j) in &mut sessions {
            // Retain negotiated ACP restrictions across engine/holder handoff.
            if j.info.capabilities.history.is_none() {
                j.info.capabilities = capabilities(&j.info.summary.provider, host.steer);
            }
            j.info.capabilities.resume &= j.thread.is_some();
            if matches!(j.info.summary.status, Status::Closed | Status::Failed) {
                continue;
            }
            if let Some(live) = host.live.get(key)
                && j.binding
                    .as_ref()
                    .is_some_and(|b| b.generation == live.generation && b.inputs == live.inputs)
            {
                runtimes.insert(key.clone(), host.live.remove(key).unwrap());
                continue;
            }
            j.binding = None;
            if !lifecycle::can_sleep(j) {
                j.finish(
                    "failed",
                    Status::Failed,
                    Some("Daemon restarted; previous provider disconnected".into()),
                );
                j.commit(None)?;
            }
        }
        for key in host.live.into_keys() {
            Control::Release(key).send()?;
        }
        Ok(Self {
            agents: crate::agents::Executables::load(&dir, host.fake)?,
            holder_pid: host.holder_pid,
            holder_version: host.holder_version,
            desktop_independent: host.desktop_independent,
            holder_steer: host.steer,
            limits,
            pending: HashMap::new(),
            flushing: false,
            reaper: None,
            bots,
            bots_enabled,
            work: work::Hub::load(&dir)?,
            registry: workspace::load(&dir)?,
            timer: None,
            git_jobs: 0,
            removing: None,
            dir,
            tx,
            fake: host.fake,
            operations,
            sessions,
            history: Default::default(),
            clients: HashMap::new(),
            links: HashMap::new(),
            runtimes,
        })
    }

    pub fn run(mut self, mut rx: mpsc::Receiver<EngineMsg>) -> Result<Exit> {
        let mut exit = Exit::Stop;
        let mut upgrade = false;
        if !self.holder_version.is_empty() && self.holder_version != env!("CARGO_PKG_VERSION") {
            // Give the updater time to verify the new engine before retiring its parent.
            let tx = self.tx.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                let _ = tx.send(EngineMsg::UpgradeHolder).await;
            });
        }
        self.arm_schedule();
        self.start_work();
        self.arm_reaper();
        while let Some(msg) = rx.blocking_recv() {
            match msg {
                EngineMsg::UpgradeHolder => upgrade = true,
                EngineMsg::Work(signal) => self.advance_work(signal)?,
                EngineMsg::DiffDone(key, rid, result) => {
                    self.git_jobs -= 1;
                    self.work.applying = false;
                    self.reply_git(&key, rid, result)
                }
                EngineMsg::Schedule => self.due_bots()?,
                EngineMsg::Reap => self.reap()?,
                EngineMsg::Flush => {
                    self.flushing = false;
                    self.flush()?;
                }
                EngineMsg::GitDone(key, id, removed, source, result) => {
                    self.git_jobs -= 1;
                    if removed {
                        self.removing = None;
                    }
                    let reply = result.and_then(|loaded| {
                        self.record_worktrees(&source, &loaded)?;
                        Ok(json!(loaded))
                    });
                    self.reply_git(&key, id, reply);
                }
                EngineMsg::Activity(host, id, counts) => self.remote_activity(host, id, counts),
                EngineMsg::Connect(key, out, relay) => {
                    if relay {
                        let data = event_bytes(&Event {
                            event: "core.activity".into(),
                            data: json!(self.activity()),
                        });
                        if out.try_send(data).is_err() {
                            continue;
                        }
                    }
                    self.clients.insert(
                        key,
                        Client {
                            out,
                            watch: false,
                            workspace_watch: false,
                            machine_watch: false,
                            relay,
                            upload: None,
                            subscriptions: HashSet::new(),
                        },
                    );
                }
                EngineMsg::Disconnect(key) => {
                    if self.clients.remove(&key).is_some_and(|c| c.watch)
                        && !self.clients.values().any(|c| c.watch)
                    {
                        self.work.disconnected = true;
                    }
                }
                EngineMsg::Request(key, request) => {
                    if !self.clients.contains_key(&key) {
                        continue;
                    }
                    if matches!(request.command, Command::Models { .. }) {
                        self.agents.discover(
                            request.command,
                            self.holder_steer,
                            self.clients[&key].out.clone(),
                            request.id,
                        );
                        continue;
                    }
                    if let Command::InspectProviders {} = request.command {
                        self.agents
                            .inspect(self.clients[&key].out.clone(), request.id);
                        continue;
                    }
                    if matches!(
                        request.command,
                        Command::Threads { .. } | Command::Preview { .. }
                    ) {
                        let out = self.clients[&key].out.clone();
                        let history = self.history.clone();
                        let agents = self.agents.clone();
                        tokio::spawn(async move {
                            let page = tokio::time::timeout(
                                std::time::Duration::from_secs(20),
                                history.read(request.command, &agents),
                            )
                            .await;
                            let result = match page {
                                Ok(Ok(page)) => Ok(page),
                                Ok(Err(e)) => Err(failure("unavailable", &e.to_string())),
                                Err(_) => Err(failure("timeout", "读取智能体历史超时")),
                            };
                            let mut bytes = response(request.id.clone(), result);
                            if bytes.len() > MAX_FRAME {
                                bytes = response(
                                    request.id,
                                    Err(failure("oversize", "历史对话列表过大")),
                                );
                            }
                            let _ = out.send(bytes).await;
                        });
                        continue;
                    }
                    if let Command::Complete { cwd, source } = request.command {
                        self.complete(self.clients[&key].out.clone(), request.id, cwd, source);
                        continue;
                    }
                    if let Command::WorkDiff { task, index, apply } = request.command {
                        self.work_diff(key, request.id, task, index, apply);
                        continue;
                    }
                    if let Command::Git {
                        space,
                        action,
                        with_branches,
                        ..
                    } = request.command
                    {
                        self.git(key, request.id, space, action, with_branches);
                        continue;
                    }
                    let restart = matches!(request.command, Command::Restart {});
                    let stop = restart
                        || matches!(request.command, Command::Stop {} | Command::StopIfIdle {});
                    if matches!(
                        request.command,
                        Command::Subscribe { .. } | Command::History { .. }
                    ) {
                        self.flush()?;
                    }
                    let mut after = vec![];
                    let result = self.request(&key, request.command, &mut after)?;
                    let stop = stop && result.is_ok();

                    if let Some(client) = self.clients.get(&key) {
                        let out = &client.out;
                        if out.try_send(response(request.id, result)).is_err()
                            || after.iter().any(|e| out.try_send(event_bytes(e)).is_err())
                        {
                            self.clients.remove(&key);
                        }
                    }
                    if stop {
                        if restart {
                            exit = Exit::Restart;
                        }
                        break;
                    }
                }
                EngineMsg::Provider(event) => self.deliver(event)?,
                EngineMsg::Shutdown => break,
            }
            // Never tear down a resident provider, pending approval or in-flight write.
            if upgrade && self.runtimes.is_empty() && self.links.is_empty() && self.idle() {
                exit = Exit::UpgradeHolder;
                break;
            }
        }
        self.flush()?;
        Ok(exit)
    }

    fn commit(&mut self, key: &str, op: Option<Operation>) -> Result<()> {
        let j = self.sessions.get_mut(key).unwrap();
        let events = j.commit(op)?;
        if self.pending.remove(key).is_some()
            && let Some(b) = &j.binding
        {
            Control::Ack(key.into(), b.received).send()?;
        }
        let notify = events.iter().any(|event| event.event == "session.status");
        let turn_failed = events
            .iter()
            .any(|event| event.event == "turn.done" && event.data["outcome"] == "failed");
        let changed = event_bytes(&Event {
            event: "session.changed".into(),
            data: json!({"summary":j.info.summary,"turn_failed":turn_failed}),
        });
        self.clients.retain(|_, client| {
            if client.subscriptions.contains(key)
                && events
                    .iter()
                    .any(|e| client.out.try_send(event_bytes(e)).is_err())
            {
                return false;
            }
            !notify || !client.watch || client.out.try_send(changed.clone()).is_ok()
        });
        self.work.observe(j, &events, self.bots_enabled);
        if notify {
            self.broadcast_activity(true);
        }
        Ok(())
    }

    fn idle(&self) -> bool {
        self.git_jobs == 0
            && !self.clients.values().any(|c| c.upload.is_some())
            && !self
                .sessions
                .values()
                .any(|j| matches!(j.info.summary.status, Status::Working | Status::Blocked))
    }

    fn request(&mut self, client_id: &str, cmd: Command, after: &mut Vec<Event>) -> Result<Reply> {
        if matches!(cmd, Command::Restart {})
            && (self.git_jobs != 0 || self.clients.values().any(|c| c.upload.is_some()))
        {
            return Ok(Err(failure(
                "busy",
                "请等待 Git 操作和附件上传结束后再重启",
            )));
        }
        if matches!(cmd, Command::StopIfIdle {}) && !self.idle() {
            return Ok(Err(failure("busy", "请等待本机任务和审批结束后再更新")));
        }
        let client = self.clients.get_mut(client_id).unwrap();
        let reply = match cmd {
            Command::Hello { .. } => Err(invalid("already connected")),
            Command::AttachmentPut {
                name,
                offset,
                data,
                last,
            } => attachments::receive(
                &mut client.upload,
                &self.dir.with_file_name("uploads"),
                name,
                offset,
                data,
                last,
            ),
            Command::WorkspaceGet { watch } => {
                client.workspace_watch |= watch;
                Ok(json!(self.registry))
            }
            Command::WorkspaceSave {
                revision,
                workspace,
                hosts,
            } => self.save_workspace(client_id, revision, *workspace, hosts),
            Command::Machines { watch } => {
                client.machine_watch |= watch;
                Ok(self.machines())
            }
            Command::MachineOpen { .. } => {
                Err(invalid("machine.open requires a dedicated connection"))
            }
            Command::Work { action } => self.work_action(*action),
            Command::Bots {} => {
                Ok(json!({"bots":self.bots,"enabled":self.bots_enabled,"work":true}))
            }
            Command::BotEnable { enabled } => self.enable_bots(enabled),
            Command::BotSave { bot } => self.change_bot(Some(*bot), None),
            Command::BotDelete { id, revision } => self.change_bot(None, Some((id, revision))),
            Command::Status {} => Ok(
                json!({"pid":std::process::id(),"holder_pid":self.holder_pid,
                    "desktop_independent":self.desktop_independent,
                    "version":env!("CARGO_PKG_VERSION"),"holder_version":self.holder_version,
                    "protocol":helmr_protocol::VERSION,"sessions":self.sessions.len(),"running":self.runtimes.len(),
                    "sleeping":self.sleeping_count(),"agent_memory_bytes":self.limits.memory_bytes,
                    "max_agents":self.limits.max_agents,"idle_seconds":self.limits.idle_seconds}),
            ),
            Command::Resources {} => Ok(self.resources()),
            Command::Restart {} => {
                Ok(json!({"restarting":true,"pid":std::process::id(),"holder_pid":self.holder_pid}))
            }
            Command::Stop {} | Command::StopIfIdle {} => Ok(json!({"stopping":true})),
            Command::Models { .. } => Err(unsupported()),
            Command::SetProviderPath { provider, path } => {
                self.agents.set_path(&self.dir, provider, path)
            }
            Command::Providers {} => {
                let mut providers = Vec::new();
                for d in provider::DRIVERS {
                    if self.agents.resolve(d.id).is_some() {
                        providers.push(json!({"id":d.id,"name":d.name,"protocol":d.protocol(),"live_models":true,"model_list":true,"configured_models":true,"available":true,"capabilities":capabilities(d.id, self.holder_steer)}));
                    }
                }
                if self.fake {
                    providers.push(json!({"id":"fake","name":"Fake","available":true,"capabilities":provider::capabilities("fake")}));
                }
                Ok(
                    json!({"providers":providers,"completions":true,"codex_commands":true,"native_history":true,"provider_settings":true,"projectless_chats":true}),
                )
            }
            Command::Operation { op_id } => Ok(self.operations.get(&op_id).map_or(
                json!({"status":"not_found"}),
                |op| json!({"status":"accepted","result":op.result}),
            )),
            Command::List {
                watch,
                cursor,
                limit,
                status,
                cwd,
            } => {
                if watch && !client.watch && self.bots_enabled {
                    self.work.reconnect()
                }
                client.watch |= watch;
                let mut entries: Vec<_> = self
                    .sessions
                    .values()
                    .map(|j| &j.info.summary)
                    .filter(|s| {
                        status.is_none_or(|f| s.status == f)
                            && cwd.as_ref().is_none_or(|f| *f == s.cwd)
                    })
                    .collect();
                entries.sort_by_key(|s| {
                    (s.pending_count == 0, std::cmp::Reverse(s.updated_at), &s.id)
                });
                let start = cursor
                    .and_then(|c| entries.iter().position(|s| s.id == c))
                    .map_or(0, |i| i + 1);
                let end = (start + limit.unwrap_or(40).clamp(1, 100)).min(entries.len());
                Ok(
                    json!({"sessions":&entries[start..end],"cursor":(end<entries.len()).then(||&entries[end-1].id)}),
                )
            }
            Command::Unsubscribe { session } => {
                client.subscriptions.remove(&session);
                Ok(json!({}))
            }
            Command::Subscribe { session, from_seq } => {
                if let Some(j) = self.sessions.get(&session) {
                    let mode = if let Some(events) = j.replay(from_seq) {
                        *after = events;
                        "delta"
                    } else {
                        let snapshot = Event {
                            event: "session.snapshot".into(),
                            data: json!(j.snapshot()),
                        };
                        if event_bytes(&snapshot).len() > MAX_FRAME {
                            return Ok(Err(failure(
                                "snapshot_too_large",
                                "snapshot exceeds frame limit",
                            )));
                        }
                        after.push(snapshot);
                        "snapshot"
                    };
                    client.subscriptions.insert(session);
                    Ok(json!({"mode":mode,"through_seq":j.info.summary.seq}))
                } else {
                    Err(failure("not_found", "unknown session"))
                }
            }
            Command::History {
                session,
                before,
                limit,
            } => {
                if let Some(j) = self.sessions.get(&session) {
                    let page = j.history(before, limit)?;
                    Ok(json!({"items":page.items,"before":page.before}))
                } else {
                    Err(failure("not_found", "unknown session"))
                }
            }
            cmd => return self.write(cmd),
        };
        Ok(reply)
    }

    fn write(&mut self, cmd: Command) -> Result<Reply> {
        self.write_in(cmd, false)
    }

    fn write_in(&mut self, cmd: Command, managed_tree: bool) -> Result<Reply> {
        let payload = json!(cmd);
        let params = &payload["params"];
        let op_id = params["op_id"].as_str().unwrap_or("");
        if op_id.is_empty() || op_id.len() > 128 {
            return Ok(Err(invalid("invalid op_id")));
        }
        let fingerprint = format!("{:x}", Sha256::digest(serde_json::to_vec(&payload)?));
        if let Some(op) = self.operations.get(op_id) {
            return Ok(if fingerprint == op.fingerprint {
                Ok(op.result.clone())
            } else {
                Err(failure(
                    "op_conflict",
                    "op_id already used for another operation",
                ))
            });
        }
        let key = params["session"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(id);
        let mut start = false;
        let mut importing = false;
        let mut executable = None;
        let mut input = None;
        let mut origin = None;
        let mut previous = None;
        let mut fork_from = None;
        let cmd = if let Command::OpenThread {
            handle,
            op_id,
            model,
            model_source,
            permission_mode,
        } = cmd
        {
            let Some(row) = self.history.lookup(&handle) else {
                return Ok(Err(invalid("历史对话列表已过期，请重新打开 /resume")));
            };
            // A daily folder can also contain unrelated native threads.
            previous = self
                .sessions
                .values()
                .filter(|j| {
                    j.info.summary.provider == row.provider
                        && j.thread.as_ref() == Some(&row.reference)
                })
                .max_by_key(|j| history_rank(j));
            if let Some(j) = previous.filter(|j| j.info.summary.status != Status::Closed) {
                return Ok(Ok(json!(j.info)));
            }
            origin = Some((Some(row.reference), row.title));
            Command::Create {
                chat: previous
                    .filter(|j| j.info.summary.chat)
                    .map(|_| ChatLocation::Existing),
                op_id,
                provider: row.provider,
                cwd: row.cwd,
                model,
                model_source,
                settings: permission_mode.map(|mode| helmr_protocol::RunSettings {
                    permission_mode: Some(mode),
                    ..Default::default()
                }),
                instructions: None,
                bot: None,
            }
        } else if let Command::ForkThread { op_id, source } = cmd {
            let Some(j) = self.sessions.get(&source) else {
                return Ok(Err(failure("not_found", "unknown session")));
            };
            let s = &j.info.summary;
            if s.provider != "codex"
                || !s.open_elsewhere
                || s.status != Status::Failed
                || j.thread.is_none()
            {
                return Ok(Err(unsupported()));
            }
            // A failed fork must never resume or write to its parent.
            previous = Some(j);
            fork_from = j.thread.clone();
            origin = Some((
                None,
                format!("分支 · {}", s.title.as_deref().unwrap_or("Codex")),
            ));
            Command::Create {
                chat: s.chat.then_some(ChatLocation::Existing),
                op_id,
                provider: s.provider.clone(),
                cwd: s.cwd.clone(),
                model: s.model.clone(),
                model_source: s.model_source.clone(),
                settings: Some(s.settings.clone()),
                instructions: None,
                bot: None,
            }
        } else {
            cmd
        };
        // Select a victim without disturbing it until validation succeeds.
        let mut evict = Vec::new();
        if !self.runtimes.contains_key(&key)
            && (matches!(cmd, Command::Create { .. })
                || self.sessions.get(&key).is_some_and(|j| match &cmd {
                    Command::Resume { .. } | Command::Permission { .. } => {
                        j.thread.is_some()
                            && matches!(j.info.summary.status, Status::Idle | Status::Failed)
                    }
                    Command::Send { mode, .. } => mode == "start" && lifecycle::can_sleep(j),
                    _ => false,
                }))
        {
            let (victims, full) = self.pressure(true);
            evict = victims;
            if full {
                return Ok(Err(failure(
                    "agent_limit",
                    "运行中的智能体已达上限，请等待任务结束或关闭空闲会话",
                )));
            }
        }
        let result = if let Command::Create {
            chat,
            provider,
            cwd,
            mut model,
            mut model_source,
            mut settings,
            bot,
            mut instructions,
            ..
        } = cmd
        {
            let is_chat = chat.is_some();
            let mut cwd = if let Some(ChatLocation::Daily { root }) = chat {
                if !cwd.is_empty() {
                    return Ok(Err(invalid("daily chat conflicts with cwd")));
                }
                match chat_directory(&root) {
                    Ok(path) => path,
                    Err(e) => return Ok(Err(e)),
                }
            } else {
                cwd
            };
            executable = self.agents.resolve(&provider);
            if executable.is_none() && !(provider == "fake" && self.fake) {
                return Ok(Err(failure(
                    "provider_unavailable",
                    "此智能体未安装或不可执行，请重新选择",
                )));
            }
            let mut bot_id = None;
            let mut bot_name = None;
            let mut bot_home = false;
            if let Some(parent) = previous
                && let Some(id) = &parent.info.summary.bot_id
            {
                let s = &parent.info.summary;
                if !self.bots_enabled
                    || !self
                        .bots
                        .iter()
                        .any(|b| b.id == *id && !b.paused && b.provider == provider)
                {
                    return Ok(Err(invalid(
                        "原机器人已停用、删除或更换智能体，无法恢复会话",
                    )));
                }
                // Keep the original session's configuration, independent of the picker.
                cwd.clone_from(&s.cwd);
                model.clone_from(&s.model);
                model_source.clone_from(&s.model_source);
                settings = Some(s.settings.clone());
                instructions.clone_from(&parent.instructions);
                bot_id.clone_from(&s.bot_id);
                bot_name.clone_from(&s.bot_name);
                bot_home = s.bot_home && fork_from.is_none() && !self.has_bot_home(id);
            } else if let Some(link) = bot {
                let Some(b) = self
                    .bots
                    .iter()
                    .find(|b| b.id == link.id && b.revision == link.revision)
                else {
                    return Ok(Err(invalid("Bot 已变更，请重新选择")));
                };
                if !self.bots_enabled
                    || b.paused
                    || b.provider != provider
                    || (!managed_tree && !b.folder.is_empty() && cwd != b.folder)
                    || model.is_some()
                    || model_source.is_some()
                    || instructions.is_some()
                {
                    return Ok(Err(invalid("Bot 已暂停或启动参数不匹配")));
                }
                if link.home && self.has_bot_home(&b.id) {
                    return Ok(Err(invalid("Bot 已有主对话，请从侧栏打开")));
                }
                bot_id = Some(b.id.clone());
                bot_name = Some(b.name.clone());
                bot_home = link.home;
                model = (!b.model.is_empty()).then(|| b.model.clone());
                model_source = b.model_source.clone();
                instructions = (!b.instructions.is_empty()).then(|| b.instructions.clone());
            }
            let mut settings = settings.unwrap_or_default();
            let mut capabilities = capabilities(&provider, self.holder_steer);
            if (model.is_some() || model_source.is_some() || settings != Default::default())
                && !capabilities.model_pick
                || instructions.is_some() && !capabilities.instructions
            {
                return Ok(Err(unsupported()));
            }
            if capabilities.model_pick {
                let picked = match crate::models::resolve(
                    &self.agents,
                    &provider,
                    Some(&cwd),
                    model.as_deref(),
                    model_source.as_ref(),
                ) {
                    Ok(picked) => picked,
                    Err(message) => return Ok(Err(failure("model_not_configured", message))),
                };
                if let Err(e) = crate::models::resolve_settings(&provider, &picked, &mut settings) {
                    return Ok(Err(invalid(e)));
                }
                if let Some(live) = picked.controls.capabilities {
                    capabilities = live;
                    capabilities.steer &= self.holder_steer;
                    if instructions.is_some() && !capabilities.instructions {
                        return Ok(Err(unsupported()));
                    }
                }
                model = Some(picked.id);
                model_source = Some(picked.source);
            }
            if instructions
                .as_ref()
                .is_some_and(|s| s.trim().is_empty() || s.len() > 16 * 1024 || s.contains('\0'))
            {
                return Ok(Err(invalid("invalid instructions")));
            }
            let path = PathBuf::from(&cwd);
            if !path.is_absolute() || !path.is_dir() || cwd.len() > 4096 {
                return Ok(Err(invalid("cwd must be an existing absolute directory")));
            }
            if self.is_removing(&cwd) {
                return Ok(Err(invalid("此工作树正在执行 Git 操作")));
            }
            let created_at = now();
            let summary = Summary {
                chat: is_chat,
                id: key.clone(),
                bot_id,
                bot_name,
                bot_home,
                provider,
                cwd,
                model,
                model_source,
                settings,
                title: None,
                status: Status::Idle,
                open_elsewhere: false,
                seq: 0,
                active_turn_id: None,
                pending_count: 0,
                last_completed_seq: None,
                updated_at: created_at,
            };
            let mut j = Journal::new(
                &self.dir,
                Session {
                    summary,
                    created_at,
                    capabilities,
                },
            );
            j.instructions = instructions;
            if let Some((reference, title)) = origin {
                importing = true;
                j.thread = reference;
                j.info.capabilities.resume &= j.thread.is_some();
                j.info.summary.title = Some(title);
                j.status(Status::Working);
            } else {
                j.status(Status::Idle);
            }
            let result = json!(j.info);
            self.sessions.insert(key.clone(), j);
            start = true;
            result
        } else {
            // Reuse the original payload and the same checks as a direct steer.
            let mut queued = None;
            let cmd = if let Command::SteerQueued {
                session,
                op_id,
                item_id,
                turn_id,
            } = cmd
            {
                let Some(q) = self
                    .sessions
                    .get(&session)
                    .and_then(|j| j.queue.iter().find(|q| q.id == item_id))
                else {
                    return Ok(Err(failure("not_queued", "该消息已离开队列")));
                };
                queued = Some(item_id);
                Command::Send {
                    session,
                    op_id,
                    turn_id: Some(turn_id),
                    turn: None,
                    mode: "steer".into(),
                    text: q.text.clone(),
                    attachments: q.attachments.clone(),
                }
            } else {
                cmd
            };
            if matches!(
                &cmd,
                Command::Send { .. } | Command::Resume { .. } | Command::Permission { .. }
            ) && self
                .sessions
                .get(&key)
                .is_some_and(|j| self.is_removing(&j.info.summary.cwd))
            {
                return Ok(Err(invalid("此工作树正在执行 Git 操作")));
            }
            let Some(j) = self.sessions.get_mut(&key) else {
                return Ok(Err(failure("not_found", "unknown session")));
            };
            let status = j.info.summary.status;
            if status == Status::Closed {
                return Ok(Err(failure("closed", "session closed")));
            }
            if let Some(turn) = params["turn_id"].as_str()
                && Some(turn) != j.info.summary.active_turn_id.as_deref()
            {
                return Ok(Err(failure("stale_turn", "turn is no longer active")));
            }
            match cmd {
                Command::Permission { mode, .. } => {
                    if !matches!(status, Status::Idle | Status::Failed) {
                        return Ok(Err(failure("not_idle", "请在本轮结束后修改权限")));
                    }
                    let agent = &j.info.summary.provider;
                    let capabilities = &j.info.capabilities;
                    if !capabilities.permission_change
                        || !capabilities.permission_modes.contains(&mode)
                    {
                        return Ok(Err(unsupported()));
                    }
                    if j.thread.is_none() {
                        return Ok(Err(invalid("尚未取得智能体会话，请稍后再试")));
                    }
                    executable = self.agents.resolve(agent);
                    if executable.is_none() {
                        return Ok(Err(failure(
                            "provider_unavailable",
                            "此智能体未安装或不可执行",
                        )));
                    }
                    // Rebind the same thread so native commands also see the new permissions.
                    j.info.summary.settings.permission_mode = Some(mode);
                    if j.pristine_thread() {
                        j.thread = None;
                        j.info.capabilities.resume = false;
                    }
                    j.status(Status::Working);
                    start = true;
                    json!(j.info)
                }
                Command::Send {
                    turn: mut options,
                    mode,
                    text,
                    attachments,
                    turn_id,
                    ..
                } => {
                    if j.info.summary.open_elsewhere {
                        return Ok(Err(failure("open_elsewhere", "此会话已在其他地方打开")));
                    }
                    if let Some(id) = &j.info.summary.bot_id
                        && (!self.bots_enabled
                            || !self.bots.iter().any(|b| b.id == *id && !b.paused))
                    {
                        return Ok(Err(invalid("此主机已停用 Bots 或当前 Bot 已暂停")));
                    }
                    if (text.trim().is_empty() && attachments.is_empty()) || text.len() > MAX_TEXT {
                        return Ok(Err(invalid("invalid text length")));
                    }
                    if !attachments.is_empty()
                        && !j.info.capabilities.images
                        && (mode != "start" || options.is_none())
                    {
                        return Ok(Err(unsupported()));
                    }
                    if j.info.summary.provider == "codex"
                        && text.trim() == "/compact"
                        && (mode != "start" || !attachments.is_empty() || options.is_some())
                    {
                        return Ok(Err(invalid(
                            "请在空闲对话中单独发送 /compact，不附带附件或模型设置",
                        )));
                    }
                    if j.info.summary.provider == "codex"
                        && provider::review(&text).is_some()
                        && (!attachments.is_empty() || options.is_some())
                    {
                        return Ok(Err(invalid(
                            "/review 不支持附件或同时更改模型设置，请先移除附件或应用设置",
                        )));
                    }
                    if attachments.len() > helmr_protocol::MAX_ATTACHMENTS
                        || attachments.iter().any(|p| {
                            let path = std::path::Path::new(p);
                            p.len() > 4096
                                || p.contains(char::is_control)
                                || !path.is_absolute()
                                || !path.is_file()
                        })
                    {
                        return Ok(Err(invalid("附件不存在或数量超出限制")));
                    }
                    if options.is_some() && mode != "start" {
                        return Ok(Err(unsupported()));
                    }
                    let item_id = id();
                    match mode.as_str() {
                        "start" => {
                            if status != Status::Idle {
                                return Ok(Err(failure("not_idle", "session not idle")));
                            }
                            if !self.runtimes.contains_key(&key) {
                                let agent = &j.info.summary.provider;
                                executable = self.agents.resolve(agent);
                                if !lifecycle::can_sleep(j) || executable.is_none() {
                                    return Ok(Err(failure(
                                        "provider_unavailable",
                                        "无法唤醒智能体，请检查安装和会话记录",
                                    )));
                                }
                                start = true;
                            }
                            if let Some(next) = &mut options {
                                let s = &mut j.info.summary;
                                if !j.info.capabilities.turn_options
                                    || !provider::driver(&s.provider)
                                        .is_some_and(|d| d.can_update(s, next))
                                    || (s.bot_id.is_some()
                                        && (s.model.as_ref() != Some(&next.model)
                                            || s.model_source.as_ref() != Some(&next.source)))
                                {
                                    return Ok(Err(unsupported()));
                                }
                                let chosen = crate::models::resolve(
                                    &self.agents,
                                    &s.provider,
                                    Some(&s.cwd),
                                    Some(&next.model),
                                    Some(&next.source),
                                );
                                if let Err(e) = chosen.and_then(|picked| {
                                    crate::models::resolve_settings(
                                        &s.provider,
                                        &picked,
                                        &mut next.settings,
                                    )?;
                                    let mut effective = picked
                                        .controls
                                        .capabilities
                                        .unwrap_or_else(|| j.info.capabilities.clone());
                                    effective.steer &= self.holder_steer;
                                    effective.resume &= j.info.capabilities.resume;
                                    if !attachments.is_empty() && !effective.images {
                                        return Err("所选模型不支持图片");
                                    }
                                    j.info.capabilities = effective;
                                    Ok(())
                                }) {
                                    return Ok(Err(invalid(e)));
                                }
                                s.model = Some(next.model.clone());
                                s.settings = next.settings.clone();
                                s.model_source = Some(next.source.clone());
                            }
                            // Some providers persist a thread only on its first turn. An
                            // untouched draft has no native rollout to resume yet.
                            if start && j.pristine_thread() {
                                j.thread = None;
                                j.info.capabilities.resume = false;
                            }
                            let turn = j.start_message(item_id.clone(), text.clone(), &attachments);
                            input = Some(Input::Start(text, attachments, options));
                            json!({"item_id":item_id,"turn_id":turn})
                        }
                        "steer" if j.info.capabilities.steer => {
                            if turn_id.is_none() || j.stopping || status != Status::Working {
                                return Ok(Err(failure(
                                    "stale_turn",
                                    "当前任务无法接收引导，消息未发送",
                                )));
                            }
                            if !j.start_steer(&item_id, queued.as_deref(), &text, &attachments) {
                                return Ok(Err(failure("busy", "上一条引导消息仍在发送")));
                            }
                            input = Some(Input::Steer(item_id.clone(), text, attachments));
                            json!({"item_id":queued.unwrap_or(item_id), "turn_id":turn_id, "steering":true})
                        }
                        "queue" if j.info.capabilities.queue => {
                            if turn_id.is_none()
                                || j.stopping
                                || !matches!(status, Status::Working | Status::Blocked)
                            {
                                return Ok(Err(failure(
                                    "stale_turn",
                                    "该轮已结束或正在停止，消息未排队",
                                )));
                            }
                            if j.queue.len() >= MAX_QUEUED
                                || text.len() + j.queue.iter().map(|q| q.text.len()).sum::<usize>()
                                    > MAX_TEXT
                            {
                                return Ok(Err(failure(
                                    "queue_full",
                                    "排队消息最多 4 条，合计不能超过 64 KiB",
                                )));
                            }
                            j.emit("queue.added", json!({"message":{"id":item_id,"text":text,"attachments":attachments}}));
                            json!({"item_id":item_id, "turn_id":turn_id, "queued":true})
                        }
                        _ => return Ok(Err(unsupported())),
                    }
                }
                Command::CancelQueued { item_id, .. } => {
                    let Some(message) = j.queue.iter().find(|q| q.id == item_id) else {
                        return Ok(Err(failure("not_queued", "该消息已离开队列")));
                    };
                    if message.steering.is_some() {
                        return Ok(Err(failure("busy", "正在引导，暂时无法撤回")));
                    }
                    // Only involuntary cancellations need a recoverable notice in the timeline.
                    j.emit("queue.removed", json!({"item_id":item_id}));
                    json!({"item_id":item_id})
                }
                Command::Interrupt { .. } => {
                    if !matches!(status, Status::Working | Status::Blocked)
                        || !self.runtimes.contains_key(&key)
                    {
                        return Ok(Err(invalid("没有可中断的任务")));
                    }
                    j.stopping = true;
                    j.clear_queue();
                    input = Some(Input::Interrupt);
                    json!({})
                }
                Command::Approve { ref action_id, .. } | Command::Answer { ref action_id, .. } => {
                    let Some(item) = j.item(action_id).filter(|i| i.state == State::Pending) else {
                        return Ok(Err(failure("action_resolved", "request no longer pending")));
                    };
                    let answer = match &cmd {
                        Command::Approve { decision, .. }
                            if item.kind == Kind::Approval
                                && matches!(decision.as_str(), "accept" | "decline") =>
                        {
                            json!(decision)
                        }
                        Command::Answer { answers, .. }
                            if item.kind == Kind::Question
                                && valid_answers(&item.meta, answers) =>
                        {
                            answers.clone()
                        }
                        _ => return Ok(Err(invalid("invalid answer"))),
                    };
                    if item.kind == Kind::Question {
                        let mut meta = item.meta.clone();
                        let mut visible = json!({});
                        for q in meta["questions"].as_array().into_iter().flatten() {
                            if q["isSecret"] != true
                                && let Some(key) = q["id"].as_str()
                            {
                                visible[key]["answers"] = answer[key]["answers"].clone();
                            }
                        }
                        meta["answers"] = visible;
                        j.put(
                            action_id.clone(),
                            Kind::Question,
                            State::Done,
                            item.text.clone(),
                            meta,
                        );
                    } else {
                        j.patch(action_id, State::Done);
                    }
                    input = Some(Input::Answer(action_id.clone(), answer));
                    j.status(Status::Working);
                    json!({})
                }
                Command::Close { .. } => {
                    j.info.summary.open_elsewhere = false;
                    j.finish("interrupted", Status::Closed, None);
                    j.binding = None;
                    json!({})
                }
                Command::Resume { .. } => {
                    let agent = &j.info.summary.provider;
                    executable = self.agents.resolve(agent);
                    if status != Status::Failed
                        || j.thread.is_none()
                        || executable.is_none()
                        || !j.info.capabilities.resume
                    {
                        return Ok(Err(unsupported()));
                    }
                    j.status(Status::Working);
                    start = true;
                    json!(j.info)
                }
                _ => unreachable!(),
            }
        };
        for victim in evict {
            self.sleep_agent(&victim)?;
        }
        let j = self.sessions.get_mut(&key).unwrap();
        if start {
            j.binding = Some(Binding {
                generation: id(),
                inputs: 0,
                received: 0,
            });
        }
        if input.is_some() {
            j.record_input()?;
        }
        let op = Operation {
            id: op_id.into(),
            fingerprint,
            result: result.clone(),
        };
        self.commit(&key, Some(op.clone()))?;
        self.operations.insert(op.id.clone(), op);
        let j = &self.sessions[&key];
        if start {
            let generation = j.binding.as_ref().unwrap().generation.clone();
            Control::Start {
                generation: generation.clone(),
                summary: Box::new(j.info.summary.clone()),
                executable,
                instructions: j.instructions.clone(),
                source: provider::Source {
                    thread: j.thread.clone(),
                    importing,
                    fork_from,
                },
            }
            .send()?;
            self.runtimes.insert(
                key.clone(),
                Live {
                    generation,
                    inputs: 0,
                    pid: None,
                    available: Vec::new(),
                },
            );
            self.arm_reaper();
        } else if j.info.summary.status == Status::Closed {
            self.sleep_agent(&key)?;
        }
        if let Some(input) = input {
            Control::Send(key, input).send()?;
        }
        Ok(Ok(result))
    }

    fn output(&mut self, key: &str, output: Output) -> Result<()> {
        let j = self.sessions.get_mut(key).unwrap();
        let mut next = None;
        let mut send_snapshot = false;
        match output {
            Output::Continuation => {
                if j.info.summary.status != Status::Idle {
                    return Ok(());
                }
                j.start_continuation();
            }
            Output::Process(pid) => {
                if let Some(runtime) = self.runtimes.get_mut(key) {
                    runtime.pid = Some(pid);
                }
                return Ok(());
            }
            Output::Commands(commands) => {
                if let Some(runtime) = self.runtimes.get_mut(key) {
                    runtime.available = commands;
                }
                return Ok(());
            }
            Output::Transcript(messages) => {
                if j.info.summary.active_turn_id.is_some()
                    || j.info.summary.status != Status::Working
                {
                    return Ok(());
                }
                let mut turn = None;
                for (kind, text) in messages {
                    if kind == Kind::User || turn.is_none() {
                        turn = Some(id());
                    }
                    j.info.summary.active_turn_id = turn.clone();
                    j.put(id(), kind, State::Done, text, json!({}));
                    j.info.summary.active_turn_id = None;
                }
                j.commit(None)?;
                return Ok(());
            }
            Output::OpenElsewhere => {
                send_snapshot =
                    !j.info.summary.open_elsewhere && j.info.summary.active_turn_id.is_none();
                j.info.summary.open_elsewhere = true;
                j.binding = None;
                j.finish("failed", Status::Failed, None);
            }
            Output::Ready {
                reference,
                imported,
                negotiated,
            } => {
                j.info.summary.open_elsewhere = false;
                j.thread = Some(reference);
                if let Some(caps) = negotiated {
                    j.info.capabilities = *caps;
                    j.info.capabilities.steer &= self.holder_steer;
                } else {
                    j.info.capabilities.resume = true;
                }
                if j.info.summary.status == Status::Working
                    && j.info.summary.active_turn_id.is_none()
                {
                    j.status(Status::Idle);
                    send_snapshot = imported;
                } else {
                    j.status(j.info.summary.status);
                }
            }
            Output::Exit(_) if lifecycle::can_sleep(j) => {
                return self.sleep_agent(key);
            }
            Output::Exit(message) => {
                j.info.summary.open_elsewhere = false;
                j.finish("failed", Status::Failed, Some(message));
                j.binding = None;
            }
            _ if j.info.summary.active_turn_id.is_none() => return Ok(()),
            Output::End(outcome, error) => {
                // End closes one turn. Only a lost provider connection invalidates its binding.
                j.finish(&outcome, Status::Idle, error);
                if let Some(queued) = j.queue.first().cloned() {
                    let allowed = j.info.summary.bot_id.as_ref().is_none_or(|id| {
                        self.bots_enabled && self.bots.iter().any(|b| &b.id == id && !b.paused)
                    });
                    if outcome == "completed" && !j.stopping && allowed {
                        j.emit("queue.removed", json!({"item_id":queued.id}));
                        j.start_message(queued.id, queued.text.clone(), &queued.attachments);
                        next = Some(Input::Start(queued.text, queued.attachments, None));
                    } else {
                        j.clear_queue();
                    }
                }
            }
            Output::Steered(item, accepted) => j.finish_steer(&item, accepted),
            Output::Resolved(action) => {
                if !j.item(&action).is_some_and(|i| i.state == State::Pending) {
                    return Ok(());
                }
                j.patch(&action, State::Cancelled);
                j.status(Status::Working);
            }
            Output::Item(item, kind, state, mut text, mut meta) => {
                if text.is_empty()
                    && state != State::Streaming
                    && matches!(
                        kind,
                        Kind::Progress | Kind::Plan | Kind::Assistant | Kind::ToolResult
                    )
                    && let Some(previous) = j.item(&item)
                {
                    text.clone_from(&previous.text);
                }
                if text.len() > MAX_TEXT * 4
                    || (state == State::Pending && j.info.summary.pending_count >= 8)
                {
                    return self.output(key, Output::Exit("provider item limit exceeded".into()));
                }
                if state == State::Pending {
                    meta["action_id"] = json!(item);
                    meta["blocking"] = json!(kind != Kind::Question || meta["blocking"] != false);
                }
                j.put(item, kind, state, text, meta);
                if state == State::Pending {
                    j.status(Status::Working);
                }
            }
            Output::Delta(item, kind, mut delta) => {
                if j.item(&item).is_none() {
                    j.put(
                        item.clone(),
                        kind,
                        State::Streaming,
                        String::new(),
                        Value::Null,
                    );
                }
                let before = j.item(&item).unwrap().text.len();
                if kind == Kind::ToolResult && before + delta.len() > MAX_TEXT {
                    if before >= MAX_TEXT {
                        return Ok(());
                    }
                    delta = provider::limited(&delta, MAX_TEXT - before);
                }
                if before + delta.len() > MAX_TEXT * 4 {
                    return self.output(key, Output::Exit("message limit exceeded".into()));
                }
                let bytes = delta.len();
                j.emit("item.append_text", json!({"item_id":item,"delta":delta}));
                if self.defer(key, bytes) {
                    return Ok(());
                }
                return self.commit(key, None);
            }
        }
        if send_snapshot {
            let snapshot = event_bytes(&Event {
                event: "session.snapshot".into(),
                data: json!(j.snapshot()),
            });
            for client in self
                .clients
                .values()
                .filter(|c| c.subscriptions.contains(key))
            {
                let _ = client.out.try_send(snapshot.clone());
            }
        }
        // The receipt, dequeue and next turn are durable before another provider call.
        if next.is_some() {
            j.record_input()?;
        }
        let failed = j.info.summary.status == Status::Failed;
        self.commit(key, None)?;
        if failed {
            self.sleep_agent(key)?;
        }
        if let Some(input) = next {
            Control::Send(key.into(), input).send()?;
        }
        Ok(())
    }
}

fn valid_answers(meta: &Value, answers: &Value) -> bool {
    let (Some(questions), Some(fields)) = (meta["questions"].as_array(), answers.as_object())
    else {
        return false;
    };
    !questions.is_empty()
        && questions.len() == fields.len()
        && answers.to_string().len() <= MAX_TEXT
        && questions.iter().all(|q| {
            let Some(values) = q["id"]
                .as_str()
                .and_then(|k| fields.get(k))
                .and_then(|f| f["answers"].as_array())
            else {
                return false;
            };
            let options = q["options"].as_array().filter(|o| !o.is_empty());
            !values.is_empty()
                && (values.len() == 1 || q["multiSelect"] == true)
                && values.iter().all(|v| {
                    v.as_str().is_some_and(|text| !text.trim().is_empty())
                        && (q["isOther"] != false
                            || options.is_none_or(|opts| opts.iter().any(|o| o["label"] == *v)))
                })
        })
}
