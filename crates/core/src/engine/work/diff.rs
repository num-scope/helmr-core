//! Explicit transfer of tracked edits between two checkouts at the same base.
use super::*;
use crate::git::git;

pub(super) fn tracked(dir: &str) -> Result<String, String> {
    let patch = git(
        dir,
        &[
            "diff",
            "--binary",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "HEAD",
            "--",
            ".",
        ],
    )?;
    if patch.len() > MAX_TEXT {
        return Err("Patch exceeds 64 KiB".into());
    }
    Ok(patch)
}
pub(super) fn apply(dir: &str, patch: &str) -> Result<(), String> {
    if !git(dir, &["status", "--porcelain", "--untracked-files=no"])?
        .trim()
        .is_empty()
    {
        return Err("Destination has tracked changes".into());
    }
    let root = git(dir, &["rev-parse", "--show-toplevel"])?;
    let mut tmp = tempfile::NamedTempFile::new().map_err(|e| e.to_string())?;
    tmp.write_all(patch.as_bytes()).map_err(|e| e.to_string())?;
    let path = tmp.path().to_str().ok_or("Invalid temporary path")?;
    git(root.trim_end(), &["apply", "--check", "--", path])?;
    git(root.trim_end(), &["apply", "--", path])?;
    Ok(())
}

impl Engine {
    pub(in crate::engine) fn work_diff(
        &mut self,
        key: String,
        request: Value,
        task: String,
        index: usize,
        token: Option<String>,
    ) {
        let run = self
            .work
            .board
            .tasks
            .iter()
            .find(|t| t.id == task)
            .and_then(|t| t.runs.get(index));
        let Some(run) =
            run.filter(|r| r.step.mode == Mode::Isolate && !r.cwd.is_empty() && !r.state.active())
        else {
            self.reply_git(&key, request, Err(invalid("No completed worktree")));
            return;
        };
        let source = run.cwd.clone();
        let dest = run.step.folder.clone();
        if self.git_jobs > 0
            || self.sessions.values().any(|j| {
                let s = &j.info.summary;
                (s.cwd == dest || s.cwd == source)
                    && matches!(s.status, Status::Blocked | Status::Working)
            })
        {
            self.reply_git(&key, request, Err(invalid("Project busy")));
            return;
        }
        self.git_jobs += 1;
        self.work.applying = true;
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || -> Result<Value, String> {
                let head = git(&source, &["rev-parse", "HEAD"])?;
                let patch = tracked(&source)?;
                let fingerprint = digest(&format!("{source}:{dest}:{head}:{patch}"));
                if let Some(expected) = token {
                    if patch.is_empty()
                        || expected != fingerprint
                        || head != git(&dest, &["rev-parse", "HEAD"])?
                    {
                        return Err("Diff or branch changed. Review again.".into());
                    }
                    apply(&dest, &patch)?;
                    return Ok(json!({"applied":true}));
                }
                Ok(json!({"patch":patch,"token":fingerprint,"destination":dest}))
            })
            .await
            .map_err(|_| invalid("Git interrupted"))
            .and_then(|r| r.map_err(|e| invalid(&e)));
            let _ = tx.send(EngineMsg::DiffDone(key, request, result)).await;
        });
    }
}
