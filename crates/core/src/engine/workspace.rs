use super::*;
use helmr_protocol::workspace::{Registry, Workspace, valid_host};
use std::{fs, io::Write, os::unix::fs::OpenOptionsExt, path::Path};

const LIMIT: usize = MAX_FRAME / 2;

fn validate(registry: &Registry) -> Result<(), Error> {
    let w = &registry.workspace;
    let spaces: HashSet<_> = w.spaces.iter().collect();
    let hosts: HashSet<_> = registry.hosts.iter().collect();
    if hosts.len() != registry.hosts.len() || hosts.iter().any(|s| !valid_host(s)) {
        return Err(invalid("主机地址无效或重复"));
    }
    if spaces.is_empty()
        || spaces.len() != w.spaces.len()
        || spaces
            .iter()
            .any(|s| s.trim().is_empty() || s.len() > 1024 || s.contains(char::is_control))
    {
        return Err(invalid("请保留至少一个空间，名称不能为空或重复"));
    }
    let path = |s: &str| Path::new(s).is_absolute() && s.len() <= 4096 && !s.contains('\0');
    let mut folders = HashMap::new();
    for p in &w.projects {
        if !path(&p.folder)
            || !spaces.contains(&p.space)
            || folders.insert(&p.folder, &p.space).is_some()
        {
            return Err(invalid("项目目录无效、重复或所属空间不存在"));
        }
    }
    for (cwd, t) in &w.worktrees {
        if !path(cwd)
            || !folders.contains_key(&t.project)
            || w.worktrees.contains_key(&t.project)
            || folders
                .get(cwd)
                .is_some_and(|s| Some(s) != folders.get(&t.project))
            || t.tree
                .as_ref()
                .is_some_and(|tree| tree.cwd != *cwd || !path(&tree.path))
        {
            return Err(invalid("工作树缺少有效的父项目或目录不匹配"));
        }
    }
    if w.hidden.iter().any(|s| !path(s)) {
        return Err(invalid("隐藏项目路径无效"));
    }
    Ok(())
}

pub(super) fn load(dir: &Path) -> Result<Registry> {
    let file = dir.with_file_name("workspace.json");
    match fs::read(file) {
        Ok(data) => {
            anyhow::ensure!(data.len() <= LIMIT, "workspace exceeds size limit");
            let registry = serde_json::from_slice(&data)?;
            validate(&registry).map_err(|e| anyhow::anyhow!(e.message))?;
            Ok(registry)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Registry::default()),
        Err(e) => Err(e.into()),
    }
}

impl Engine {
    pub(super) fn save_workspace(
        &mut self,
        author: &str,
        revision: u64,
        workspace: Workspace,
        hosts: Option<Vec<String>>,
    ) -> Reply {
        if revision != self.registry.revision {
            return Err(failure(
                "conflict",
                "另一客户端已更新空间，请基于最新数据重试",
            ));
        }
        let next = Registry {
            revision: revision
                .checked_add(1)
                .ok_or_else(|| invalid("revision overflow"))?,
            workspace,
            hosts: hosts.unwrap_or_else(|| self.registry.hosts.clone()),
        };
        validate(&next)?;
        if next.workspace == self.registry.workspace && next.hosts == self.registry.hosts {
            return Ok(json!(self.registry));
        }
        let bytes = serde_json::to_vec(&next).map_err(|_| invalid("无法序列化空间"))?;
        if bytes.len() > LIMIT {
            return Err(invalid("空间配置超过大小限制"));
        }
        let dest = self.dir.with_file_name("workspace.json");
        let tmp = dest.with_extension(id());
        let save = || -> std::io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .create_new(true)
                .mode(0o600)
                .write(true)
                .open(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(&tmp, &dest)
        };
        if let Err(e) = save() {
            let _ = fs::remove_file(&tmp);
            return Err(failure("storage", &e.to_string()));
        }
        let changed_hosts = self.registry.hosts != next.hosts;
        self.registry = next;
        if changed_hosts {
            self.broadcast_activity(false);
        }
        let data = json!(self.registry);
        let event = event_bytes(&Event {
            event: "workspace.changed".to_owned(),
            data: data.clone(),
        });
        self.clients.retain(|id, c| {
            id == author || !c.workspace_watch || c.out.try_send(event.clone()).is_ok()
        });
        Ok(data)
    }
}
