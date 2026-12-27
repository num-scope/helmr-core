//! Machine-scoped data. Selection, drafts, pinned rows and read positions are client-local.
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Workspace {
    pub spaces: Vec<String>,
    pub projects: Vec<Project>,
    #[serde(default)]
    pub worktrees: HashMap<String, Checkout>,
    #[serde(default)]
    pub hidden: HashSet<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Registry {
    pub revision: u64,
    pub workspace: Workspace,
    #[serde(default)]
    pub hosts: Vec<String>,
}

#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub folder: String,
    #[serde(rename = "group")]
    pub space: String,
    pub color: usize,
}

impl Project {
    pub fn name(&self) -> &str {
        std::path::Path::new(&self.folder)
            .file_name()
            .and_then(|p| p.to_str())
            .unwrap_or(&self.folder)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Checkout {
    #[serde(rename = "space")]
    pub project: String,
    pub branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<crate::git::Tree>,
}

pub fn valid_host(host: &str) -> bool {
    let (user, name) = match host.split_once('@') {
        Some(("", _)) => return false,
        Some(pair) => pair,
        None => ("", host),
    };
    host.len() <= 100
        && !host.starts_with('-')
        && !name.starts_with('-')
        && !matches!(name, "" | "." | "..")
        && user
            .bytes()
            .chain(name.bytes())
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Activity {
    pub working: u64,
    pub blocked: u64,
    pub failed: u64,
    pub idle: u64,
}

/// Apply a single repository scan to the machine's index. The same rule
/// projects legacy desktop caches while their initial import is in flight.
pub fn reconcile(
    projects: &[Project],
    worktrees: &mut HashMap<String, Checkout>,
    source: &str,
    trees: &[crate::git::Tree],
) -> bool {
    let folders: HashMap<_, _> = projects
        .iter()
        .map(|p| (p.folder.as_str(), p.space.as_str()))
        .collect();
    let Some(&space) = folders.get(source) else {
        return false;
    };
    let parent = trees
        .first()
        .filter(|t| {
            t.primary && !t.bare && !t.missing && folders.get(t.cwd.as_str()) == Some(&space)
        })
        .map_or(source, |t| t.cwd.as_str());
    let children: HashMap<_, _> = trees
        .iter()
        .filter(|t| t.cwd != parent && !t.missing && !t.bare)
        .filter(|t| folders.get(t.cwd.as_str()).is_none_or(|&s| s == space))
        .map(|t| (t.cwd.as_str(), t))
        .collect();

    // Reconcile only the repository we scanned. Other projects stay intact.
    let before = worktrees.len();
    worktrees.retain(|cwd, link| {
        (link.project != parent && link.project != source) || children.contains_key(cwd.as_str())
    });
    let mut changed = worktrees.len() != before;
    for (cwd, tree) in children {
        if let Some(old) = worktrees.get(cwd) {
            if old.project != source && old.project != parent {
                continue;
            }
            if old.project == parent && old.tree.as_ref() == Some(tree) {
                continue;
            }
        }
        worktrees.insert(
            cwd.to_owned(),
            Checkout {
                project: parent.to_owned(),
                branch: tree.label(),
                tree: Some(tree.clone()),
            },
        );
        changed = true;
    }
    changed
}
