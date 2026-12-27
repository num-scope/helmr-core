//! Registration is the single allowlist for discovery, model catalogs,
//! capability negotiation, launch and per-turn binding constraints.
use super::{Input, Sink, codex, grok, pi};
use helmr_protocol::{Capabilities, ModelOption, Summary, TurnOptions};
use std::path::PathBuf;
use tokio::sync::mpsc;

#[derive(Clone, Copy, PartialEq)]
enum Transport {
    Codex,
    Pi,
    AcpGrok,
}

pub(crate) struct Driver {
    pub id: &'static str,
    pub name: &'static str,
    transport: Transport,
    pub catalog: fn(Option<&str>) -> Result<Vec<ModelOption>, &'static str>,
    permissions: &'static [&'static str],
    resume: bool,
    questions: bool,
}

pub(crate) const DRIVERS: &[Driver] = &[
    Driver {
        id: "codex",
        name: "Codex",
        transport: Transport::Codex,
        catalog: crate::codex_config::models,
        permissions: &["read-only", "workspace-write", "danger-full-access"],
        resume: true,
        questions: true,
    },
    Driver {
        id: "pi",
        name: "Pi",
        transport: Transport::Pi,
        catalog: |_| crate::pi_config::models(),
        permissions: &[],
        resume: false,
        questions: false,
    },
    Driver {
        id: "grok",
        name: "Grok",
        transport: Transport::AcpGrok,
        catalog: |_| crate::grok_config::models(),
        permissions: &["on-request", "auto", "always-approve"],
        resume: true,
        questions: false,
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

impl Driver {
    pub fn protocol(&self) -> &'static str {
        match self.transport {
            Transport::Codex => "codex-app-server",
            Transport::Pi => "pi-rpc",
            Transport::AcpGrok => "acp",
        }
    }
    pub fn capabilities(&self) -> Capabilities {
        Capabilities {
            interrupt: true,
            queue: true,
            approvals: !self.permissions.is_empty(),
            questions: self.questions,
            resume: self.resume,
            instructions: true,
            model_pick: true,
            turn_options: true,
            images: true,
            permission_modes: self.permissions.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }
    pub fn can_update(&self, s: &Summary, next: &TurnOptions) -> bool {
        match self.transport {
            Transport::Codex => s.model_source.as_ref() == Some(&next.source),
            Transport::AcpGrok => s.settings.permission_mode == next.settings.permission_mode,
            Transport::Pi => true,
        }
    }
    pub fn apply_defaults(&self, model: &ModelOption, settings: &mut helmr_protocol::RunSettings) {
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
            Transport::Codex => codex::run(sink, rx, path, summary, instructions, resume).await,
            Transport::Pi => pi::run(sink, rx, path, summary, instructions).await,
            Transport::AcpGrok => grok::run(sink, rx, path, summary, instructions, resume).await,
        }
    }
}
