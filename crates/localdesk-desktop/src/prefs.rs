use anyhow::{Context, Result};
use localdesk_transport::{default_config_dir, ensure_private_dir, write_private_file};
use serde::{Serialize, Deserialize};
use std::path::PathBuf;
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Prefs {
    pub mdns_broadcast: bool,
    pub close_to_tray: bool,
    pub fullscreen: bool,
    pub osd: bool,
    pub match_resolution: bool,
    pub auto_reconnect: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            mdns_broadcast: true,
            close_to_tray: true,
            fullscreen: false,
            osd: false,
            match_resolution: false,
            auto_reconnect: true,
        }
    }
}

fn path() -> Result<PathBuf> {
    Ok(
        default_config_dir()
            .context("无法定位配置目录")?
            .join("desktop_prefs.json"),
    )
}

impl Prefs {
    pub fn load() -> Result<Self> {
        match std::fs::read(path()?) {
            Ok(data) => Ok(serde_json::from_slice(&data)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }
    pub fn save(&self) -> Result<()> {
        let file = path()?;
        ensure_private_dir(file.parent().context("无法定位配置目录")?)?;
        write_private_file(&file, &serde_json::to_vec_pretty(self)?, true)
    }
}

#[test]
fn only_non_sensitive_preferences() -> Result<()> {
    let data = serde_json::to_value(Prefs::default())?;
    let obj = data.as_object().context("object")?;
    assert_eq!(obj.len(), 6);
    assert!(serde_json::from_str::<Prefs>("{}")?.mdns_broadcast);
    assert!(obj.values().all(serde_json::Value::is_boolean));
    assert!(serde_json::from_str::< Prefs > (r#"{"password":"canary"}"#).is_err());
    Ok(())
}
