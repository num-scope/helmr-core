use super::*;
use helmr_protocol::{MAX_FRAME, git::Action};
use std::path::Path;

fn inside(cwd: &str, tree: &Path) -> bool {
    !cwd.is_empty()
        && (Path::new(cwd).starts_with(tree)
            || Path::new(cwd)
                .canonicalize()
                .is_ok_and(|dir| dir.starts_with(tree)))
}

impl Engine {
    pub(super) fn is_removing(&self, cwd: &str) -> bool {
        self.removing.as_ref().is_some_and(|tree| inside(cwd, tree))
    }

    pub(super) fn reply_git(&mut self, key: &str, id: Value, result: Reply) {
        if let Some(client) = self.clients.get(key) {
            let mut bytes = response(id.clone(), result);
            if bytes.len() > MAX_FRAME {
                bytes = response(id, Err(failure("oversize", "工作树列表过大")));
            }
            if client.out.try_send(bytes).is_err() {
                self.clients.remove(key);
            }
        }
    }

    pub(super) fn record_worktrees(
        &mut self,
        source: &str,
        loaded: &helmr_protocol::git::Loaded,
    ) -> Result<(), Error> {
        let w = &self.registry.workspace;
        if !w.projects.iter().any(|p| p.folder == source) {
            return Ok(());
        }
        let mut updated = w.worktrees.clone();
        let trees = loaded.repo.as_ref().map_or(&[][..], |r| r.trees.as_slice());
        if helmr_protocol::workspace::reconcile(&w.projects, &mut updated, source, trees) {
            let mut next = w.clone();
            next.worktrees = updated;
            // Notify the requester too. A Git reply is not a workspace-save acknowledgement.
            self.save_workspace("", self.registry.revision, next, None)?;
        }
        Ok(())
    }

    pub(super) fn git(
        &mut self,
        key: String,
        id: Value,
        space: String,
        action: Action,
        branches: bool,
    ) {
        if self.work.applying
            || self.git_jobs >= 8
            || self.removing.is_some() && !matches!(action, Action::Scan)
        {
            self.reply_git(&key, id, Err(failure("busy", "Git 正忙，请稍后刷新")));
            return;
        }
        let switching = matches!(action, Action::Switch { .. });
        let removing = if let Action::Remove(tree) | Action::Switch { tree, .. } = &action {
            let Ok(root) = Path::new(&tree.path).canonicalize() else {
                self.reply_git(&key, id, Err(invalid("工作树目录不可用")));
                return;
            };
            if !switching
                && self
                    .registry
                    .workspace
                    .projects
                    .iter()
                    .any(|p| inside(&p.folder, &root))
            {
                self.reply_git(&key, id, Err(invalid("工作树下仍有已添加的项目")));
                return;
            }
            if self.sessions.values().any(|j| {
                let s = &j.info.summary;
                (if switching {
                    matches!(s.status, Status::Working | Status::Blocked)
                } else {
                    s.status != Status::Closed
                }) && inside(&s.cwd, &root)
            }) || !switching
                && self
                    .bots
                    .iter()
                    .any(|b| !b.paused && inside(&b.folder, &root))
            {
                self.reply_git(
                    &key,
                    id,
                    Err(invalid(if switching {
                        "此工作树中的智能体正在运行，请在结束后切换分支"
                    } else {
                        "工作树内仍有未结束的会话或启用的 Bot"
                    })),
                );
                return;
            }
            self.removing = Some(root);
            true
        } else {
            false
        };
        self.git_jobs += 1;
        let tx = self.tx.clone();
        let source = space.clone();
        tokio::spawn(async move {
            let result =
                tokio::task::spawn_blocking(move || crate::git::execute(&space, action, branches))
                    .await
                    .map_err(|_| failure("git", "工作树操作被中断"))
                    .and_then(|r| r.map_err(|e| failure("git", &e)));
            let _ = tx
                .send(EngineMsg::GitDone(key, id, removing, source, result))
                .await;
        });
    }
}
