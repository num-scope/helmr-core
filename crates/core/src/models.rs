//! Configuration discovery is local and read-only, including on SSH hosts.
use helmr_protocol::{ModelOption, ModelSource};
use std::{
    fs,
    io::{ErrorKind, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};
type Result<T> = std::result::Result<T, &'static str>;
const UNREADABLE: &str = "无法读取智能体配置";
const INVALID: &str = "智能体配置文件类型或大小无效";
const UNAVAILABLE: &str = "当前配置中没有该供应商或模型，请重新选择";
pub(super) fn read(path: &Path, limit: u64) -> Result<Option<String>> {
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    {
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

pub fn list(agent: &str, cwd: Option<&str>) -> Result<Vec<ModelOption>> {
    let driver = crate::provider::driver(agent).ok_or(UNAVAILABLE)?;
    (driver.catalog)(cwd)
}
pub fn resolve(
    agent: &str,
    cwd: Option<&str>,
    id: Option<&str>,
    source: Option<&ModelSource>,
) -> Result<ModelOption> {
    let models = list(agent, cwd)?;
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
            !crate::provider::capabilities(agent)
                .permission_modes
                .contains(v)
        })
    {
        return Err("当前模型或智能体不支持所选运行选项，请刷新后重选");
    }
    crate::provider::driver(agent)
        .ok_or(UNAVAILABLE)?
        .apply_defaults(model, settings);
    Ok(())
}
