//! The long-lived daemon owns provider tasks and their process groups. A replaceable
//! engine owns the journal, public socket and policy. Only inherited pipes cross
//! this boundary. Never replay an input after a crash.
use crate::{
    ipc::bounded_frame,
    provider::{self, Input, Output},
};
use anyhow::{Result, ensure};
use helmr_protocol::{AgentCommand, Summary};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    io::Write,
    path::PathBuf,
    sync::Arc,
};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    process::Child,
    sync::mpsc,
};

const MAX_WIRE: usize = 64 * 1024 * 1024;
const WINDOW: usize = 256;

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Binding {
    pub generation: String,
    pub inputs: u64,
    pub received: u64,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Live {
    pub generation: String,
    pub inputs: u64,
    pub pid: Option<u32>,
    pub available: Vec<AgentCommand>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Welcome {
    pub holder_pid: u32,
    #[serde(default)]
    pub holder_version: String,
    #[serde(default)]
    pub desktop_independent: bool,
    #[serde(default)]
    pub steer: bool,
    pub fake: bool,
    pub live: HashMap<String, Live>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Event {
    pub session: String,
    pub generation: String,
    pub seq: u64,
    pub output: Output,
}

#[derive(Serialize, Deserialize)]
pub(crate) enum Control {
    Start {
        generation: String,
        summary: Box<Summary>,
        executable: Option<PathBuf>,
        instructions: Option<String>,
        thread: Option<String>,
        importing: bool,
    },
    Send(String, Input),
    Release(String),
    Ack(String, u64),
}

fn line(value: &impl Serialize) -> Result<Vec<u8>> {
    let mut data = serde_json::to_vec(value)?;
    ensure!(data.len() <= MAX_WIRE, "holder frame too large");
    data.push(b'\n');
    Ok(data)
}

impl Control {
    // Called only on the engine's dedicated blocking thread.
    pub fn send(self) -> Result<()> {
        let mut pipe = std::io::stdout().lock();
        pipe.write_all(&line(&self)?)?;
        pipe.flush()?;
        Ok(())
    }
}

pub(crate) async fn attach(tx: mpsc::Sender<crate::EngineMsg>) -> Result<Welcome> {
    let mut input = BufReader::new(tokio::io::stdin());
    let hello =
        serde_json::from_slice(&bounded_frame(&mut input, &mut Vec::new(), MAX_WIRE).await?)?;
    tokio::spawn(async move {
        while let Ok(bytes) = bounded_frame(&mut input, &mut Vec::new(), MAX_WIRE).await {
            let Ok(event) = serde_json::from_slice(&bytes) else {
                break;
            };
            if tx.send(crate::EngineMsg::Provider(event)).await.is_err() {
                return;
            }
        }
        let _ = tx.send(crate::EngineMsg::Shutdown).await;
    });
    Ok(hello)
}

struct Saved {
    session: String,
    seq: u64,
    bytes: Arc<[u8]>,
}

pub struct Holder {
    manifest: Welcome,
    tasks: HashMap<String, provider::Runtime>,
    tx: mpsc::Sender<Event>,
    events: mpsc::Receiver<Event>,
    seq: u64,
    pending: VecDeque<Saved>,
}

impl Holder {
    pub fn new(fake: bool, desktop_independent: bool) -> Self {
        let (tx, events) = mpsc::channel(64);
        Self {
            manifest: Welcome {
                holder_pid: std::process::id(),
                holder_version: env!("CARGO_PKG_VERSION").into(),
                desktop_independent,
                steer: true,
                fake,
                live: HashMap::new(),
            },
            tasks: HashMap::new(),
            tx,
            events,
            seq: 0,
            pending: VecDeque::new(),
        }
    }

    fn release(&mut self, session: &str) {
        self.tasks.remove(session);
        self.manifest.live.remove(session);
        self.pending.retain(|e| e.session != session);
    }

    fn command(&mut self, command: Control) -> Result<()> {
        match command {
            Control::Start {
                generation,
                summary,
                executable,
                instructions,
                thread,
                importing,
            } => {
                let session = summary.id.clone();
                self.release(&session);
                let task = provider::spawn(
                    self.tx.clone(),
                    generation.clone(),
                    *summary,
                    executable,
                    instructions,
                    thread,
                    importing,
                );
                self.tasks.insert(session.clone(), task);
                self.manifest.live.insert(
                    session,
                    Live {
                        generation,
                        inputs: 0,
                        pid: None,
                        available: Vec::new(),
                    },
                );
            }
            Control::Send(session, input) => {
                let live = self
                    .manifest
                    .live
                    .get_mut(&session)
                    .ok_or_else(|| anyhow::anyhow!("unknown provider"))?;
                live.inputs += 1;
                if let Some(task) = self.tasks.get(&session)
                    && task.commands.try_send(input).is_err()
                {
                    // Fail just this provider. Keep its binding until the engine
                    // commits the failure, including if it restarts in between.
                    self.tasks.remove(&session);
                    let tx = self.tx.clone();
                    let generation = live.generation.clone();
                    tokio::spawn(async move {
                        let _ = tx
                            .send(Event {
                                session,
                                generation,
                                seq: 0,
                                output: Output::Exit("provider command queue unavailable".into()),
                            })
                            .await;
                    });
                }
            }
            Control::Release(session) => self.release(&session),
            Control::Ack(session, seq) => {
                self.pending.retain(|e| e.session != session || e.seq > seq)
            }
        }
        Ok(())
    }

    /// Retain unacknowledged frames across engine replacement. Stop reading
    /// providers when the window fills, but always drain engine commands.
    pub async fn relay(&mut self, child: &mut Child) -> Result<()> {
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let mut writer = child.stdin.take().unwrap();
        let mut buf = Vec::new();
        let mut queue: VecDeque<Arc<[u8]>> = VecDeque::from([line(&self.manifest)?.into()]);
        queue.extend(self.pending.iter().map(|s| s.bytes.clone()));
        let mut offset = 0;
        loop {
            let data = queue.front().map(|b| &b[offset..]).unwrap_or_default();
            let capacity = self.pending.len() < WINDOW
                && queue.len() < WINDOW
                && self.pending.iter().map(|p| p.bytes.len()).sum::<usize>() < MAX_WIRE;
            tokio::select! {
                bytes = bounded_frame(&mut reader, &mut buf, MAX_WIRE) => {
                    self.command(serde_json::from_slice(&bytes?)?)?;
                }
                result = writer.write(data), if !data.is_empty() => {
                    let count = result?;
                    ensure!(count != 0, "engine pipe closed");
                    offset += count;
                    if count == data.len() {
                        queue.pop_front();
                        offset = 0;
                    }
                }
                Some(mut event) = self.events.recv(), if capacity => {
                    let Some(live) = self.manifest.live.get_mut(&event.session) else { continue };
                    if live.generation != event.generation { continue; }
                    match &event.output {
                        Output::Process(pid) => live.pid = Some(*pid),
                        Output::Commands(commands) => live.available.clone_from(commands),
                        _ => {}
                    }
                    self.seq += 1;
                    event.seq = self.seq;
                    let bytes: Arc<[u8]> = line(&event)?.into();
                    queue.push_back(bytes.clone());
                    self.pending.push_back(Saved { session: event.session, seq: event.seq, bytes });
                }
            }
        }
    }
}
