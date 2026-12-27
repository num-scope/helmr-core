use serde::{Deserialize, Serialize};
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Tree {
    pub path: String,
    pub cwd: String,
    pub branch: String,
    pub head: String,
    pub primary: bool,
    pub locked: bool,
    pub missing: bool,
    pub bare: bool,
}

impl Tree {
    pub fn label(&self) -> String {
        if !self.branch.is_empty() {
            self.branch.clone()
        } else if self.bare {
            "裸仓库".into()
        } else {
            format!("分离 HEAD · {:.8}", self.head)
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Repo {
    pub trees: Vec<Tree>,
    pub branches: Vec<(String, String)>,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Action {
    Scan,
    Switch {
        tree: Tree,
        branch: String,
        new: bool,
    },
    Create {
        branch: String,
        new: bool,
        path: String,
        from: String,
    },
    Remove(Tree),
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Loaded {
    pub repo: Option<Repo>,
    pub with_branches: bool,
    pub created: Option<String>,
    pub removed: Option<String>,
}
