//! Local worktree operations. All Git and filesystem probes run off the UI thread.
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use helmr_protocol::git::{Action, Loaded, Repo, Tree};

pub fn execute(space: &str, action: Action, with_branches: bool) -> Result<Loaded, String> {
    if !Path::new(space).is_absolute() {
        return Err("工作树需要绝对路径".into());
    }
    let removed = match &action {
        Action::Remove(t) => Some(t.cwd.clone()),
        _ => None,
    };
    let created = run(action, space)?;
    let repo = read(space, with_branches)?;
    Ok(Loaded {
        repo,
        created,
        removed,
        with_branches,
    })
}
pub(crate) fn git(dir: &str, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("git");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
    ] {
        cmd.env_remove(key);
    }
    let out = cmd
        .current_dir(dir)
        .args([
            "--no-optional-locks",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
        ])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .map_err(|err| format!("无法运行 Git · {err}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr)
            .trim()
            .chars()
            .take(600)
            .collect());
    }
    String::from_utf8(out.stdout).map_err(|_| "Git 返回了无法显示的目录或分支名称".into())
}

fn parse_list(raw: &str) -> Vec<Tree> {
    raw.split("\0\0")
        .filter(|record| !record.is_empty())
        .enumerate()
        .filter_map(|(i, record)| {
            let mut fields = record.split('\0');
            let path = fields.next()?.strip_prefix("worktree ")?;
            let mut tree = Tree {
                path: path.into(),
                primary: i == 0,
                ..Tree::default()
            };
            for field in fields {
                if let Some(branch) = field.strip_prefix("branch refs/heads/") {
                    tree.branch = branch.into();
                } else if let Some(head) = field.strip_prefix("HEAD ") {
                    tree.head = head.into();
                } else {
                    match field.split(' ').next()? {
                        "locked" => tree.locked = true,
                        "prunable" => tree.missing = true,
                        "bare" => tree.bare = true,
                        _ => {}
                    }
                }
            }
            Some(tree)
        })
        .collect()
}

fn trees(space: &str) -> Result<Vec<Tree>, String> {
    let root = Path::new(space)
        .canonicalize()
        .map_err(|e| format!("空间目录不可用 · {e}"))?;
    let mut trees = parse_list(&git(space, &["worktree", "list", "--porcelain", "-z"])?);
    // Keep a space opened on a subdirectory scoped to that subdirectory in every checkout.
    let base = trees
        .iter()
        .filter(|t| !t.bare && root.starts_with(&t.path))
        .max_by_key(|t| t.path.len())
        .ok_or("无法定位空间所属的工作树")?;
    let relative = root.strip_prefix(&base.path).unwrap();
    for tree in &mut trees {
        let mut cwd = PathBuf::from(&tree.path);
        if !relative.as_os_str().is_empty() {
            cwd.push(relative);
        }
        tree.missing |= !cwd.is_dir()
            || !Path::new(&tree.path).join(".git").exists() && !tree.bare
            || !cwd.canonicalize().is_ok_and(|p| p.starts_with(&tree.path));
        tree.cwd = if cwd == root {
            space.into()
        } else {
            cwd.into_os_string()
                .into_string()
                .map_err(|_| "无法显示工作树路径")?
        };
    }
    Ok(trees)
}

