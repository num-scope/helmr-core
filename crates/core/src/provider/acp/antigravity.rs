//! Antigravity uses standard ACP string config values and exposes its catalog per session.
use super::{Client, Sink, option};
use crate::models::valid_id;
use anyhow::{Context, Result, ensure};
use helmr_protocol::{AgentCommand, ModelControls, ModelOption, ModelSource, Summary, TurnOptions};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use tokio::process::Command;

const LEVELS: &[&str] = &["none", "low", "medium", "high", "xhigh", "max"];

pub(crate) fn model(id: &str) -> ModelOption {
    ModelOption {
        id: id.into(),
        name: if id == "default" {
            "Antigravity · Default".into()
        } else {
            id.into()
        },
        current: id == "default",
        provider_name: "Google".into(),
        source: ModelSource {
            model_provider: "antigravity".into(),
            profile: None,
        },
        controls: ModelControls {
            effort_levels: LEVELS.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        },
    }
}

fn options<'a>(state: &'a Value, id: &str) -> impl Iterator<Item = &'a Value> {
    state["configOptions"]
        .as_array()
        .and_then(|list| list.iter().find(|o| o["id"] == id))
        .and_then(|o| o["options"].as_array())
        .into_iter()
        .flatten()
}

fn controls(state: &Value) -> ModelControls {
    let mut controls = ModelControls::default();
    for choice in options(state, "thought_level").take(32) {
        if let Some(level) = choice["value"].as_str().filter(|l| LEVELS.contains(l)) {
            controls.effort_levels.push(level.into());
        }
    }
    controls.default_effort = option(state, "thought_level")
        .filter(|s| controls.effort_levels.iter().any(|l| l == s))
        .map(str::to_owned);
    controls
}

fn catalog(state: &Value) -> Result<Vec<ModelOption>> {
    let selected = option(state, "model").or_else(|| state["models"]["currentModelId"].as_str());
    let mut seen = std::collections::HashSet::new();
    let mut models = Vec::new();
    let listed = state["models"]["availableModels"]
        .as_array()
        .into_iter()
        .flatten();
    for entry in options(state, "model").chain(listed) {
        let Some(id) = entry["value"]
            .as_str()
            .or_else(|| entry["modelId"].as_str())
            .filter(|id| valid_id(id) && *id != "default" && seen.insert(*id))
        else {
            continue;
        };
        ensure!(models.len() < 511, "Antigravity 模型列表过长");
        let mut item = model(id);
        if let Some(name) = entry["name"]
            .as_str()
            .filter(|s| !s.trim().is_empty() && s.len() <= 256 && !s.contains(char::is_control))
        {
            item.name = name.to_owned();
        }
        // thought_level describes the current model only. Never copy it to unrelated models.
        item.controls = ModelControls::default();
        if selected == Some(id) {
            item.current = true;
            item.controls = controls(state);
        }
        models.push(item);
    }
    ensure!(
        !models.is_empty(),
        "Antigravity 没有返回可用模型，请先在执行主机运行 agy 登录"
    );
    models.sort_by_key(|m| !m.current);
    let mut default = model("default");
    default.current = !models[0].current;
    default.controls = models[0].controls.clone();
    models.push(default);
    Ok(models)
}

fn launch<'a>(
    path: PathBuf,
    cwd: &Path,
    sink: Option<&'a Sink>,
    approve: bool,
) -> Result<Client<'a>> {
    let mut cmd = Command::new(path);
    cmd.current_dir(cwd).args(["acp", "--stdio"]);
    if approve {
        cmd.arg("--dangerously-skip-permissions");
    }
    Client::launch(&mut cmd, sink)
}

pub(super) fn question(method: &str, params: &Value) -> bool {
    method == "session/request_permission"
        && params["toolCall"]["toolCallId"]
            .as_str()
            .is_some_and(|s| s.starts_with("interaction_"))
}

fn permission_mode(permission: &str) -> Result<Option<&'static str>> {
    Ok(match permission {
        "on-request" | "always-approve" => Some("default"),
        "plan" => Some("plan"),
        "workspace-write" => Some("accept-edits"),
        "auto" => Some("auto"),
        "native" => None,
        _ => anyhow::bail!("Antigravity 不支持所选权限"),
    })
}

fn negotiate(client: &mut Client<'_>, state: &Value, hello: &Value) {
    let caps = &mut client.negotiated;
    caps.instructions =
        hello["agentCapabilities"]["_meta"]["antigravity"]["systemPrompt"]["append"] == true;
    caps.permission_modes = crate::provider::capabilities("antigravity").permission_modes;
    caps.permission_modes.retain(|mode| {
        permission_mode(mode).is_ok_and(|mapped| {
            mapped.is_none_or(|value| {
                option(state, "mode") == Some(value)
                    || options(state, "mode").any(|v| v["value"] == value)
            })
        })
    });
}

