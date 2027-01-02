mod activity;
mod claude;
mod codex;
pub(crate) use codex::review;
mod driver;
pub(crate) use driver::{DRIVERS, capabilities, driver};
mod acp;
pub(crate) use acp::antigravity;
mod history;
pub(crate) mod native;
mod pi;
use crate::{holder::Event, id};
use anyhow::{Context, Result, bail, ensure};
use helmr_protocol::{Kind, MAX_TEXT, State};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    process::{ChildStdin, Command},
    sync::mpsc,
    time::timeout,
};

#[derive(Serialize, Deserialize)]
pub enum Input {
    Start(
        String,
        Vec<String>,
        Option<Box<helmr_protocol::TurnOptions>>,
    ),
    Steer(String, String, Vec<String>),
    Interrupt,
    Answer(String, Value),
}

#[derive(Serialize, Deserialize)]
pub enum Output {
    Process(u32),
    Continuation,
    Commands(Vec<helmr_protocol::AgentCommand>),
    Ready {
        reference: String,
        imported: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        negotiated: Option<Box<helmr_protocol::Capabilities>>,
    },
    OpenElsewhere,
    Transcript(Vec<(Kind, String)>),
    Delta(String, Kind, String),
    Item(String, Kind, State, String, Value),
    Resolved(String),
    Steered(String, bool),
    End(String, Option<String>),
    Exit(String),
}

pub struct Runtime {
    pub commands: mpsc::Sender<Input>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Source {
    pub thread: Option<String>,
    pub importing: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_from: Option<String>,
}

struct Sink {
    importing: bool,
    fork_from: Option<String>,
    session: String,
    generation: String,
    tx: mpsc::Sender<Event>,
}

impl Sink {
    async fn ready(&self, reference: &str) -> Result<()> {
        self.emit(Output::Ready {
            reference: reference.to_owned(),
            imported: self.importing,
            negotiated: None,
        })
        .await
    }

    async fn emit(&self, output: Output) -> Result<()> {
        // Make each chunk independently replayable without materializing a
        // second copy of an entire native transcript in the wire buffer.
        if let Output::Transcript(messages) = output {
            let mut iter = messages.into_iter().peekable();
            while iter.peek().is_some() {
                self.publish(Output::Transcript(iter.by_ref().take(16).collect()))
                    .await?;
            }
            Ok(())
        } else {
            self.publish(output).await
        }
    }

    async fn publish(&self, output: Output) -> Result<()> {
        self.tx
            .send(Event {
                session: self.session.clone(),
                generation: self.generation.clone(),
                seq: 0,
                output,
            })
            .await
            .map_err(|_| anyhow::anyhow!("service stopped"))
    }
}

pub(crate) fn spawn(
    tx: mpsc::Sender<Event>,
    generation: String,
    summary: helmr_protocol::Summary,
    executable: Option<PathBuf>,
    instructions: Option<String>,
    source: Source,
) -> Runtime {
    let (commands, rx) = mpsc::channel(16);
    let sink = Sink {
        importing: source.importing,
        fork_from: source.fork_from,
        session: summary.id.clone(),
        generation,
        tx,
    };
    let task = tokio::spawn(async move {
        let result = match (driver(&summary.provider), executable) {
            (Some(driver), Some(path)) => {
                driver
                    .run(&sink, rx, path, summary, instructions, source.thread)
                    .await
            }
            (None, None) if summary.provider == "fake" => fake(&sink, rx).await,
            _ => Err(anyhow::anyhow!("provider unavailable")),
        };
        if let Err(err) = result {
            let _ = sink.emit(Output::Exit(err.to_string())).await;
        }
    });
    Runtime { commands, task }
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
            Input::Steer(item, _, _) => {
                sink.emit(Output::Steered(item, false)).await?;
                continue;
            }
            Input::Interrupt => {
                sink.emit(Output::End("interrupted".into(), None)).await?;
                continue;
            }
        };
        let key = id();
        for delta in ["**fake**\n\n".to_string(), text] {
            sink.emit(Output::Delta(key.clone(), Kind::Assistant, delta))
                .await?;
        }
        sink.emit(Output::End("completed".into(), None)).await?;
    }
    Ok(())
}

// Every pending form must be answerable using one distinct key per question.
fn valid_questions(questions: &Value) -> bool {
    let Some(list) = questions.as_array() else {
        return false;
    };
    let mut ids = std::collections::HashSet::new();
    !list.is_empty()
        && list.iter().all(|q| {
            q["id"]
                .as_str()
                .is_some_and(|k| !k.trim().is_empty() && ids.insert(k))
                && q["question"].as_str().is_some_and(|s| !s.trim().is_empty())
                && (q["options"].is_null()
                    || q["options"].as_array().is_some_and(|options| {
                        options
                            .iter()
                            .all(|o| o["label"].as_str().is_some_and(|s| !s.trim().is_empty()))
                    }))
        })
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
    use std::io::Read;
    let mut images = Vec::new();
    let mut left = 16 * 1024 * 1024;
    for path in paths {
        if !helmr_protocol::image_path(&path) {
            text.push_str(&format!("\nAttached file: {path:?}"));
            continue;
        }
        let file = helmr_protocol::open_input(&path)?;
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

#[cfg(unix)]
struct ProcessGroup(i32);
#[cfg(unix)]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        // The child starts a dedicated process group before exec.
        unsafe {
            libc::kill(-self.0, libc::SIGKILL);
        }
    }
}

#[cfg(windows)]
struct ProcessGroup {
    _job: std::os::windows::io::OwnedHandle,
}

fn spawn_agent(command: &mut Command) -> Result<(tokio::process::Child, ProcessGroup)> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        let child = command.process_group(0).spawn()?;
        let group = ProcessGroup(child.id().context("missing process id")? as i32);
        Ok((child, group))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::JobObjects::*;
        let child = command.creation_flags(0x08000000).spawn()?;
        // The job handle stays open until the session ends, including for npm launchers.
        unsafe {
            let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if handle.is_null() {
                return Err(std::io::Error::last_os_error().into());
            }
            let job = OwnedHandle::from_raw_handle(handle);
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&limits) as u32,
            ) == 0
                || AssignProcessToJobObject(
                    job.as_raw_handle(),
                    child.raw_handle().context("missing child handle")?,
                ) == 0
            {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok((child, ProcessGroup { _job: job }))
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
        let (mut child, _group) = spawn_agent(command).context("无法启动智能体进程")?;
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
