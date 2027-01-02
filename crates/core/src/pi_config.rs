//! Only read explicit model IDs. A stale default must not silently select a different model.
use crate::models::{read, valid_id};
use helmr_protocol::{ModelOption, ModelSource};
use serde::Deserialize;
use std::{collections::BTreeMap, env, path::PathBuf};

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Settings {
    default_provider: String,
    default_model: String,
    model_thinking_levels: BTreeMap<String, String>,
    default_thinking_level: Option<String>,
    enabled_models: Vec<String>,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct Catalog {
    providers: BTreeMap<String, Provider>,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct Provider {
    name: Option<String>,
    models: Vec<Entry>,
}
#[derive(Deserialize)]
struct Entry {
    id: String,
    #[serde(default)]
    reasoning: bool,
    #[serde(default, rename = "thinkingLevelMap")]
    thinking: BTreeMap<String, Option<String>>,
    name: Option<String>,
}

fn label(name: Option<String>, id: &str) -> String {
    name.filter(|s| !s.trim().is_empty() && !s.contains(char::is_control) && s.len() <= 256)
        .unwrap_or_else(|| id.into())
}

pub(crate) fn directory() -> Result<PathBuf, &'static str> {
    env::var_os("PI_CODING_AGENT_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|p| p.join(".pi/agent")))
        .filter(|p| p.is_absolute())
        .ok_or("无法定位 Pi 配置目录")
}

pub fn models(live: &[ModelOption]) -> Result<Vec<ModelOption>, &'static str> {
    let dir = directory()?;
    let settings: Settings = serde_json::from_str(
        read(&dir.join("settings.json"), 1024 * 1024)?
            .as_deref()
            .unwrap_or("{}"),
    )
    .map_err(|_| "Pi settings.json 配置无效")?;
    let mut catalog: Catalog = serde_json::from_str(
        read(&dir.join("models.json"), 4 * 1024 * 1024)?
            .as_deref()
            .unwrap_or("{}"),
    )
    .map_err(|_| "Pi models.json 配置无效")?;
    // Built-in providers can be configured in settings alone. Never expand a
    // wildcard or a fuzzy name into a guessed model.
    let mut ids = BTreeMap::<&str, Vec<&str>>::new();
    ids.entry(&settings.default_provider)
        .or_default()
        .push(&settings.default_model);
    for pattern in &settings.enabled_models {
        if let Some((provider, id)) = pattern.split_once('/')
            && !id.contains(['*', '?', '[', ']', ':'])
        {
            ids.entry(provider).or_default().push(id);
        }
    }
    for (key, models) in ids {
        let provider = catalog.providers.entry(key.into()).or_default();
        if provider.models.is_empty() {
            provider.models = models
                .into_iter()
                .map(|s| Entry {
                    id: s.into(),
                    name: None,
                    reasoning: false,
                    thinking: Default::default(),
                })
                .collect();
        }
    }
    let mut result = Vec::<ModelOption>::new();
    for (key, p) in catalog.providers {
        if !valid_id(&key) || key.starts_with('-') {
            continue;
        }
        let provider_name = label(p.name, &key);
        for Entry {
            id,
            name,
            reasoning,
            thinking,
        } in p.models
        {
            if !valid_id(&id)
                || id.starts_with('-')
                || result
                    .iter()
                    .rev()
                    .take_while(|m| m.source.model_provider == key)
                    .any(|m| m.id == id)
            {
                continue;
            }
            if result.len() >= 512 {
                return Err("Pi 模型列表过长");
            }
            let mut controls = helmr_protocol::ModelControls::default();
            if reasoning {
                controls.effort_levels =
                    ["off", "minimal", "low", "medium", "high", "xhigh", "max"]
                        .into_iter()
                        .filter(|level| match thinking.get(*level) {
                            Some(value) => value.is_some(),
                            None => !matches!(*level, "xhigh" | "max"),
                        })
                        .map(str::to_owned)
                        .collect();
                controls.default_effort = settings
                    .model_thinking_levels
                    .get(&format!("{key}/{id}"))
                    .or(settings.default_thinking_level.as_ref())
                    .cloned()
                    .filter(|v| controls.effort_levels.contains(v));
            }
            result.push(ModelOption {
                controls,
                current: settings.default_provider == key && settings.default_model == id,
                source: ModelSource {
                    model_provider: key.clone(),
                    profile: None,
                },
                provider_name: provider_name.clone(),
                name: label(name, &id),
                id,
            });
        }
    }
    let filters = settings
        .enabled_models
        .iter()
        .filter_map(|v| {
            globset::Glob::new(v.split(':').next()?)
                .ok()
                .map(|g| g.compile_matcher())
        })
        .collect::<Vec<_>>();
    for mut row in live.iter().cloned() {
        let key = format!("{}/{}", row.source.model_provider, row.id);
        let existing = result
            .iter()
            .position(|m| m.id == row.id && m.source == row.source);
        if existing.is_none()
            && !settings.enabled_models.is_empty()
            && !filters
                .iter()
                .any(|f| f.is_match(&key) || f.is_match(&row.id))
        {
            continue;
        }
        if !settings.default_model.is_empty() {
            row.current = settings.default_provider == row.source.model_provider
                && settings.default_model == row.id;
        }
        row.controls.default_effort = settings
            .model_thinking_levels
            .get(&key)
            .or(settings.default_thinking_level.as_ref())
            .filter(|v| row.controls.effort_levels.contains(v))
            .cloned();
        if let Some(i) = existing {
            row.provider_name.clone_from(&result[i].provider_name);
            result[i] = row;
        } else {
            if result.len() >= 512 {
                return Err("Pi 模型列表过长");
            }
            result.push(row);
        }
    }
    result.sort_by_key(|m| !m.current);
    Ok(result)
}