async fn probe(path: PathBuf, cwd: &Path) -> Result<(Client<'static>, Value, Value)> {
    let mut client = launch(path, cwd, None, false)?;
    let hello = client.initialize("antigravity").await?;
    let state = client
        .request("session/new", json!({"cwd":cwd,"mcpServers":[]}))
        .await?;
    Ok((client, state, hello))
}

pub(crate) async fn models(
    path: PathBuf,
    cwd: &Path,
    target: Option<&str>,
) -> Result<Vec<ModelOption>> {
    let (mut client, state, hello) = probe(path, cwd).await?;
    negotiate(&mut client, &state, &hello);
    let mut rows = catalog(&state)?;
    for row in &mut rows {
        row.controls.capabilities = Some(client.negotiated.clone());
        row.controls.needs_probe = !row.current && row.id != "default";
    }
    if let Some(id) = target {
        let row = rows
            .iter_mut()
            .find(|row| row.id == id)
            .context("Antigravity 模型不可用")?;
        if row.controls.needs_probe {
            ensure!(
                options(&state, "model").any(|o| o["value"] == id),
                "Antigravity 模型不可用"
            );
            let session = state["sessionId"].as_str().context("missing session")?;
            let updated = client
                .request(
                    "session/set_config_option",
                    json!({"sessionId":session,"configId":"model","value":id}),
                )
                .await?;
            ensure!(
                option(&updated, "model") == Some(id),
                "Antigravity 未确认所选模型"
            );
            // A temporary selection must not change the host's reported default or other rows.
            negotiate(&mut client, &updated, &hello);
            row.controls = controls(&updated);
            row.controls.capabilities = Some(client.negotiated);
        }
    }
    Ok(rows)
}

pub(crate) async fn commands(path: PathBuf, cwd: &Path) -> Result<Vec<AgentCommand>> {
    let dir = tempfile::tempdir()?;
    let (mut client, _, _) = probe(path, dir.path()).await?;
    // Depending on the CLI version the menu can arrive on either side of session/new.
    while client.commands.is_none() {
        let msg = client.read().await?;
        if msg.get("id").is_some() && msg.get("method").is_some() {
            super::unsupported(&mut client.io, &msg).await?;
        }
    }
    let commands = client.commands.unwrap_or_default();
    let cwd = cwd.to_path_buf();
    Ok(tokio::task::spawn_blocking(move || project_skills(&cwd, commands)).await?)
}

