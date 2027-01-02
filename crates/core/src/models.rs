//! Configuration discovery is local and read-only, including on SSH hosts.
use helmr_protocol::{ModelOption, ModelSource};
use std::{
    io::{ErrorKind, Read},
    path::Path,
};
type Result<T> = std::result::Result<T, &'static str>;
const UNREADABLE: &str = "无法读取智能体配置";
const INVALID: &str = "智能体配置文件类型或大小无效";
const UNAVAILABLE: &str = "当前配置中没有该供应商或模型，请重新选择";
pub(super) fn read(path: &Path, limit: u64) -> Result<Option<String>> {
    let file = match helmr_protocol::open_input(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(UNREADABLE),
    };
    let meta = file.metadata().map_err(|_| UNREADABLE)?;
    if !meta.is_file() || meta.len() > limit {
        return Err(INVALID);
    }
    let mut data = String::new();
    file.take(limit + 1)
        .read_to_string(&mut data)
        .map_err(|_| UNREADABLE)?;
    if data.len() as u64 > limit {
        return Err(INVALID);
    }
    Ok(Some(data))
}

pub(super) fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && !s.contains(char::is_control)
        && !s.contains(char::is_whitespace)
}

// Only copy allowlisted display fields. CLI model objects can also contain credentials.
pub(crate) fn live_model(
    agent: &str,
    provider: &str,
    id: &str,
    name: &serde_json::Value,
) -> Option<ModelOption> {
    if ![provider, id]
        .iter()
        .all(|s| valid_id(s) && !s.starts_with('-'))
    {
        return None;
    }
    let name = name
        .as_str()
        .filter(|v| !v.trim().is_empty() && v.len() <= 256 && !v.contains(char::is_control))
        .unwrap_or(id);
    Some(ModelOption {
        id: id.into(),
        name: name.into(),
        current: false,
        source: ModelSource {
            model_provider: provider.into(),
            profile: None,
        },
        provider_name: provider.into(),
        controls: helmr_protocol::ModelControls {
            capabilities: Some(crate::provider::capabilities(agent)),
            ..Default::default()
        },
    })
}

pub fn resolve(
    agents: &crate::agents::Executables,
    agent: &str,
    cwd: Option<&str>,
    id: Option<&str>,
    source: Option<&ModelSource>,
) -> Result<ModelOption> {
    // The serialized engine must never wait for an interactive CLI. Antigravity
    // validates the exact selection against the live session before any prompt.
    let live = agents.known(agent, cwd, id);
    let driver = crate::provider::driver(agent).ok_or(UNAVAILABLE)?;
    let id = id.or((agent == "antigravity" && source.is_none()).then_some("default"));
    let models = match (agent, id) {
        ("antigravity", Some(id)) if live.is_empty() && valid_id(id) => {
            vec![crate::provider::antigravity::model(id)]
        }
        _ => (driver.catalog)(cwd, &live)?,
    };
    if models.is_empty() {
        return Err("智能体本地配置中没有可用模型");
    }
    let mut candidates = models.into_iter().filter(|m| match (id, source) {
        (Some(id), Some(source)) => m.id == id && &m.source == source,
        (Some(id), None) => m.id == id && m.source.profile.is_none(),
        (None, None) => m.current,
        (None, Some(_)) => false,
    });
    let picked = candidates.next().ok_or(UNAVAILABLE)?;
    if candidates.next().is_some() {
        return Err("多个供应商提供此模型，请明确选择供应商");
    }
    Ok(picked)
}

pub fn resolve_settings(
    agent: &str,
    model: &ModelOption,
    settings: &mut helmr_protocol::RunSettings,
) -> Result<()> {
    crate::provider::driver(agent)
        .ok_or(UNAVAILABLE)?
        .apply_defaults(model, settings);
    let controls = &model.controls;
    if settings
        .effort
        .as_ref()
        .is_some_and(|v| !controls.effort_levels.contains(v))
        || settings
            .service_tier
            .as_ref()
            .is_some_and(|v| !controls.service_tiers.contains(v))
        || settings.permission_mode.as_ref().is_some_and(|v| {
            !controls
                .capabilities
                .clone()
                .unwrap_or_else(|| crate::provider::capabilities(agent))
                .permission_modes
                .contains(v)
        })
    {
        return Err("当前模型或智能体不支持所选运行选项，请刷新后重选");
    }
    Ok(())
}