fn read(space: &str, with_branches: bool) -> Result<Option<Repo>, String> {
    let trees = match trees(space) {
        Ok(trees) => trees,
        Err(e) if e.contains("not a git repository") => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut branches = Vec::new();
    if with_branches {
        let refs = git(
            space,
            &[
                "for-each-ref",
                "--format=%(refname:lstrip=2)",
                "refs/heads/",
            ],
        )?;
        for name in refs
            .lines()
            .filter(|name| !trees.iter().any(|t| t.branch == *name))
        {
            branches.push((name.into(), name.into()));
        }
    }
    Ok(Some(Repo { trees, branches }))
}

fn check_branch(space: &str, branch: &str) -> Result<(), String> {
    if branch.starts_with('-')
        || branch == "HEAD"
        || branch == "@"
        || branch.len() > 1024
        || git(
            space,
            &["check-ref-format", &format!("refs/heads/{branch}")],
        )
        .is_err()
    {
        return Err("分支名无效，请检查空格、斜杠和特殊字符".into());
    }
    Ok(())
}

fn run(action: Action, space: &str) -> Result<Option<String>, String> {
    match action {
        Action::Scan => Ok(None),
        Action::Switch { tree, branch, new } => {
            check_branch(space, &branch)?;
            let list = trees(space)?;
            if !list.contains(&tree) || tree.bare || tree.missing {
                return Err("工作树已变化，请刷新后重试".into());
            }
            if list.iter().any(|t| t.branch == branch) {
                return Err("该分支已在工作树中使用".into());
            }
            if new {
                git(
                    &tree.path,
                    &[
                        "switch",
                        "--no-guess",
                        "--no-overwrite-ignore",
                        "-c",
                        &branch,
                    ],
                )?;
            } else {
                let reference = format!("refs/heads/{branch}");
                git(&tree.path, &["show-ref", "--verify", "--quiet", &reference])
                    .map_err(|_| "本地分支不存在")?;
                let cwd = Path::new(&tree.cwd)
                    .canonicalize()
                    .map_err(|_| "项目目录不可用")?;
                let relative = cwd.strip_prefix(&tree.path).map_err(|_| "项目目录已变化")?;
                if !relative.as_os_str().is_empty() {
                    let entry = format!("{reference}:{}", relative.display());
                    if !git(&tree.path, &["cat-file", "-t", &entry])
                        .is_ok_and(|t| t.trim() == "tree")
                    {
                        return Err("目标分支没有当前项目子目录".into());
                    }
                }
                git(
                    &tree.path,
                    &[
                        "switch",
                        "--no-guess",
                        "--no-overwrite-ignore",
                        "--",
                        &branch,
                    ],
                )?;
            }
            Ok(None)
        }
        Action::Create {
            branch,
            new,
            path,
            from,
        } => {
            if new
                && !(matches!(from.len(), 40 | 64) && from.bytes().all(|v| v.is_ascii_hexdigit()))
            {
                return Err("无效的起始提交".into());
            }
            check_branch(space, &branch)?;
            let target = Path::new(&path);
            if !target.is_absolute() || target.file_name().is_none() {
                return Err("请输入新目录的绝对路径".into());
            }
            if target.symlink_metadata().is_ok() {
                return Err("目标已存在，请使用新的目录名".into());
            }
            let parent = target
                .parent()
                .unwrap()
                .canonicalize()
                .map_err(|_| "目标的上级目录不存在或不可访问")?;
            let target = parent.join(target.file_name().unwrap());
            let path = target.to_str().ok_or("无法读取目标目录名")?;
            let list = trees(space)?;
            if list.iter().any(|t| target.starts_with(&t.path)) {
                return Err("请将新目录放在已有工作树之外".into());
            }
            let reference = format!("refs/heads/{branch}");
            let exists = git(space, &["show-ref", "--verify", "--quiet", &reference]).is_ok();
            if new && exists {
                return Err("该分支已存在，请选择「已有分支」或更换名称".into());
            }
            if !new && (!exists || list.iter().any(|t| t.branch == branch)) {
                return Err("此本地分支不存在或已被其他工作树使用".into());
            }
            let anchor = list
                .iter()
                .find(|t| t.cwd == space)
                .ok_or("空间的工作树已变化")?;
            let absolute = Path::new(space).canonicalize().map_err(|e| e.to_string())?;
            let relative = absolute
                .strip_prefix(&anchor.path)
                .map_err(|_| "空间目录已变化")?;
            let base = if new { &from } else { &reference };
            if !relative.as_os_str().is_empty() {
                let entry = format!("{base}:{}", relative.display());
                if !git(space, &["cat-file", "-t", &entry]).is_ok_and(|t| t.trim() == "tree") {
                    return Err("目标提交中没有空间对应的子目录".into());
                }
            }
            if new {
                git(
                    space,
                    &["worktree", "add", "-b", &branch, "--", path, &from],
                )?;
            } else {
                git(space, &["worktree", "add", "--", path, &branch])?;
            }
            Ok(Some(path.into()))
        }
        Action::Remove(expected) => {
            let current = trees(space)?
                .into_iter()
                .find(|t| t.path == expected.path)
                .ok_or("工作树已不存在")?;
            if current != expected
                || current.primary
                || current.locked
                || current.missing
                || current.bare
                || current.cwd == space
            {
                return Err("工作树状态已变化或受保护，请刷新列表".into());
            }
            if current.branch.is_empty()
                && git(
                    space,
                    &[
                        "for-each-ref",
                        "--count=1",
                        "--contains",
                        &current.head,
                        "refs/heads/",
                        "refs/remotes/",
                        "refs/tags/",
                    ],
                )?
                .is_empty()
            {
                return Err("此分离提交没有分支或标签保留，请先在 Git 中为它建立分支".into());
            }
            let status = git(
                &current.path,
                &[
                    "status",
                    "--porcelain=v1",
                    "-z",
                    "--ignored=matching",
                    "--untracked-files=normal",
                    "--ignore-submodules=none",
                ],
            )?;
            if !status.is_empty() {
                return Err("目录中有改动、未跟踪或被忽略的文件，已取消移除".into());
            }
            git(space, &["worktree", "remove", "--", &current.path])?;
            Ok(None)
        }
    }
}

#[test]
fn worktree_records_keep_paths_and_protection_flags() {
    let trees = parse_list(concat!(
        "worktree /repo\0HEAD 1234\0branch refs/heads/main\0\0",
        "worktree /临时 路径\n一\0HEAD abcdef0123\0detached\0locked maintenance\0\0",
        "worktree /old\0HEAD 5678\0branch refs/heads/fix/布局\0prunable missing\0\0"
    ));
    assert_eq!(trees.len(), 3);
    assert!(trees[0].primary);
    assert_eq!(trees[1].path, "/临时 路径\n一");
    assert_eq!(trees[1].label(), "分离 HEAD · abcdef01");
    assert!(trees[1].locked && !trees[1].primary);
    assert!(trees[2].missing);
    assert_eq!(trees[2].branch, "fix/布局");
}
