mod codex;
pub(crate) use codex::review;
mod driver;
pub(crate) use driver::{DRIVERS, capabilities, driver};
mod grok;
mod pi;
use crate::{EngineMsg, id};
use anyhow::{Context, Result, bail, ensure};
use helmr_protocol::{Kind, MAX_TEXT, State};
use serde_json::{Value, json};
use std::{path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    process::{ChildStdin, Command},
    sync::mpsc,
    time::timeout,
};

pub enum Input {
    Start(
        String,
        Vec<String>,
        Option<Box<helmr_protocol::TurnOptions>>,
    ),
    Interrupt,
    Answer(String, Value),
}

pub enum Output {
    Commands(Vec<helmr_protocol::AgentCommand>),
    Ready(String),
    Delta(String, Kind, String),
    Item(String, Kind, State, String, Value),
    Resolved(String),
    End(&'static str, Option<String>),
    Exit(String),
}

pub struct Runtime {
    pub available: Vec<helmr_protocol::AgentCommand>,
    pub generation: String,
    pub commands: mpsc::Sender<Input>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Sink {
    session: String,
    generation: String,
    tx: mpsc::Sender<EngineMsg>,
}

impl Sink {
    async fn emit(&self, output: Output) -> Result<()> {
        self.tx
            .send(EngineMsg::Provider(
                self.session.clone(),
                self.generation.clone(),
                output,
            ))
            .await
            .map_err(|_| anyhow::anyhow!("service stopped"))
    }
}

pub fn spawn(
    tx: mpsc::Sender<EngineMsg>,
    summary: &helmr_protocol::Summary,
    executable: Option<PathBuf>,
    instructions: Option<String>,
    thread: Option<String>,
) -> Runtime {
    let summary = summary.clone();
    let (commands, rx) = mpsc::channel(16);
    let generation = id();
    let sink = Sink {
        session: summary.id.clone(),
        generation: generation.clone(),
        tx,
    };
    let task = tokio::spawn(async move {
        let result = match (driver(&summary.provider), executable) {
            (Some(driver), Some(path)) => {
                driver
                    .run(&sink, rx, path, summary, instructions, thread)
                    .await
            }
            (None, None) if summary.provider == "fake" => fake(&sink, rx).await,
            _ => Err(anyhow::anyhow!("provider unavailable")),
        };
        if let Err(err) = result {
            let _ = sink.emit(Output::Exit(err.to_string())).await;
        }
    });
    Runtime {
        available: Vec::new(),
        generation,
        commands,
        task,
    }
}

async fn fake(sink: &Sink, mut rx: mpsc::Receiver<Input>) -> Result<()> {
    while let Some(cmd) = rx.recv().await {
        let text = match cmd {
            Input::Start(text, _, _) if text == "/wait" => continue,
            Input::Start(text, _, _) if text == "/approve" || text == "/question" => {
                let (kind, meta) = if text == "/approve" {
                    (Kind::Approval, json!({"options":["accept","decline"]}))
                } else {
                    (
                        Kind::Question,
                        json!({"questions":[{"id":"name","question":"Name?"}]}),
                    )
                };
                sink.emit(Output::Item(id(), kind, State::Pending, text, meta))
                    .await?;
                continue;
            }
            Input::Start(text, _, _) => text,
            Input::Answer(_, _) => "Answered".to_string(),
            Input::Interrupt => {
                sink.emit(Output::End("interrupted", None)).await?;
                continue;
            }
        };
        let key = id();
        for delta in ["**fake**\n\n".to_string(), text] {
            sink.emit(Output::Delta(key.clone(), Kind::Assistant, delta))
                .await?;
        }
        sink.emit(Output::End("completed", None)).await?;
    }
    Ok(())
}

async fn write(stdin: &mut ChildStdin, msg: Value) -> Result<()> {
    let mut line = serde_json::to_vec(&msg)?;
    line.push(b'\n');
    timeout(Duration::from_secs(10), stdin.write_all(&line))
        .await
        .context("Agent write timeout")??;
    Ok(())
}

fn attachments(mut text: String, paths: Vec<String>) -> Result<(String, Vec<Value>)> {
    use base64::prelude::*;
    use std::{io::Read, os::unix::fs::OpenOptionsExt};
    let mut images = Vec::new();
    let mut left = 16 * 1024 * 1024;
    for path in paths {
        if !helmr_protocol::image_path(&path) {
            text.push_str(&format!("\nAttached file: {path:?}"));
            continue;
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)?;
        ensure!(file.metadata()?.is_file(), "图片不可用");
        let mut data = Vec::new();
        file.take(left as u64 + 1).read_to_end(&mut data)?;
        ensure!(data.len() <= left, "图片合计不能超过 16 MiB");
        left -= data.len();
        let mime = if data.starts_with(b"\x89PNG\r\n\x1a\n") {
            "image/png"
        } else if data.starts_with(b"\xff\xd8\xff") {
            "image/jpeg"
        } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
            "image/webp"
        } else {
            bail!("图片格式无效")
        };
        images.push(json!({"type":"image","mimeType":mime,"data":BASE64_STANDARD.encode(&data)}));
    }
    Ok((text, images))
}

struct ProcessGroup(i32);
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        // The child starts a dedicated process group before exec.
        unsafe {
            libc::kill(-self.0, libc::SIGKILL);
        }
    }
}

struct AppServer {
    _group: ProcessGroup,
    _child: tokio::process::Child,
    stdin: ChildStdin,
    stdout: BufReader<tokio::process::ChildStdout>,
    buf: Vec<u8>,
}

impl AppServer {
    fn launch(command: &mut Command) -> Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .context("无法启动智能体进程")?;
        let _group = ProcessGroup(child.id().context("missing process id")? as i32);
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Ok(Self {
            _child: child,
            _group,
            stdin,
            stdout,
            buf: Vec::new(),
        })
    }
}

mod items;
pub(super) fn limited(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.into();
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n… [输出已截断]", &text[..end])
}
