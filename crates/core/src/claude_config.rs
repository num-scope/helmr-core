//! Read local model preferences without starting Claude, loading plugins or exposing credentials.
use crate::models::{read, valid_id};
use helmr_protocol::{ModelControls, ModelOption, ModelSource};
use serde_json::Value;
use std::{
    env,
    path::{Path, PathBuf},
};

pub(crate) fn directory() -> Result<PathBuf, &'static str> {
    env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|p| p.join(".claude")))
        .filter(|p| p.is_absolute())
        .ok_or("无法定位 Claude Code 配置目录")
}

const FAMILIES: &[&str] = &["sonnet", "opus", "haiku", "fable"];
pub(crate) const LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

fn valid(s: &str) -> bool {
    valid_id(s) && !s.starts_with('-')
}

pub fn models(cwd: Option<&str>, live: &[ModelOption]) -> Result<Vec<ModelOption>, &'static str> {
    let mut files = vec![directory()?.join("settings.json")];
    if let Some(dir) = cwd.map(Path::new).filter(|p| p.is_absolute()) {
        let project = dir.join(".claude");
        files.extend([
            project.join("settings.json"),
            project.join("settings.local.json"),
        ]);
    }
    let mut layers = Vec::new();
    for file in files {
        if let Some(data) = read(&file, 4 * 1024 * 1024)? {
            let settings: Value =
                serde_json::from_str(&data).map_err(|_| "Claude Code settings.json 配置无效")?;
            layers.push(settings);
        }
    }
    let get = |key: &str| layers.iter().rev().find_map(|layer| layer.get(key));
    let variable = |key: &str| {
        layers
            .iter()
            .rev()
            .find_map(|layer| layer["env"][key].as_str().map(str::to_owned))
            .or_else(|| env::var(key).ok())
            .filter(|v| valid(v))
    };
    let selected = variable("ANTHROPIC_MODEL")
        .or_else(|| {
            get("model")?
                .as_str()
                .filter(|v| valid(v))
                .map(str::to_owned)
        })
        .or_else(|| variable("ANTHROPIC_DEFAULT_MODEL"))
        .unwrap_or_else(|| "default".into());
    let effort = variable("CLAUDE_CODE_EFFORT_LEVEL")
        .or_else(|| get("effortLevel")?.as_str().map(str::to_owned))
        .filter(|s| LEVELS.contains(&s.as_str()));
    let allowed = get("availableModels").and_then(Value::as_array);
    let denied = get("deniedModels").and_then(Value::as_array);
    if allowed.is_some_and(|v| v.len() > 512) || denied.is_some_and(|v| v.len() > 512) {
        return Err("Claude Code 模型列表过长");
    }
    let mut ids = vec![selected.clone(), "default".into()];
    for family in FAMILIES {
        if live.is_empty() {
            ids.push((*family).into());
        }
        if let Some(id) = variable(&format!(
            "ANTHROPIC_DEFAULT_{}_MODEL",
            family.to_uppercase()
        )) {
            ids.push(id);
        }
    }
    if let Some(id) = variable("ANTHROPIC_CUSTOM_MODEL_OPTION") {
        ids.push(id);
    }
    if let Some(keys) = allowed {
        ids.extend(keys.iter().filter_map(Value::as_str).map(str::to_owned));
    }

    ids.extend(live.iter().map(|m| m.id.clone()));
    let mut models = Vec::new();
    for id in ids {
        let matches = |entry: &Value| {
            entry.as_str().is_some_and(|s| {
                s == id || (FAMILIES.contains(&s) && id.starts_with(&format!("claude-{s}-")))
            })
        };
        if !valid(&id)
            || models.iter().any(|m: &ModelOption| m.id == id)
            || (id != "default" && allowed.is_some_and(|keys| !keys.iter().any(matches)))
            || denied.is_some_and(|keys| keys.iter().any(matches))
        {
            continue;
        }
        if models.len() >= 512 {
            return Err("Claude Code 模型列表过长");
        }
        if let Some(mut row) = live.iter().find(|m| m.id == id).cloned() {
            row.current = id == selected;
            row.provider_name = "Anthropic".into();
            row.controls.default_effort = effort
                .clone()
                .filter(|e| row.controls.effort_levels.contains(e));
            models.push(row);
            continue;
        }
        let name = match id.as_str() {
            "default" => "Claude Code · Default",
            "sonnet" => "Claude Sonnet",
            "opus" => "Claude Opus",
            "haiku" => "Claude Haiku",
            "fable" => "Claude Fable",
            _ => &id,
        };
        models.push(ModelOption {
            name: name.into(),
            current: id == selected,
            id,
            source: ModelSource {
                model_provider: "anthropic".into(),
                profile: None,
            },
            provider_name: "Anthropic".into(),
            controls: ModelControls {
                effort_levels: LEVELS.iter().copied().map(String::from).collect(),
                default_effort: effort.clone(),
                ..Default::default()
            },
        });
    }
    if !models.iter().any(|m| m.current)
        && let Some(first) = models.first_mut()
    {
        first.current = true;
    }
    Ok(models)
}
