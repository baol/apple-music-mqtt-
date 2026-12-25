//! Home Assistant MQTT discovery and command parsing (device-based discovery).
//!
//! | key        | platform | purpose                                               |
//! |------------|----------|-------------------------------------------------------|
//! | power      | switch   | ON resumes (or starts the last/first playlist), OFF pauses |
//! | playlist   | select   | library playlists                                     |
//! | album      | select   | most recently added library albums                    |
//! | search     | text     | catalog search, plays the top result                  |
//! | next/prev  | button   | skip                                                  |
//! | refresh    | button   | re-read playlists and albums                          |
//! | shuffle    | switch   |                                                       |
//! | repeat     | select   | off / one / all                                       |
//! | volume     | number   | Apple Music player volume                             |
//! | now_playing| sensor   | track; attributes: artist, album, position, artwork…  |
//! | status     | sensor   | offline / signed_out / idle / loading / playing / paused / error |
//! | artwork    | image    | cover of the current track                            |
//! | playlists  | sensor   | count; compact `items` rows (for the cover wall card) |
//! | albums     | sensor   | count; compact `items` rows (for the cover wall card) |
//!
//! Extra command topic `<base>/play/set`: `{"kind": "album", "id": "l.xxxx"}` (kinds:
//! playlist, album, song, station), used by the cover wall card and automations.

use serde_json::{Map, Value, json};

use crate::config::MqttConfig;

pub const STATUS_OPTIONS: [&str; 7] = [
    "offline",
    "signed_out",
    "idle",
    "loading",
    "playing",
    "paused",
    "error",
];

#[derive(Debug, Clone)]
pub struct Topics {
    pub base: String,
    pub discovery: String,
    pub ha_status: String,
}

impl Topics {
    pub fn new(cfg: &MqttConfig) -> Self {
        Self {
            base: format!("{}/{}", cfg.base_topic, cfg.device_id),
            discovery: format!("{}/device/{}/config", cfg.discovery_prefix, cfg.device_id),
            ha_status: format!("{}/status", cfg.discovery_prefix),
        }
    }
    pub fn state(&self, name: &str) -> String {
        format!("{}/{name}", self.base)
    }
    pub fn cmd(&self, name: &str) -> String {
        format!("{}/{name}/set", self.base)
    }
    pub fn availability(&self) -> String {
        self.state("availability")
    }
    pub fn cmd_wildcard(&self) -> String {
        format!("{}/+/set", self.base)
    }
}

#[derive(Debug, PartialEq)]
pub enum Command {
    Power(bool),
    Playlist(String),
    Album(String),
    Search(String),
    Play {
        kind: String,
        id: String,
        name: Option<String>,
    },
    Next,
    Prev,
    Refresh,
    Shuffle(bool),
    Repeat(String),
    Volume(u8),
}

fn on_off(text: &str) -> Option<bool> {
    match text.to_ascii_uppercase().as_str() {
        "ON" | "1" | "TRUE" | "PLAY" => Some(true),
        "OFF" | "0" | "FALSE" | "PAUSE" | "STOP" => Some(false),
        _ => None,
    }
}

const KINDS: [&str; 4] = ["playlist", "album", "song", "station"];

/// `{"kind": "album", "id": "l.x"}` or `album:l.x`.
fn parse_play(text: &str) -> Option<Command> {
    let (kind, id, name) = if text.starts_with('{') {
        let v: Value = serde_json::from_str(text).ok()?;
        (
            v["kind"].as_str()?.to_string(),
            v["id"].as_str()?.to_string(),
            v["name"].as_str().map(String::from),
        )
    } else {
        let (k, i) = text.split_once(':')?;
        (k.trim().to_string(), i.trim().to_string(), None)
    };
    (KINDS.contains(&kind.as_str()) && !id.is_empty()).then_some(Command::Play { kind, id, name })
}