fn project_skills(cwd: &Path, mut commands: Vec<AgentCommand>) -> Vec<AgentCommand> {
    // Do not run a project session just for completions. Only read skill headers.
    for root in [".agents/skills", ".agent/skills"] {
        let Ok(entries) = std::fs::read_dir(cwd.join(root)) else {
            continue;
        };
        for entry in entries.take(512).flatten() {
            if !entry.file_type().is_ok_and(|ty| ty.is_dir()) {
                continue;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if !valid_id(&name)
                || name.starts_with('.')
                || commands
                    .iter()
                    .any(|c| c.invocation.strip_prefix('/') == Some(&name))
            {
                continue;
            }
            let file = entry.path().join("SKILL.md");
            if file.is_symlink() {
                continue;
            }
            let Ok(Some(text)) = crate::models::read(&file, 128 * 1024) else {
                continue;
            };
            let mut description = String::new();
            let mut visible = true;
            if let Some(header) = text.strip_prefix("---") {
                for line in header.lines().take(64).take_while(|s| s.trim() != "---") {
                    if let Some((key, value)) = line.split_once(':') {
                        match (key.trim(), value.trim()) {
                            ("disable-slash-command", "true") | ("user-invocable", "false") => {
                                visible = false
                            }
                            ("description", value) => description = super::limited(value, 512),
                            _ => {}
                        }
                    }
                }
            }
            if visible {
                commands.push(AgentCommand {
                    invocation: format!("/{name}"),
                    description,
                    skill: true,
                });
            }
        }
    }
    commands
}

pub(super) struct Config {
    state: Value,
    initial: String,
    model: String,
    effort: Option<String>,
    mode: Option<&'static str>,
}

impl Config {
    pub(super) fn update(&mut self, update: &Value) {
        match update["sessionUpdate"].as_str() {
            Some("config_option_update") if update["configOptions"].is_array() => {
                self.state["configOptions"] = update["configOptions"].clone();
            }
            Some("current_mode_update") => {
                if let Some(mode) = self.state["configOptions"]
                    .as_array_mut()
                    .and_then(|list| list.iter_mut().find(|v| v["id"] == "mode"))
                {
                    mode["currentValue"] = update["currentModeId"].clone();
                }
            }
            _ => {}
        }
    }

    pub(super) async fn apply(
        &mut self,
        client: &mut Client<'_>,
        session: &str,
        next: Option<&TurnOptions>,
    ) -> Result<()> {
        if let Some(next) = next {
            self.model.clone_from(&next.model);
            self.effort.clone_from(&next.settings.effort);
        }
        let target = if self.model == "default" {
            &self.initial
        } else {
            &self.model
        };
        let settings = [
            ("model", Some(target.as_str())),
            ("thought_level", self.effort.as_deref()),
            ("mode", self.mode),
        ];
        for (name, value) in settings {
            let Some(value) = value else { continue };
            if option(&self.state, name) == Some(value) {
                continue;
            }
            ensure!(
                options(&self.state, name).any(|o| o["value"] == value),
                "Antigravity 当前会话不支持 {name} = {value}，未发送消息"
            );
            self.state = client
                .request(
                    "session/set_config_option",
                    json!({"sessionId":session,"configId":name,"value":value}),
                )
                .await?;
        }
        // A mode/model change may reset another option. Check the final combined state.
        for (name, value) in settings {
            ensure!(
                value.is_none() || option(&self.state, name) == value,
                "Antigravity 未确认所选 {name}，未发送消息"
            );
        }
        Ok(())
    }
}

pub(super) async fn open<'a>(
    sink: &'a Sink,
    path: PathBuf,
    summary: &Summary,
    instructions: Option<String>,
    resume: Option<String>,
) -> Result<(Client<'a>, String, Config)> {
    let permission = summary
        .settings
        .permission_mode
        .as_deref()
        .unwrap_or("on-request");
    let mode = permission_mode(permission)?;
    let mut client = launch(
        path,
        Path::new(&summary.cwd),
        Some(sink),
        permission == "always-approve",
    )?;
    client.process().await?;
    let hello = client.initialize("antigravity").await?;
    let mut params = json!({"cwd":summary.cwd,"mcpServers":[]});
    if let Some(rules) = instructions {
        ensure!(
            hello["agentCapabilities"]["_meta"]["antigravity"]["systemPrompt"]["append"] == true,
            "此版本的 agy 不支持附加指令，请先升级"
        );
        params["_meta"] = json!({"antigravity":{"systemPrompt":{"append":rules}}});
    }
    let method = if let Some(id) = &resume {
        ensure!(
            hello["agentCapabilities"]["loadSession"] == true,
            "Antigravity 不支持恢复会话"
        );
        params["sessionId"] = json!(id);
        "session/load"
    } else {
        "session/new"
    };
    let state = client.request(method, params).await?;
    let session = resume
        .or_else(|| state["sessionId"].as_str().map(str::to_owned))
        .filter(|s| !s.is_empty() && s.len() <= 4096)
        .context("Antigravity 未返回会话 ID")?;
    ensure!(
        state["sessionId"].is_null() || state["sessionId"] == session,
        "Antigravity 返回了其他会话"
    );
    let initial = option(&state, "model")
        .context("Antigravity 未返回当前模型")?
        .to_owned();
    let mut config = Config {
        state,
        initial,
        mode,
        model: summary.model.clone().context("未指定 Antigravity 模型")?,
        effort: summary.settings.effort.clone(),
    };
    config.apply(&mut client, &session, None).await?;
    negotiate(&mut client, &config.state, &hello);
    Ok((client, session, config))
}

// ACP reports skills as plain slash commands. Use local folder names only to
// classify entries that the CLI actually advertised, never to enable commands.
pub(crate) fn classify(cwd: &str, mut commands: Vec<AgentCommand>) -> Vec<AgentCommand> {
    let cwd = Path::new(cwd);
    let mut dirs = vec![cwd.join(".agents/skills"), cwd.join(".agent/skills")];
    if let Some(home) = std::env::home_dir() {
        for path in [
            ".gemini/config/skills",
            ".agents/skills",
            ".gemini/antigravity-cli/skills",
            ".gemini/skills",
        ] {
            dirs.push(home.join(path));
        }
    }
    let mut skills = std::collections::HashSet::new();
    for dir in dirs {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.take(1024).flatten() {
                if let Ok(name) = entry.file_name().into_string() {
                    skills.insert(name);
                }
            }
        }
    }
    for cmd in &mut commands {
        cmd.skill = skills.contains(cmd.invocation.trim_start_matches('/'));
    }
    commands
}

pub(super) fn interview(msg: &Value) -> Option<super::Interview> {
    let params = &msg["params"];
    // Antigravity sends fixed-choice questions over the permission channel.
    let call = &params["toolCall"];
    let mut choices = std::collections::HashMap::new();
    let mut options = Vec::new();
    for entry in params["options"].as_array()? {
        if entry["kind"] != "allow_once" {
            continue;
        }
        let name = entry["name"].as_str()?.trim();
        let id = entry["optionId"].as_str()?;
        if name.is_empty()
            || id.is_empty()
            || choices.insert(name.to_owned(), id.to_owned()).is_some()
        {
            return None;
        }
        options.push(json!({"label":name}));
    }
    let questions =
        json!([{"id":"answer","question":call["title"],"options":options,"isOther":false}]);
    (!choices.is_empty() && crate::provider::valid_questions(&questions)).then(|| {
        super::Interview {
            request: msg["id"].clone(),
            call: call["toolCallId"].as_str().map(String::from),
            questions,
            choices: Some(choices),
        }
    })
}
