//! Local model discovery never starts Codex or calls a provider.
use crate::models::{read, valid_id};
use helmr_protocol::{ModelOption, ModelSource};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
};

type Result<T> = std::result::Result<T, &'static str>;
const UNREADABLE: &str = "无法读取 Codex 配置";
const INVALID: &str = "Codex 配置无效";

// Only deserialize fields needed for selection. In particular, never propagate TOML
// diagnostics (which can contain source lines), endpoints, auth commands or secrets.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Layer {
    model: Option<String>,
    model_reasoning_effort: Option<String>,
    service_tier: Option<String>,
    model_provider: Option<String>,
    model_providers: BTreeMap<String, Provider>,
    model_catalog_json: Option<PathBuf>,
    projects: BTreeMap<PathBuf, Project>,
}

#[derive(Deserialize)]
struct Provider {
    name: Option<String>,
}

#[derive(Deserialize)]
struct Project {
    trust_level: Option<String>,
}

#[derive(Deserialize)]
struct Catalog {
    models: Vec<Entry>,
}

#[derive(Clone, Default, Deserialize)]
struct Entry {
    slug: String,
    display_name: Option<String>,
    visibility: Option<String>,
    default_reasoning_level: Option<String>,
    #[serde(default)]
    supported_reasoning_levels: Vec<Level>,
    #[serde(default)]
    service_tiers: Vec<Tier>,
}

#[derive(Clone, Deserialize)]
struct Level {
    effort: String,
}

#[derive(Clone, Deserialize)]
struct Tier {
    id: String,
}

impl Entry {
    fn controls(&self, layers: [&Layer; 3]) -> helmr_protocol::ModelControls {
        let mut options = helmr_protocol::ModelControls::default();
        for level in &self.supported_reasoning_levels {
            if matches!(
                level.effort.as_str(),
                "none"
                    | "minimal"
                    | "low"
                    | "medium"
                    | "high"
                    | "xhigh"
                    | "max"
                    | "ultra"
                    | "persistent"
            ) && !options.effort_levels.contains(&level.effort)
            {
                options.effort_levels.push(level.effort.clone());
            }
        }
        options.default_effort = layers
            .iter()
            .find_map(|l| l.model_reasoning_effort.as_ref())
            .filter(|v| options.effort_levels.contains(v))
            .or_else(|| {
                self.default_reasoning_level
                    .as_ref()
                    .filter(|v| options.effort_levels.contains(v))
            })
            .cloned();
        if self
            .service_tiers
            .iter()
            .any(|s| matches!(s.id.as_str(), "priority" | "fast"))
        {
            options.service_tiers = vec!["standard".into(), "fast".into()];
            let tier = layers.iter().find_map(|l| l.service_tier.as_deref());
            options.default_service_tier = Some(
                if matches!(tier, Some("fast" | "priority")) {
                    "fast"
                } else {
                    "standard"
                }
                .into(),
            );
        }
        options
    }
}

pub fn live_controls(item: &serde_json::Value) -> helmr_protocol::ModelControls {
    let entry = Entry {
        supported_reasoning_levels: item["supportedReasoningEfforts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| {
                Some(Level {
                    effort: v["reasoningEffort"].as_str()?.into(),
                })
            })
            .take(32)
            .collect(),
        default_reasoning_level: item["defaultReasoningEffort"].as_str().map(str::to_owned),
        service_tiers: item["serviceTiers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| {
                Some(Tier {
                    id: v["id"].as_str()?.into(),
                })
            })
            .take(32)
            .collect(),
        ..Default::default()
    };
    let layer = Layer {
        service_tier: item["defaultServiceTier"].as_str().map(str::to_owned),
        ..Default::default()
    };
    let mut controls = entry.controls([&layer; 3]);
    let mut caps = crate::provider::capabilities("codex");
    if let Some(inputs) = item["inputModalities"].as_array() {
        caps.images = inputs.iter().any(|i| i == "image");
    }
    controls.capabilities = Some(caps);
    controls
}

