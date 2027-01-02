//! Registration is the single allowlist for discovery, model catalogs,
//! capability negotiation, launch and per-turn binding constraints.
use super::{Input, Sink, acp, claude, codex, pi};
use helmr_protocol::{AgentCommand, Capabilities, ModelOption, Summary, TurnOptions};
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

#[derive(Clone, Copy, PartialEq)]
enum Transport {
    Claude,
    Codex,
    Pi,
    AcpGrok,
    Antigravity,
}

type Catalog = fn(Option<&str>, &[ModelOption]) -> Result<Vec<ModelOption>, &'static str>;

pub(crate) struct Driver {
    pub id: &'static str,
    pub name: &'static str,
    transport: Transport,
    pub catalog: Catalog,
    permissions: &'static [&'static str],
    resume: bool,
}

pub(crate) const DRIVERS: &[Driver] = &[
    Driver {
        id: "codex",
        name: "Codex",
        transport: Transport::Codex,
        catalog: crate::codex_config::models,
        permissions: &[
            "read-only",
            "workspace-write",
            "auto-review",
            "danger-full-access",
            "native",
        ],
        resume: true,
    },
    Driver {
        id: "claude",
        name: "Claude Code",
        transport: Transport::Claude,
        catalog: crate::claude_config::models,
        permissions: &[
            "on-request",
            "read-only",
            "plan",
            "workspace-write",
            "auto",
            "dont-ask",
            "danger-full-access",
            "native",
        ],
        resume: true,
    },
    Driver {
        id: "antigravity",
        name: "Antigravity",
        transport: Transport::Antigravity,
        catalog: |_, rows| {
            Ok(if rows.is_empty() {
                vec![acp::antigravity::model("default")]
            } else {
                rows.to_vec()
            })
        },
        permissions: &[
            "on-request",
            "plan",
            "workspace-write",
            "auto",
            "always-approve",
            "native",
        ],
        resume: true,
    },
    Driver {
        id: "pi",
        name: "Pi",
        transport: Transport::Pi,
        catalog: |_, rows| crate::pi_config::models(rows),
        // Older desktops automatically select "native" when it is advertised.
        permissions: &["read-only", "on-request", "danger-full-access", "pi-native"],
        resume: true,
    },
    Driver {
        id: "grok",
        name: "Grok",
        transport: Transport::AcpGrok,
        catalog: |_, rows| crate::grok_config::models(rows),
        permissions: &["on-request", "auto", "always-approve", "native"],
        resume: true,
    },
];

pub(crate) fn driver(id: &str) -> Option<&'static Driver> {
    DRIVERS.iter().find(|d| d.id == id)
}

pub(crate) fn capabilities(id: &str) -> Capabilities {
    if let Some(driver) = driver(id) {
        return driver.capabilities();
    }
    if id == "fake" {
        return Capabilities {
            interrupt: true,
            queue: true,
            approvals: true,
            questions: true,
            images: true,
            ..Default::default()
        };
    }
    Capabilities::default()
}

pub(super) fn command(
    entry: &serde_json::Value,
    prefix: char,
    skill: bool,
) -> Option<AgentCommand> {
    let name = entry["name"].as_str()?;
    if name.is_empty()
        || name.len() > 256
        || name.contains(char::is_whitespace)
        || name.contains(char::is_control)
        || entry["enabled"] == false
        || entry["userInvocable"] == false
    {
        return None;
    }
    let description = super::limited(entry["description"].as_str().unwrap_or_default(), 512);
    Some(AgentCommand {
        invocation: format!("{prefix}{name}"),
        description: description.split_whitespace().collect::<Vec<_>>().join(" "),
        skill,
    })
}

