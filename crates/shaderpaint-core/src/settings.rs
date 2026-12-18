//! Small per-user settings (`settings.json` in `recent::settings_dir()`): the New dialog's last values. A missing or
//! unreadable file gives the defaults; saving is atomic.

use std::path::Path;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::{project, recent};

const FILE_NAME: &str = "settings.json";

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct Settings {
    pub new_width: u32,
    pub new_height: u32,
    /// What File → New starts with: "generator", "pixel" or "empty".
    pub new_start: String,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings { new_width: 1024, new_height: 1024, new_start: "generator".into() }
    }
}

impl Settings {
    pub fn load(folder: &Path) -> Settings {
        std::fs::read(folder.join(FILE_NAME))
            .ok()
            .and_then(|bytes: Vec<u8>| serde_json::from_slice::<Settings>(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn load_default() -> Settings {
        Settings::load(&recent::settings_dir())
    }

    pub fn save(&self, folder: &Path) -> Result<()> {
        std::fs::create_dir_all(folder)?;
        project::write_atomically(&folder.join(FILE_NAME), |writer| {
            serde_json::to_writer_pretty(writer, self)?;
            Ok(())
        })
    }

    pub fn save_default(&self) -> Result<()> {
        self.save(&recent::settings_dir())
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn settings_round_trip_and_fall_back_to_defaults() {
        let folder: PathBuf = std::env::temp_dir().join(format!("shaderpaint-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        assert_eq!(Settings::load(&folder), Settings::default(), "no file: defaults");
        let changed: Settings = Settings { new_width: 640, new_height: 360, new_start: "pixel".into() };
        changed.save(&folder).expect("save");
        assert_eq!(Settings::load(&folder), changed);
        std::fs::write(folder.join(FILE_NAME), b"[broken").expect("write");
        assert_eq!(Settings::load(&folder), Settings::default(), "unreadable: defaults");
        std::fs::write(folder.join(FILE_NAME), b"{\"new_width\": 99}").expect("write");
        assert_eq!(Settings::load(&folder).new_width, 99, "missing fields take their defaults");
        let _ = std::fs::remove_dir_all(&folder);
    }
}
