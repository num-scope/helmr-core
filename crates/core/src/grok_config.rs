//! Discover Grok's catalog keys separately from the model IDs sent to the API.
use crate::models::{read, valid_id};
use helmr_protocol::{ModelOption, ModelSource};
use serde::Deserialize;
use std::{collections::BTreeMap, env, path::PathBuf};

#[derive(Deserialize, Default)]
#[serde(default)]
struct Config {
    models: Selection,
    model: BTreeMap<String, Endpoint>,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct Selection {
    default: String,
    default_reasoning_effort: Option<String>,
    allowed_models: Vec<String>,
    hidden_models: Vec<String>,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct Endpoint {
    model: Option<String>,
    name: Option<String>,
    hidden: bool,
}

pub fn models(live: &[ModelOption]) -> Result<Vec<ModelOption>, &'static str> {
    let home = env::var_os("GROK_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|p| p.join(".grok")))
        .filter(|p| p.is_absolute())
        .ok_or("无法定位 Grok 配置目录")?;
    let data = read(&home.join("config.toml"), 4 * 1024 * 1024)?.unwrap_or_default();
    let Config { models, mut model } =
        toml::from_str(&data).map_err(|_| "Grok config.toml 配置无效")?;
    if model.len() > 512 || models.allowed_models.len() > 512 {
        return Err("Grok 模型列表过长");
    }
    let allowed = models
        .allowed_models
        .iter()
        .filter_map(|s| globset::Glob::new(s).ok().map(|g| g.compile_matcher()))
        .collect::<Vec<_>>();
    for key in std::iter::once(&models.default).chain(&models.allowed_models) {
        if valid_id(key) && !key.contains(['*', '?', '[', ']']) {
            model.entry(key.clone()).or_default();
        }
    }
    for row in live {
        model.entry(row.source.model_provider.clone()).or_default();
    }
    let mut options = Vec::new();
    for (key, endpoint) in model {
        if !valid_id(&key)
            || key.starts_with('-')
            || endpoint.hidden
            || models.hidden_models.contains(&key)
        {
            continue;
        }
        if !models.allowed_models.is_empty()
            && !allowed.iter().any(|pattern| pattern.is_match(&key))
        {
            continue;
        }
        let id = endpoint.model.unwrap_or_else(|| key.clone());
        if !valid_id(&id) {
            continue;
        }
        let name = endpoint
            .name
            .filter(|v| !v.trim().is_empty() && !v.contains(char::is_control) && v.len() <= 256)
            .unwrap_or_else(|| if key == id { "xAI".into() } else { key.clone() });
        if options.len() >= 512 {
            return Err("Grok 模型列表过长");
        }
        let mut controls = helmr_protocol::ModelControls::default();
        if key == models.default
            && let Some(value) = &models.default_reasoning_effort
            && matches!(
                value.as_str(),
                "minimal" | "low" | "medium" | "high" | "xhigh"
            )
        {
            controls.effort_levels = ["minimal", "low", "medium", "high", "xhigh"]
                .map(str::to_owned)
                .into();
            controls.default_effort = Some(value.clone());
        }
        let remote = live.iter().find(|r| r.source.model_provider == key);
        if let Some(row) = remote {
            let preferred = controls.default_effort.take();
            controls = row.controls.clone();
            if let Some(e) = preferred.filter(|e| controls.effort_levels.contains(e)) {
                controls.default_effort = Some(e);
            }
        }
        options.push(ModelOption {
            controls,
            current: models.default == key
                || (models.default.is_empty() && remote.is_some_and(|r| r.current)),
            name: remote.map(|row| &row.name).unwrap_or(&id).clone(),
            id,
            provider_name: name,
            source: ModelSource {
                model_provider: key,
                profile: None,
            },
        });
    }
    options.sort_by_key(|o| !o.current);
    Ok(options)
}