pub fn parse_command(t: &Topics, topic: &str, payload: &[u8]) -> Option<Command> {
    let name = topic
        .strip_prefix(&t.base)?
        .strip_prefix('/')?
        .strip_suffix("/set")?;
    let text = String::from_utf8_lossy(payload).trim().to_string();
    Some(match name {
        "power" => Command::Power(on_off(&text)?),
        "playlist" => Command::Playlist(text),
        "album" => Command::Album(text),
        "search" => Command::Search(text),
        "play" => parse_play(&text)?,
        "next" => Command::Next,
        "prev" => Command::Prev,
        "refresh" => Command::Refresh,
        "shuffle" => Command::Shuffle(on_off(&text)?),
        "repeat" => match text.to_ascii_lowercase().as_str() {
            m @ ("off" | "one" | "all") => Command::Repeat(m.to_string()),
            _ => return None,
        },
        "volume" => Command::Volume(text.parse::<f32>().ok()?.round().clamp(0.0, 100.0) as u8),
        _ => return None,
    })
}

/// Component keys (with platform) in a retained discovery payload, skipping removal stubs.
pub fn discovery_components(payload: &[u8]) -> Vec<(String, String)> {
    let Ok(v) = serde_json::from_slice::<Value>(payload) else {
        return vec![];
    };
    let Some(cmps) = v.get("cmps").and_then(Value::as_object) else {
        return vec![];
    };
    cmps.iter()
        .filter(|(_, c)| c.as_object().is_some_and(|o| o.len() > 1))
        .filter_map(|(k, c)| Some((k.clone(), c.get("p")?.as_str()?.to_string())))
        .collect()
}

pub fn discovery_payload(
    cfg: &MqttConfig,
    t: &Topics,
    playlists: &[String],
    albums: &[String],
    removed: &[(String, String)],
) -> Value {
    let id = &cfg.device_id;
    let uid = |k: &str| format!("{id}_{k}");
    let version = env!("CARGO_PKG_VERSION");
    let mut payload = json!({
        "dev": { "ids": [id], "name": cfg.device_name, "mf": "apple-music-mqtt",
                 "mdl": "Apple Music web player", "sw": version },
        "o": { "name": "apple-music-mqtt", "sw": version },
        "avty_t": t.availability(),
        "qos": 1,
        "cmps": {
            "power": { "p": "switch", "name": "Power", "uniq_id": uid("power"), "icon": "mdi:apple",
                       "cmd_t": t.cmd("power"), "stat_t": t.state("power") },
            "playlist": { "p": "select", "name": "Playlist", "uniq_id": uid("playlist"),
                          "icon": "mdi:playlist-music", "cmd_t": t.cmd("playlist"),
                          "stat_t": t.state("playlist"), "options": options(playlists) },
            "album": { "p": "select", "name": "Album", "uniq_id": uid("album"), "icon": "mdi:album",
                       "cmd_t": t.cmd("album"), "stat_t": t.state("album"), "options": options(albums) },
            "search": { "p": "text", "name": "Search and play", "uniq_id": uid("search"),
                        "icon": "mdi:magnify", "cmd_t": t.cmd("search"), "stat_t": t.state("search"),
                        "max": 100 },
            "next": { "p": "button", "name": "Next track", "uniq_id": uid("next"),
                      "icon": "mdi:skip-next", "cmd_t": t.cmd("next") },
            "prev": { "p": "button", "name": "Previous track", "uniq_id": uid("prev"),
                      "icon": "mdi:skip-previous", "cmd_t": t.cmd("prev") },
            "refresh": { "p": "button", "name": "Refresh library", "uniq_id": uid("refresh"),
                         "icon": "mdi:refresh", "ent_cat": "config", "cmd_t": t.cmd("refresh") },
            "shuffle": { "p": "switch", "name": "Shuffle", "uniq_id": uid("shuffle"),
                         "icon": "mdi:shuffle-variant", "cmd_t": t.cmd("shuffle"),
                         "stat_t": t.state("shuffle") },
            "repeat": { "p": "select", "name": "Repeat", "uniq_id": uid("repeat"), "icon": "mdi:repeat",
                        "cmd_t": t.cmd("repeat"), "stat_t": t.state("repeat"),
                        "options": ["off", "one", "all"] },
            "volume": { "p": "number", "name": "Volume", "uniq_id": uid("volume"),
                        "icon": "mdi:volume-high", "cmd_t": t.cmd("volume"), "stat_t": t.state("volume"),
                        "min": 0, "max": 100, "step": 1, "mode": "slider",
                        "unit_of_measurement": "%" },
            "now_playing": { "p": "sensor", "name": "Now playing", "uniq_id": uid("now_playing"),
                             "icon": "mdi:music", "stat_t": t.state("now_playing"),
                             "json_attr_t": t.state("attributes") },
            "status": { "p": "sensor", "name": "Status", "uniq_id": uid("status"),
                        "icon": "mdi:information-outline", "dev_cla": "enum",
                        "options": STATUS_OPTIONS, "stat_t": t.state("status") },
            "artwork": { "p": "image", "name": "Artwork", "uniq_id": uid("artwork"),
                         "url_t": t.state("artwork") },
            "playlists": { "p": "sensor", "name": "Playlists", "uniq_id": uid("playlists"),
                           "icon": "mdi:playlist-music-outline", "stat_t": t.state("playlists"),
                           "json_attr_t": t.state("playlists_items") },
            "albums": { "p": "sensor", "name": "Albums", "uniq_id": uid("albums"),
                        "icon": "mdi:album", "stat_t": t.state("albums"),
                        "json_attr_t": t.state("albums_items") },
        },
    });
    let cmps: &mut Map<String, Value> = payload["cmps"].as_object_mut().expect("cmps");
    for (key, platform) in removed {
        cmps.entry(key.clone())
            .or_insert_with(|| json!({ "p": platform }));
    }
    payload
}

