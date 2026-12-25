use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub mqtt: MqttConfig,
    pub chrome: ChromeConfig,
    pub library: LibraryConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct MqttConfig {
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    pub client_id: String,
    pub discovery_prefix: String,
    /// State/command topics: `<base_topic>/<device_id>/...`
    pub base_topic: String,
    pub device_id: String,
    pub device_name: String,
    /// Shared retained topic naming the app that currently plays audio; every app using it
    /// pauses when another one takes over. "" disables the handoff.
    pub audio_owner_topic: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ChromeConfig {
    /// Google Chrome (has Widevine; most Chromium builds do not). Empty: search for it.
    pub binary: PathBuf,
    /// Dedicated profile holding the Apple Music sign-in. `~` is expanded.
    pub profile: PathBuf,
    /// DevTools port, bound to 127.0.0.1.
    pub debug_port: u16,
    /// music.apple.com storefront opened at startup, e.g. "us". Once signed in, the
    /// account's own storefront applies.
    pub storefront: String,
    pub headless: bool,
    /// Extra command-line arguments.
    pub extra_args: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LibraryConfig {
    /// Re-read library playlists and albums this often (also at sign-in and on "Refresh").
    pub refresh_mins: u64,
    /// At most this many albums (the most recently added); the wall shows them Artist/Year.
    pub albums_limit: usize,
    /// How many of those (most recent) also go into the Album dropdown.
    pub albums_select_limit: usize,
    /// MusicKit volume 0..=100 applied at startup.
    pub initial_volume: u8,
}

impl Default for MqttConfig {
    fn default() -> Self {
        Self {
            host: "localhost".into(),
            port: 1883,
            username: None,
            password: None,
            client_id: "apple-music-mqtt".into(),
            discovery_prefix: "homeassistant".into(),
            base_topic: "apple-music-mqtt".into(),
            device_id: "apple_music".into(),
            device_name: "Apple Music".into(),
            audio_owner_topic: String::new(),
        }
    }
}

impl Default for ChromeConfig {
    fn default() -> Self {
        Self {
            binary: PathBuf::new(),
            profile: "~/.local/share/apple-music-mqtt/chrome".into(),
            debug_port: 9223,
            storefront: "us".into(),
            headless: true,
            extra_args: vec![],
        }
    }
}

impl Default for LibraryConfig {
    fn default() -> Self {
        Self {
            refresh_mins: 30,
            albums_limit: 1000,
            albums_select_limit: 50,
            initial_volume: 100,
        }
    }
}

impl Config {
    /// `~/.config/apple-music-mqtt/config.toml` (where install.sh puts it), if it exists.
    pub fn default_path() -> Option<PathBuf> {
        let p = expand_home(Path::new("~/.config/apple-music-mqtt/config.toml"));
        p.is_file().then_some(p)
    }

    pub fn load(path: Option<&Path>) -> Result<Self> {
        let mut cfg: Config = match path {
            None => Config::default(),
            Some(p) => {
                let text = std::fs::read_to_string(p)
                    .with_context(|| format!("reading {}", p.display()))?;
                toml::from_str(&text).with_context(|| format!("parsing {}", p.display()))?
            }
        };
        cfg.chrome.profile = expand_home(&cfg.chrome.profile);
        cfg.chrome.binary = expand_home(&cfg.chrome.binary);
        Ok(cfg)
    }
}

fn expand_home(p: &Path) -> PathBuf {
    match (p.strip_prefix("~"), std::env::var_os("HOME")) {
        (Ok(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => p.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// config.example.toml promises to list the built-in defaults.
    #[test]
    fn example_matches_defaults() {
        let example: Config = toml::from_str(include_str!("../config.example.toml")).unwrap();
        assert_eq!(format!("{example:?}"), format!("{:?}", Config::default()));
    }
}