fn layer(path: &Path) -> Result<Layer> {
    let Some(data) = read(path, 1024 * 1024)? else {
        return Ok(Layer::default());
    };
    let mut config: Layer = toml::from_str(&data).map_err(|_| INVALID)?;
    if let Some(file) = &mut config.model_catalog_json {
        *file = path.parent().ok_or(INVALID)?.join(&*file);
    }
    Ok(config)
}

fn project_layer(base: &Layer, cwd: Option<&str>) -> Result<Layer> {
    let mut result = Layer::default();
    let Some(cwd) = cwd else { return Ok(result) };
    if !Path::new(cwd).is_absolute() || cwd.len() > 4096 {
        return Err("工作目录无效");
    }
    let cwd = fs::canonicalize(cwd).map_err(|_| "工作目录不可用")?;
    let root = cwd
        .ancestors()
        .find(|d| d.join(".git").exists())
        .unwrap_or(&cwd);
    let dirs = cwd
        .ancestors()
        .take_while(|p| p.starts_with(root))
        .collect::<Vec<_>>();
    let trust = dirs
        .iter()
        .find_map(|p| base.projects.get(*p)?.trust_level.as_deref());
    if trust == Some("trusted") {
        for path in dirs.into_iter().rev() {
            let local = layer(&path.join(".codex/config.toml"))?;
            // Project layers cannot redefine or select a provider.
            result.model_reasoning_effort = local
                .model_reasoning_effort
                .or(result.model_reasoning_effort);
            result.service_tier = local.service_tier.or(result.service_tier);
            result.model = local.model.or(result.model);
            result.model_catalog_json = local.model_catalog_json.or(result.model_catalog_json);
        }
    }
    Ok(result)
}

fn options(
    base: &Layer,
    profile: Option<String>,
    selected: &Layer,
    project: &Layer,
    cache: &[Entry],
) -> Result<Vec<ModelOption>> {
    let provider = selected
        .model_provider
        .as_deref()
        .or(base.model_provider.as_deref())
        .unwrap_or("openai");
    let definition = selected
        .model_providers
        .get(provider)
        .or_else(|| base.model_providers.get(provider));
    if !valid_id(provider)
        || (definition.is_none() && !matches!(provider, "openai" | "ollama" | "lmstudio"))
    {
        return Err("Codex 配置中的供应商不可用");
    }
    let provider_name = definition
        .and_then(|p| p.name.as_deref())
        .filter(|n| !n.is_empty() && n.len() <= 256 && !n.contains(char::is_control))
        .unwrap_or(provider);
    let source = ModelSource {
        model_provider: provider.to_owned(),
        profile,
    };
    let current = project
        .model
        .as_deref()
        .or(selected.model.as_deref())
        .or(base.model.as_deref());
    let catalog = project
        .model_catalog_json
        .as_ref()
        .or(selected.model_catalog_json.as_ref())
        .or(base.model_catalog_json.as_ref());
    let entries = if let Some(path) = catalog {
        let raw = read(path, 4 * 1024 * 1024)?.ok_or("找不到 Codex 配置的模型目录")?;
        serde_json::from_str::<Catalog>(&raw)
            .map_err(|_| "Codex 模型目录无效")?
            .models
    } else if provider == base.model_provider.as_deref().unwrap_or("openai")
        && !cache.is_empty()
        && current.map_or(provider == "openai", |id| {
            cache
                .iter()
                .any(|m| m.slug == id && m.visibility.as_deref() == Some("list"))
        })
    {
        cache.to_vec()
    } else if let Some(id) = current {
        vec![Entry {
            slug: id.into(),
            ..Default::default()
        }]
    } else {
        Vec::new()
    };
    let mut models = Vec::<ModelOption>::new();
    for item in entries {
        if !valid_id(&item.slug)
            || item.visibility.as_deref().is_some_and(|v| v != "list")
            || models.iter().any(|m| m.id == item.slug)
        {
            continue;
        }
        if models.len() == 512 {
            return Err("Codex 模型列表过长");
        }
        let controls = item.controls([project, selected, base]);
        let name = item
            .display_name
            .filter(|s| !s.is_empty() && s.len() <= 256 && !s.contains(char::is_control))
            .unwrap_or_else(|| item.slug.clone());
        models.push(ModelOption {
            controls,
            current: source.profile.is_none() && current == Some(&item.slug),
            id: item.slug,
            name,
            source: source.clone(),
            provider_name: provider_name.to_owned(),
        });
    }
    models.sort_by_key(|m| !m.current);
    Ok(models)
}