/// HA rejects a select without options; offer a placeholder until the library is loaded.
fn options(list: &[String]) -> Vec<String> {
    if list.is_empty() {
        vec!["—".into()]
    } else {
        list.to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands() {
        let t = Topics::new(&MqttConfig::default());
        let p = |name: &str, payload: &str| {
            parse_command(
                &t,
                &format!("apple-music-mqtt/apple_music/{name}/set"),
                payload.as_bytes(),
            )
        };
        assert_eq!(p("power", "ON"), Some(Command::Power(true)));
        assert_eq!(p("volume", "42.4"), Some(Command::Volume(42)));
        assert_eq!(p("repeat", "All"), Some(Command::Repeat("all".into())));
        assert_eq!(p("repeat", "sometimes"), None);
        assert_eq!(
            p("play", r#"{"kind":"album","id":"l.abc"}"#),
            Some(Command::Play {
                kind: "album".into(),
                id: "l.abc".into(),
                name: None
            })
        );
        assert_eq!(
            p("play", "playlist:p.xyz"),
            Some(Command::Play {
                kind: "playlist".into(),
                id: "p.xyz".into(),
                name: None
            })
        );
        assert_eq!(p("play", "artist:123"), None);
        assert_eq!(p("unknown", "x"), None);
    }

    #[test]
    fn discovery_stubs() {
        let cfg = MqttConfig::default();
        let t = Topics::new(&cfg);
        let removed = vec![("old".to_string(), "sensor".to_string())];
        let v = discovery_payload(&cfg, &t, &[], &["A – B".into()], &removed);
        assert_eq!(v["cmps"]["playlist"]["options"], json!(["—"]));
        assert_eq!(v["cmps"]["album"]["options"], json!(["A – B"]));
        let comps = discovery_components(v.to_string().as_bytes());
        assert!(comps.contains(&("albums".into(), "sensor".into())));
        assert!(!comps.iter().any(|(k, _)| k == "old"));
    }
}
