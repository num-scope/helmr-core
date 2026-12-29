//! Local update policy shared by the desktop and the headless supervisor.
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Write},
    path::Path,
};

pub const BUNDLED_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Auto,
    Notify,
    Off,
}

#[derive(Clone, Copy)]
pub enum Component {
    Desktop,
    Core,
}

impl Component {
    fn file(self) -> &'static str {
        match self {
            Self::Desktop => "desktop-update-mode",
            Self::Core => "core-update-mode",
        }
    }

    pub fn mode(self, home: &Path) -> Mode {
        match fs::read_to_string(home.join(self.file())).as_deref() {
            Ok("auto") => Mode::Auto,
            Ok("notify") => Mode::Notify,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Mode::Auto,
            _ => Mode::Off,
        }
    }

    pub fn save(self, home: &Path, mode: Mode) -> io::Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(home)?;
        file.write_all(match mode {
            Mode::Auto => b"auto",
            Mode::Notify => b"notify",
            Mode::Off => b"off",
        })?;
        file.persist(home.join(self.file()))?;
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
pub struct CoreStatus {
    pub bundled: String,
    pub installed: String,
    pub running: Option<String>,
    pub holder: Option<String>,
    pub protocol: u32,
    pub available: Option<String>,
    /// Unix seconds of the last verified update check, if known.
    pub checked_at: Option<u64>,
    pub enabled: bool,
}
