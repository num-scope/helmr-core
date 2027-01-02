//! Grok ACP extensions, launch policy and model catalog.
use super::{AppServer, Client, Sink, option};
use anyhow::{Context, Result, ensure};
use helmr_protocol::{ModelOption, Summary, TurnOptions};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use tokio::process::Command;

pub(in crate::provider) async fn skills(path: PathBuf, cwd: &std::path::Path) -> Result<Value> {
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

pub(super) async fn open<'a>(
    sink: &'a Sink,
    path: PathBuf,
    summary: &Summary,
    instructions: Option<String>,
    resume: Option<String>,
) -> Result<(Client<'a>, String, Config)> {
    let source = summary.model_source.as_ref().context("未指定 Grok 模型")?;
    let key = &source.model_provider;
    let mut cmd = Command::new(path);
    let approve = summary.settings.permission_mode.as_deref() == Some("always-approve");
    cmd.current_dir(&summary.cwd)
        .args(["agent", "--no-leader", "--model", key]);
    if approve {
        cmd.arg("--always-approve");
    }
    if let Some(effort) = &summary.settings.effort {
        cmd.arg("--reasoning-effort").arg(effort);
    }
    let auto = summary.settings.permission_mode.as_deref() == Some("auto");
    cmd.arg("stdio");
    let mut client = Client::launch(&mut cmd, Some(sink))?;
    client.process().await?;
    let hello = client.initialize("grok").await?;
    ensure!(
        resume.is_none() || hello["agentCapabilities"]["loadSession"] == true,
        "Grok 不支持恢复会话"
    );
    let mut params = json!({"cwd":summary.cwd,"mcpServers":[]});
    if summary.settings.permission_mode.as_deref() != Some("native") {
        params["_meta"] = json!({"yoloMode":approve,"autoMode":auto});
    }
    let method = if let Some(s) = &resume {
        params["sessionId"] = json!(s);
        "session/load"
    } else {
        if let Some(rules) = instructions {
            params["_meta"]["rules"] = json!(rules);
        }
        "session/new"
    };
    let state = client.request(method, params).await?;
    if summary.settings.permission_mode.as_deref() != Some("native") {
        verify_mode(&state, approve, auto)?;
    }
    let selected = state["models"]["currentModelId"]
        .as_str()
        .or_else(|| option(&state, "model"));
    ensure!(
        selected == Some(key.as_str()),
        "Grok 实际使用的模型与选择不一致，未发送消息"
    );
    if let Some(effort) = &summary.settings.effort {
        ensure!(
            option(&state, "reasoning_effort") == Some(effort.as_str()),
            "Grok 未确认所选思考强度，未发送消息"
        );
    }
    let session = resume
        .or_else(|| state["sessionId"].as_str().map(String::from))
        .context("Grok 未返回会话 ID")?;
    ensure!(
        !session.is_empty()
            && session.len() <= 4096
            && (state["sessionId"].is_null() || state["sessionId"] == session),
        "Grok 返回了无效会话"
    );
    Ok((
        client,
        session,
        Config {
            key: key.clone(),
            mode: (summary.settings.permission_mode.as_deref() != Some("native"))
                .then_some((approve, auto)),
        },
    ))
}

pub(super) fn question(method: &str) -> bool {
    matches!(method, "_x.ai/ask_user_question" | "x.ai/ask_user_question")
}

fn verify_mode(state: &Value, approve: bool, auto: bool) -> Result<()> {
    // Some versions accept the flags but do not echo them in the session response.
    for source in [&state["_meta"], &state["_meta"]["x.ai/sessionConfig"]] {
        for (key, expected) in [("yoloMode", approve), ("autoMode", auto)] {
            ensure!(
                source.get(key).is_none_or(|v| v == expected),
                "Grok 返回的权限与选择不一致，未发送消息"
            );
        }
    }
    Ok(())
}

pub(super) struct Config {
    key: String,
    mode: Option<(bool, bool)>,
}

impl Config {
    pub(super) async fn apply(
        &mut self,
        client: &mut Client<'_>,
        session: &str,
        next: Option<&TurnOptions>,
    ) -> Result<()> {
        let Some(next) = next else { return Ok(()) };
        let target = &next.source.model_provider;
        for (name, value) in [
            ("model", (target != &self.key).then_some(target)),
            ("reasoning_effort", next.settings.effort.as_ref()),
        ] {
            let Some(value) = value else { continue };
            let params = json!({"sessionId":session,"configId":name,"value":value});
            let result = client.request("session/set_config_option", params).await?;
            ensure!(
                option(&result, name) == Some(value.as_str()),
                "Grok 未确认所选模型或思考强度，未发送消息"
            );
            if let Some((approve, auto)) = self.mode {
                verify_mode(&result, approve, auto)?;
            }
            ensure!(
                option(&result, "model").is_none_or(|v| v == target),
                "Grok 返回的模型与选择不一致，未发送消息"
            );
        }
        self.key.clone_from(target);
        Ok(())
    }
}

pub(in crate::provider) async fn models(path: PathBuf, cwd: &Path) -> Result<Vec<ModelOption>> {
    let mut client = Client::launch(
        Command::new(path)
            .current_dir(cwd)
            .args(["agent", "--no-leader", "stdio"]),
        None,
    )?;
    client.initialize("grok").await?;
    let state = client
        .request(
            "session/new",
            json!({"cwd":cwd,"mcpServers":[],"_meta":{"yoloMode":false,"autoMode":false}}),
        )
        .await?;
    let entries = state["models"]["availableModels"]
        .as_array()
        .context("missing Grok models")?;
    ensure!(entries.len() <= 512, "Grok 模型列表过长");
    Ok(entries
        .iter()
        .filter_map(|item| {
            let key = item["modelId"].as_str()?;
            let mut row = crate::models::live_model("grok", key, key, &item["name"])?;
            row.current = state["models"]["currentModelId"] == key;
            row.controls.capabilities = Some(client.negotiated.clone());
            if item["_meta"]["supportsReasoningEffort"] == true {
                for level in item["_meta"]["reasoningEfforts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .take(16)
                {
                    if let Some(v @ ("minimal" | "low" | "medium" | "high" | "xhigh")) =
                        level["value"].as_str()
                    {
                        row.controls.effort_levels.push(v.into());
                        if level["default"] == true {
                            row.controls.default_effort = Some(v.into());
                        }
                    }
                }
            }
            Some(row)
        })
        .collect())
}

pub(super) fn interview(msg: &Value) -> Option<super::Interview> {
    let params = &msg["params"];
    // Grok keys the response by the exact question text, even when it supplies IDs.
    let mut questions = params["questions"].clone();
    for q in questions.as_array_mut()? {
        let title = q["question"].as_str()?.to_owned();
        q["id"] = json!(title);
        q["multiSelect"] = json!(q["multiSelect"] == true || q["multi_select"] == true);
        q["isOther"] = json!(true);
    }
    crate::provider::valid_questions(&questions).then(|| super::Interview {
        request: msg["id"].clone(),
        call: params["toolCallId"].as_str().map(String::from),
        questions,
        choices: None,
    })
}

pub(super) fn answer(questions: &Value, reply: Option<Value>) -> Value {
    let mut result = json!({"outcome":"cancelled"});
    if let Some(reply) = reply {
        result = json!({"outcome":"accepted","answers":{}});
        for q in questions.as_array().unwrap() {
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
    result
}
