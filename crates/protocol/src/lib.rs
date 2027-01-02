//! Shared v1 wire types. Rust clients use the same serde model as the daemon.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;

pub mod git;
pub mod work;
pub mod workspace;

pub const MAX_ATTACHMENTS: usize = 8;
pub const MAX_UPLOAD: usize = 16 * 1024 * 1024;
pub const UPLOAD_CHUNK: usize = 192 * 1024;

pub fn image_path(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .and_then(|x| x.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp"
            )
        })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSource {
    pub model_provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelOption {
    pub id: String,
    pub name: String,
    pub source: ModelSource,
    pub provider_name: String,
    pub current: bool,
    #[serde(default)]
    pub controls: ModelControls,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelControls {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Capabilities>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub needs_probe: bool,
    pub effort_levels: Vec<String>,
    pub default_effort: Option<String>,
    pub service_tiers: Vec<String>,
    pub default_service_tier: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RunSettings {
    pub effort: Option<String>,
    pub service_tier: Option<String>,
    pub permission_mode: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnOptions {
    pub model: String,
    pub source: ModelSource,
    pub settings: RunSettings,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Bot {
    pub id: String,
    pub revision: u64,
    pub name: String,
    pub avatar: String,
    pub group: String,
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_source: Option<ModelSource>,
    pub instructions: String,
    pub folder: String,
    pub paused: bool,
    pub task: String,
    pub every_minutes: u32,
    pub next_run: Option<u64>,
    pub last_error: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatLocation {
    /// Use the host's date at creation time. An empty root selects Documents/Helmr.
    Daily { root: String },
    /// Forked chats and delegated tasks retain their existing working directory.
    Existing,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BotRef {
    pub id: String,
    pub revision: u64,
    pub home: bool,
}

pub const VERSION: u32 = 1;
pub const MAX_FRAME: usize = 4 * 1024 * 1024;
pub const MAX_TEXT: usize = 64 * 1024;

pub fn home() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("HELMR_HOME") {
        return Some(dir.into());
    }
    #[cfg(windows)]
    return std::env::var_os("LOCALAPPDATA")
        .map(|p| PathBuf::from(p).join("NumScope").join("Helmr"));
    #[cfg(unix)]
    std::env::home_dir().map(|p| p.join(".config/helmr"))
}

/// Files in the user's application data directory inherit its ACL on Windows.
pub fn private_file() -> std::fs::OpenOptions {
    let mut file = std::fs::OpenOptions::new();
    file.write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut file, 0o600);
    file
}

pub fn open_input(path: impl AsRef<std::path::Path>) -> std::io::Result<std::fs::File> {
    let mut file = std::fs::OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut file, libc::O_NONBLOCK);
    file.read(true).open(path)
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Request {
    pub id: Value,
    #[serde(flatten)]
    pub command: Command,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CompletionSource {
    Files {
        query: String,
        /// Include directories and return a bounded index for an empty query.
        #[serde(default)]
        index: bool,
    },
    Agent {
        provider: String,
        profile: Option<String>,
        session: Option<String>,
        #[serde(default)]
        extended: bool,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentCommand {
    pub invocation: String,
    pub description: String,
    pub skill: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Completions {
    Files { paths: Vec<String>, truncated: bool },
    Commands(Vec<AgentCommand>),
}

/// The local client's SSH payloads can change while the gateway stays alive.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SshBundle {
    pub version: String,
    pub core: PathBuf,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", deny_unknown_fields)]
pub enum Command {
    #[serde(rename = "hello")]
    Hello {
        protocol: u32,
        token: String,
        client: String,
    },
    #[serde(rename = "core.status")]
    Status {},
    #[serde(rename = "core.restart")]
    Restart {},
    #[serde(rename = "core.resources")]
    Resources {},
    #[serde(rename = "core.stop")]
    Stop {},
    #[serde(rename = "core.stop_if_idle")]
    StopIfIdle {},
    #[serde(rename = "provider.list")]
    Providers {},
    #[serde(rename = "provider.inspect")]
    InspectProviders {},
    #[serde(rename = "provider.set_path")]
    SetProviderPath {
        provider: String,
        path: Option<String>,
    },
    #[serde(rename = "provider.threads")]
    Threads {
        #[serde(default)]
        ticket: String,
        provider: String,
        folders: Vec<String>,
        cursor: Option<String>,
    },
    #[serde(rename = "session.open_thread")]
    OpenThread {
        op_id: String,
        handle: String,
        model: Option<String>,
        model_source: Option<ModelSource>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        permission_mode: Option<String>,
    },
    #[serde(rename = "provider.preview")]
    Preview { handle: String },
    #[serde(rename = "session.fork")]
    ForkThread { op_id: String, source: String },
    #[serde(rename = "workspace.complete")]
    Complete {
        cwd: String,
        source: CompletionSource,
    },
    #[serde(rename = "provider.models")]
    Models {
        provider: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        refresh: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
    },
    #[serde(rename = "work.diff")]
    WorkDiff {
        task: String,
        index: usize,
        apply: Option<String>,
    },
    #[serde(rename = "work.update")]
    Work { action: Box<work::Action> },
    #[serde(rename = "bot.list")]
    Bots {},
    #[serde(rename = "bot.enable")]
    BotEnable { enabled: bool },
    #[serde(rename = "bot.save")]
    BotSave { bot: Box<Bot> },
    #[serde(rename = "bot.delete")]
    BotDelete { id: String, revision: u64 },
    #[serde(rename = "workspace.get")]
    WorkspaceGet {
        #[serde(default)]
        watch: bool,
    },
    #[serde(rename = "workspace.save")]
    WorkspaceSave {
        revision: u64,
        workspace: Box<workspace::Workspace>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hosts: Option<Vec<String>>,
    },
    #[serde(rename = "machine.list")]
    Machines {
        #[serde(default)]
        watch: bool,
    },
    #[serde(rename = "machine.open")]
    MachineOpen {
        host: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        install: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bundle: Option<SshBundle>,
    },
    #[serde(rename = "workspace.git")]
    Git {
        space: String,
        ticket: String,
        with_branches: bool,
        action: git::Action,
    },
    #[serde(rename = "operation.get")]
    Operation { op_id: String },
    #[serde(rename = "session.list")]
    List {
        #[serde(default)]
        watch: bool,
        cursor: Option<String>,
        limit: Option<usize>,
        status: Option<Status>,
        cwd: Option<String>,
    },
    #[serde(rename = "session.create")]
    Create {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        chat: Option<ChatLocation>,
        op_id: String,
        provider: String,
        cwd: String,
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_source: Option<ModelSource>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        settings: Option<RunSettings>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bot: Option<BotRef>,
    },
    #[serde(rename = "session.subscribe")]
    Subscribe {
        session: String,
        from_seq: Option<u64>,
    },
    #[serde(rename = "session.unsubscribe")]
    Unsubscribe { session: String },
    #[serde(rename = "session.history")]
    History {
        session: String,
        before: u64,
        limit: usize,
    },
    #[serde(rename = "session.close")]
    Close { session: String, op_id: String },
    #[serde(rename = "session.resume")]
    Resume { session: String, op_id: String },
    #[serde(rename = "session.permission")]
    Permission {
        session: String,
        op_id: String,
        mode: String,
    },
    #[serde(rename = "attachment.put")]
    AttachmentPut {
        name: String,
        offset: usize,
        data: String,
        last: bool,
    },
    #[serde(rename = "message.send")]
    Send {
        session: String,
        op_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<Box<TurnOptions>>,
        mode: String,
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
    },
    #[serde(rename = "queue.steer")]
    SteerQueued {
        session: String,
        op_id: String,
        item_id: String,
        turn_id: String,
    },
    #[serde(rename = "queue.cancel")]
    CancelQueued {
        session: String,
        op_id: String,
        item_id: String,
    },
    #[serde(rename = "run.interrupt")]
    Interrupt {
        session: String,
        op_id: String,
        turn_id: String,
    },
    #[serde(rename = "approval.answer")]
    Approve {
        session: String,
        op_id: String,
        turn_id: String,
        action_id: String,
        decision: String,
    },
    #[serde(rename = "question.answer")]
    Answer {
        session: String,
        op_id: String,
        turn_id: String,
        action_id: String,
        answers: Value,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Error {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    pub id: Value,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Error>,
}

#[derive(Debug, Copy, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Idle,
    Working,
    Blocked,
    Failed,
    Closed,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Capabilities {
    pub interrupt: bool,
    pub approvals: bool,
    pub questions: bool,
    pub resume: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<bool>,
    pub images: bool,
    pub steer: bool,
    pub queue: bool,
    pub model_pick: bool,
    #[serde(default)]
    pub turn_options: bool,
    #[serde(default)]
    pub instructions: bool,
    pub effort_levels: Vec<String>,
    pub permission_modes: Vec<String>,
    #[serde(default)]
    pub permission_change: bool,
    pub slash_commands: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Summary {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_name: Option<String>,
    #[serde(default)]
    pub bot_home: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub chat: bool,
    pub provider: String,
    pub cwd: String,
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_source: Option<ModelSource>,
    #[serde(default)]
    pub settings: RunSettings,
    pub title: Option<String>,
    pub status: Status,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub open_elsewhere: bool,
    pub seq: u64,
    pub active_turn_id: Option<String>,
    pub pending_count: usize,
    pub last_completed_seq: Option<u64>,
    pub updated_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    #[serde(flatten)]
    pub summary: Summary,
    pub created_at: u64,
    pub capabilities: Capabilities,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    User,
    Assistant,
    ToolCall,
    ToolResult,
    Diff,
    Progress,
    Plan,
    Attachment,
    Approval,
    Question,
    Notice,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Streaming,
    Pending,
    Done,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    pub session: String,
    pub turn_id: Option<String>,
    pub created_seq: u64,
    pub updated_seq: u64,
    pub kind: Kind,
    pub state: State,
    pub text: String,
    pub blocks: Vec<Value>,
    pub meta: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub event: String,
    pub data: Value,
}

pub const MAX_QUEUED: usize = 4;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueuedMessage {
    pub id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steering: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub session: String,
    pub seq: u64,
    pub info: Session,
    pub items: Vec<Item>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queue: Vec<QueuedMessage>,
    pub before: Option<u64>,
}

pub fn default_chat_root() -> Option<std::path::PathBuf> {
    dirs::document_dir()
        .or_else(|| std::env::home_dir().map(|home| home.join("Documents")))
        .map(|documents| documents.join("Helmr"))
}