fn config(cwd: Option<&str>) -> Result<(PathBuf, Layer, Layer)> {
    let home = env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|p| p.join(".codex")))
        .ok_or(UNREADABLE)?;
    let base = layer(&home.join("config.toml"))?;
    let project = project_layer(&base, cwd)?;
    Ok((home, base, project))
}

fn standard_catalog(base: &Layer, project: &Layer) -> bool {
    base.model_provider.as_deref().unwrap_or("openai") == "openai"
        && base.model_catalog_json.is_none()
        && project.model_catalog_json.is_none()
        && !base.model_providers.contains_key("openai")
}

pub fn can_probe(cwd: Option<&str>) -> bool {
    config(cwd).is_ok_and(|(_, base, project)| standard_catalog(&base, &project))
}

pub fn models(cwd: Option<&str>, live: &[ModelOption]) -> Result<Vec<ModelOption>> {
    let (home, base, project) = config(cwd)?;
    let cache = read(&home.join("models_cache.json"), 4 * 1024 * 1024)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<Catalog>(&raw).ok())
        .map(|c| c.models)
        .unwrap_or_default();
    let mut models = options(&base, None, &Layer::default(), &project, &cache)?;
    // The isolated app-server does not see project overrides or alternate profiles.
    if !live.is_empty() && standard_catalog(&base, &project) {
        let current = project.model.as_ref().or(base.model.as_ref());
        models.retain(|m| m.current && !live.iter().any(|l| l.id == m.id));
        for mut row in live.iter().cloned() {
            if models.iter().any(|m| m.id == row.id) {
                continue;
            }
            if let Some(id) = current {
                row.current = id == &row.id;
            }
            let controls = &mut row.controls;
            if let Some(level) = project
                .model_reasoning_effort
                .as_ref()
                .or(base.model_reasoning_effort.as_ref())
                && controls.effort_levels.contains(level)
            {
                controls.default_effort = Some(level.clone());
            }
            if !controls.service_tiers.is_empty()
                && let Some(tier) = project.service_tier.as_ref().or(base.service_tier.as_ref())
            {
                controls.default_service_tier = Some(
                    if matches!(tier.as_str(), "priority" | "fast") {
                        "fast"
                    } else {
                        "standard"
                    }
                    .into(),
                );
            }
            models.push(row);
        }
        models.sort_by_key(|m| !m.current);
    }
    let mut profiles = Vec::new();
    for entry in fs::read_dir(&home).map_err(|_| UNREADABLE)? {
        let entry = entry.map_err(|_| UNREADABLE)?;
        let file = entry.file_name();
        let Some(name) = file.to_str().and_then(|s| s.strip_suffix(".config.toml")) else {
            continue;
        };
        if !name.is_empty()
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        {
            profiles.push((name.to_owned(), entry.path()));
        }
    }
    profiles.sort();
    for (name, path) in profiles {
        let Ok(p) = layer(&path) else { continue };
        if p.model.is_none() && p.model_provider.is_none() && p.model_catalog_json.is_none() {
            continue;
        }
        let Ok(extra) = options(&base, Some(name), &p, &project, &cache) else {
            continue;
        };
        if models.len() + extra.len() > 512 {
            return Err("Codex 模型列表过长");
        }
        models.extend(extra);
    }
    Ok(models)
}