impl Driver {
    pub fn executable(&self) -> &'static str {
        match self.transport {
            Transport::Antigravity => "agy",
            _ => self.id,
        }
    }

    pub(crate) async fn probe(
        &self,
        path: PathBuf,
        cwd: &Path,
        target: Option<&str>,
    ) -> anyhow::Result<Vec<ModelOption>> {
        match self.transport {
            Transport::Codex => codex::models(path, cwd).await,
            Transport::Claude => claude::models(&path, cwd).await,
            Transport::Pi => pi::models(&path, cwd).await,
            Transport::AcpGrok => acp::grok::models(path, cwd).await,
            Transport::Antigravity => acp::antigravity::models(path, cwd, target).await,
        }
    }

    pub(crate) async fn commands(
        &self,
        path: PathBuf,
        cwd: &Path,
        profile: Option<&str>,
    ) -> anyhow::Result<Vec<AgentCommand>> {
        let (data, prefix) = match self.transport {
            Transport::Claude => return claude::commands(&path, cwd).await,
            Transport::Codex => (codex::catalog(path, cwd, profile).await?, '$'),
            Transport::Pi => (pi::commands(&path, cwd).await?, '/'),
            Transport::Antigravity => return acp::antigravity::commands(path, cwd).await,
            Transport::AcpGrok => (acp::grok::skills(path, cwd).await?, '/'),
        };
        let mut commands = Vec::new();
        if self.transport == Transport::Codex {
            let mut add = |name: &str, description: &str| {
                commands.push(AgentCommand {
                    invocation: name.into(),
                    description: description.into(),
                    skill: false,
                })
            };
            add("/review", "审查未提交的改动，或在命令后指定审查要求");
            add("/compact", "压缩当前对话的上下文，保留聊天记录");
        }
        let mut seen = std::collections::HashSet::new();
        for entry in data
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("invalid command list"))?
        {
            let skill = self.transport != Transport::Pi || entry["source"] == "skill";
            if let Some(item) = command(entry, prefix, skill)
                && seen.insert(item.invocation.clone())
            {
                commands.push(item);
            }
        }
        commands.sort_by(|a, b| (a.skill, &a.invocation).cmp(&(b.skill, &b.invocation)));
        Ok(commands)
    }

    pub fn protocol(&self) -> &'static str {
        match self.transport {
            Transport::Claude => "claude-stream-json",
            Transport::Codex => "codex-app-server",
            Transport::Pi => "pi-rpc",
            Transport::AcpGrok | Transport::Antigravity => "acp",
        }
    }
    pub fn capabilities(&self) -> Capabilities {
        Capabilities {
            interrupt: true,
            steer: matches!(self.transport, Transport::Codex | Transport::Pi),
            queue: true,
            approvals: !self.permissions.is_empty(),
            questions: true,
            resume: self.resume,
            instructions: true,
            model_pick: true,
            slash_commands: true,
            turn_options: true,
            images: true,
            permission_modes: self.permissions.iter().map(|s| s.to_string()).collect(),
            permission_change: self.resume && !self.permissions.is_empty(),
            ..Default::default()
        }
    }
    pub fn can_update(&self, s: &Summary, next: &TurnOptions) -> bool {
        match self.transport {
            Transport::Codex => {
                s.model_source.as_ref() == Some(&next.source)
                    && (next.settings.permission_mode.as_deref() != Some("native")
                        || s.settings.permission_mode == next.settings.permission_mode)
            }
            Transport::AcpGrok | Transport::Antigravity | Transport::Pi | Transport::Claude => {
                s.settings.permission_mode == next.settings.permission_mode
            }
        }
    }
    pub fn apply_defaults(&self, model: &ModelOption, settings: &mut helmr_protocol::RunSettings) {
        if self.transport == Transport::Antigravity && settings.permission_mode.is_none() {
            settings.permission_mode = Some("on-request".into());
        }
        // Codex retains prior overrides. Explicitly reset when changing models.
        if self.transport == Transport::Codex {
            if settings.effort.is_none() {
                settings.effort = model.controls.default_effort.clone();
            }
            if settings.service_tier.is_none() {
                settings.service_tier = model.controls.default_service_tier.clone();
            }
        }
    }
    pub(super) async fn run(
        &self,
        sink: &Sink,
        rx: mpsc::Receiver<Input>,
        path: PathBuf,
        summary: Summary,
        instructions: Option<String>,
        resume: Option<String>,
    ) -> anyhow::Result<()> {
        match self.transport {
            Transport::Claude => claude::run(sink, rx, path, summary, instructions, resume).await,
            Transport::Codex => codex::run(sink, rx, path, summary, instructions, resume).await,
            Transport::Pi => pi::run(sink, rx, path, summary, instructions, resume).await,
            Transport::AcpGrok | Transport::Antigravity => {
                acp::run(sink, rx, path, summary, instructions, resume).await
            }
        }
    }
}
