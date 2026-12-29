//! Owns the player state and keeps Home Assistant in sync with it.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rumqttc::{AsyncClient, QoS};
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tracing::{info, warn};

use crate::chrome::{BridgeEvent, Item, Player, PlayerState};
use crate::config::Config;
use crate::ha::{self, Command, Topics};

/// Select placeholder: "not playing from this list".
const NONE: &str = "—";

/// Everything the controller reacts to (low rate; size differences are fine).
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum Input {
    /// (Re)connected to the broker, or HA restarted: republish everything.
    Announce,
    /// Our retained discovery config as stored on the broker.
    Discovery(Vec<u8>),
    Command(Command),
    Bridge(BridgeEvent),
    Library {
        playlists: anyhow::Result<Vec<Item>>,
        albums: anyhow::Result<Vec<Item>>,
    },
    /// Shared audio-owner topic changed.
    Owner(String),
    /// A page command failed.
    Failed(String),
    RefreshTimer,
}

/// What we last queued, for the select states and "power on".
#[derive(Debug, Clone)]
struct Source {
    kind: String,
    id: String,
    name: String,
}

pub struct Controller {
    cfg: Config,
    topics: Topics,
    client: AsyncClient,
    player: Player,
    inputs: UnboundedSender<Input>,

    connected: bool,
    state: PlayerState,
    state_at: String,
    error: Option<String>,
    source: Option<Source>,
    search: String,
    owner: String,
    /// (label, item) for the dropdowns; full lists for the cover wall.
    playlist_opts: Vec<(String, Item)>,
    album_opts: Vec<(String, Item)>,
    playlists: Vec<Item>,
    albums: Vec<Item>,
    library_loaded_for_session: bool,
    /// Option lists last sent in the discovery payload.
    published_opts: (Vec<String>, Vec<String>),
    published: Mutex<HashMap<String, Vec<u8>>>,
}

impl Controller {
    pub fn new(
        cfg: Config,
        client: AsyncClient,
        player: Player,
        inputs: UnboundedSender<Input>,
    ) -> Self {
        Self {
            topics: Topics::new(&cfg.mqtt),
            cfg,
            client,
            player,
            inputs,
            connected: false,
            state: PlayerState::default(),
            state_at: iso_now(),
            error: None,
            source: None,
            search: String::new(),
            owner: String::new(),
            playlist_opts: vec![],
            album_opts: vec![],
            playlists: vec![],
            albums: vec![],
            library_loaded_for_session: false,
            published_opts: (vec![], vec![]),
            published: Mutex::default(),
        }
    }

    pub async fn run(mut self, mut rx: UnboundedReceiver<Input>) {
        let tx = self.inputs.clone();
        let every = Duration::from_secs(self.cfg.library.refresh_mins.max(1) * 60);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            tick.tick().await; // first tick is immediate; the initial load happens on Ready
            loop {
                tick.tick().await;
                if tx.send(Input::RefreshTimer).is_err() {
                    return;
                }
            }
        });
        while let Some(input) = rx.recv().await {
            match input {
                Input::Announce => self.announce().await,
                Input::Discovery(p) => self.remove_stale_components(&p).await,
                Input::Command(c) => self.command(c),
                Input::Bridge(ev) => self.bridge(ev).await,
                Input::Library { playlists, albums } => self.library(playlists, albums),
                Input::Owner(id) => self.owner_changed(id),
                Input::Failed(e) => {
                    warn!("{e}");
                    self.error = Some(e);
                }
                Input::RefreshTimer => self.refresh_library(),
            }
            self.publish_state().await;
        }
    }

    fn is_playing(&self) -> bool {
        matches!(
            self.state.playback.as_str(),
            "playing" | "loading" | "waiting" | "stalled" | "seeking"
        )
    }

    fn status(&self) -> &'static str {
        if !self.connected {
            return "offline";
        }
        if !self.state.ready {
            return "loading";
        }
        if !self.state.authorized {
            return "signed_out";
        }
        match self.state.playback.as_str() {
            "playing" => "playing",
            "paused" => "paused",
            "loading" | "waiting" | "stalled" | "seeking" => "loading",
            _ if self.error.is_some() => "error",
            _ => "idle",
        }
    }

    /// Run a page command in the background; failures come back as `Input::Failed`.
    fn page(&self, method: &'static str, args: Vec<Value>) {
        let (player, tx) = (self.player.clone(), self.inputs.clone());
        tokio::spawn(async move {
            if let Err(e) = player.call(method, &args).await {
                let _ = tx.send(Input::Failed(format!("{method} failed: {e:#}")));
            }
        });
    }

    fn play(&mut self, item: &Item) {
        info!(kind = %item.kind, id = %item.id, name = %item.name, "play");
        self.error = None;
        self.source = Some(Source {
            kind: item.kind.clone(),
            id: item.id.clone(),
            name: item.name.clone(),
        });
        self.page("play", vec![json!(item.kind), json!(item.id)]);
    }

    fn command(&mut self, cmd: Command) {
        info!(?cmd, "command");
        match cmd {
            Command::Power(true) => {
                if self.state.track.is_some() && !self.is_playing() {
                    self.page("resume", vec![]);
                } else if self.is_playing() {
                    // already on
                } else if let Some(s) = self.source.clone() {
                    self.play(&Item {
                        kind: s.kind,
                        id: s.id,
                        name: s.name,
                        artist: None,
                        cover: None,
                        sort: None,
                    });
                } else if let Some(first) = self.playlists.first().cloned() {
                    self.play(&first);
                } else {
                    warn!("power on, but nothing to play yet");
                }
            }
            Command::Power(false) => self.page("pause", vec![]),
            Command::Playlist(label) => self.pick(&label, true),
            Command::Album(label) => self.pick(&label, false),
            Command::Play { kind, id, name } => {
                let name = name
                    .or_else(|| {
                        self.playlists
                            .iter()
                            .chain(&self.albums)
                            .find(|i| i.id == id)
                            .map(|i| i.name.clone())
                    })
                    .unwrap_or_else(|| id.clone());
                self.play(&Item {
                    kind,
                    id,
                    name,
                    artist: None,
                    cover: None,
                    sort: None,
                });
            }
            Command::Search(term) => {
                self.search = term.clone();
                if term.is_empty() {
                    return;
                }
                let (player, tx) = (self.player.clone(), self.inputs.clone());
                tokio::spawn(async move {
                    let input = match player.search(&term).await {
                        Ok(Some(it)) => Input::Command(Command::Play {
                            kind: it.kind,
                            id: it.id,
                            name: Some(match it.artist {
                                Some(a) => format!("{} – {a}", it.name),
                                None => it.name,
                            }),
                        }),
                        Ok(None) => Input::Failed(format!("nothing found for {term:?}")),
                        Err(e) => Input::Failed(format!("search failed: {e:#}")),
                    };
                    let _ = tx.send(input);
                });
            }
            Command::Next => self.page("next", vec![]),
            Command::Prev => self.page("prev", vec![]),
            Command::Refresh => self.refresh_library(),
            Command::Shuffle(on) => self.page("shuffle", vec![json!(on)]),
            Command::Repeat(mode) => self.page("repeat", vec![json!(mode)]),
            Command::Volume(v) => self.page("volume", vec![json!(v as f64 / 100.0)]),
        }
    }

    fn pick(&mut self, label: &str, playlist: bool) {
        if label == NONE {
            return;
        }
        let opts = if playlist {
            &self.playlist_opts
        } else {
            &self.album_opts
        };
        match opts.iter().find(|(l, _)| l == label) {
            Some((_, item)) => {
                let item = item.clone();
                self.play(&item);
            }
            None => warn!("unknown option {label:?}"),
        }
    }

    async fn bridge(&mut self, ev: BridgeEvent) {
        match ev {
            BridgeEvent::Connected => self.connected = true,
            BridgeEvent::Disconnected => {
                self.connected = false;
                self.library_loaded_for_session = false;
                self.state = PlayerState::default();
            }
            BridgeEvent::Ready(st) => {
                info!(authorized = st.authorized, storefront = ?st.storefront, "MusicKit ready");
                self.connected = true;
                self.set_state(st);
                let v = self.cfg.library.initial_volume.min(100) as f64 / 100.0;
                self.page("volume", vec![json!(v)]);
            }
            BridgeEvent::State(st) => self.set_state(st),
            BridgeEvent::Notice(n) => warn!("player: {n}"),
            BridgeEvent::Error(e) => {
                warn!("playback error: {e}");
                self.error = Some(e);
            }
        }
    }

    fn set_state(&mut self, st: PlayerState) {
        let was_playing = self.is_playing();
        if st.authorized && !self.state.authorized && self.state.ready {
            info!("signed in");
        }
        self.state = st;
        self.state_at = iso_now();
        if self.state.authorized && !self.library_loaded_for_session {
            self.library_loaded_for_session = true;
            self.refresh_library();
        }
        if self.state.playback == "playing" {
            self.error = None;
        }
        if self.is_playing() && !was_playing {
            self.claim_audio();
        }
    }

    fn refresh_library(&mut self) {
        if !self.state.authorized {
            return;
        }
        let (player, tx) = (self.player.clone(), self.inputs.clone());
        let limit = self.cfg.library.albums_limit;
        tokio::spawn(async move {
            let playlists = player.playlists(1000).await;
            let albums = player.albums(limit).await;
            let _ = tx.send(Input::Library { playlists, albums });
        });
    }

    fn library(&mut self, playlists: anyhow::Result<Vec<Item>>, albums: anyhow::Result<Vec<Item>>) {
        match playlists {
            Ok(p) => {
                info!("{} library playlists", p.len());
                self.playlist_opts = labelled(&p, |i| i.name.clone());
                self.playlists = p;
            }
            Err(e) => warn!("loading playlists: {e:#}"),
        }
        match albums {
            Ok(a) => {
                info!("{} library albums", a.len());
                let n = self.cfg.library.albums_select_limit;
                self.album_opts = labelled(&a[..a.len().min(n)], |i| match &i.artist {
                    Some(artist) => format!("{} – {artist}", i.name),
                    None => i.name.clone(),
                });
                // The dropdown keeps the newest; the cover wall is Artist/Year.
                let mut a = a;
                a.sort_by(|x, y| x.sort.cmp(&y.sort));
                self.albums = a;
            }
            Err(e) => warn!("loading albums: {e:#}"),
        }
    }

    /// Tell the other audio apps that we are playing now.
    fn claim_audio(&mut self) {
        let topic = self.cfg.mqtt.audio_owner_topic.clone();
        let me = self.cfg.mqtt.device_id.clone();
        if topic.is_empty() || self.owner == me {
            return;
        }
        self.owner = me.clone();
        let client = self.client.clone();
        tokio::spawn(async move {
            let _ = client.publish(topic, QoS::AtLeastOnce, true, me).await;
        });
    }

    fn owner_changed(&mut self, id: String) {
        let me = &self.cfg.mqtt.device_id;
        if id != *me && self.is_playing() {
            info!(owner = %id, "another player took over; pausing");
            self.page("pause", vec![]);
        }
        self.owner = id;
    }

    async fn remove_stale_components(&mut self, retained: &[u8]) {
        let current: HashSet<String> =
            ha::discovery_payload(&self.cfg.mqtt, &self.topics, &[], &[], &[])["cmps"]
                .as_object()
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default();
        let stale: Vec<(String, String)> = ha::discovery_components(retained)
            .into_iter()
            .filter(|(k, _)| !current.contains(k))
            .collect();
        if !stale.is_empty() {
            info!(?stale, "removing stale Home Assistant entities");
            self.publish_discovery(&stale).await;
        }
    }

    async fn publish(&self, topic: &str, payload: impl Into<Vec<u8>>) {
        let payload: Vec<u8> = payload.into();
        {
            let mut last = self.published.lock().unwrap();
            if last.get(topic) == Some(&payload) {
                return;
            }
            last.insert(topic.to_string(), payload.clone());
        }
        if let Err(e) = self
            .client
            .publish(topic, QoS::AtLeastOnce, true, payload)
            .await
        {
            warn!("mqtt publish to {topic} failed: {e}");
        }
    }

    fn option_lists(&self) -> (Vec<String>, Vec<String>) {
        let with_none = |opts: &[(String, Item)]| {
            std::iter::once(NONE.to_string())
                .chain(opts.iter().map(|(l, _)| l.clone()))
                .collect::<Vec<_>>()
        };
        (with_none(&self.playlist_opts), with_none(&self.album_opts))
    }

    async fn publish_discovery(&mut self, removed: &[(String, String)]) {
        let (p, a) = self.option_lists();
        let payload = ha::discovery_payload(&self.cfg.mqtt, &self.topics, &p, &a, removed);
        self.published_opts = (p, a);
        self.publish(&self.topics.discovery, payload.to_string())
            .await;
    }

    async fn announce(&mut self) {
        info!("announcing to Home Assistant");
        self.published.lock().unwrap().clear();
        let mut subs = vec![
            self.topics.cmd_wildcard(),
            self.topics.ha_status.clone(),
            self.topics.discovery.clone(),
        ];
        if !self.cfg.mqtt.audio_owner_topic.is_empty() {
            subs.push(self.cfg.mqtt.audio_owner_topic.clone());
        }
        for topic in subs {
            if let Err(e) = self.client.subscribe(&topic, QoS::AtLeastOnce).await {
                warn!("subscribe {topic}: {e}");
            }
        }
        self.publish_discovery(&[]).await;
        self.publish(&self.topics.availability(), "online").await;
    }

    async fn publish_state(&mut self) {
        if self.option_lists() != self.published_opts {
            self.publish_discovery(&[]).await;
        }
        let t = self.topics.clone();
        let st = &self.state;
        let track = st.track.as_ref();
        let on = if self.is_playing() { "ON" } else { "OFF" };
        self.publish(&t.state("power"), on).await;
        self.publish(&t.state("status"), self.status()).await;
        self.publish(&t.state("shuffle"), if st.shuffle { "ON" } else { "OFF" })
            .await;
        let repeat = if st.repeat.is_empty() {
            "off"
        } else {
            st.repeat.as_str()
        };
        self.publish(&t.state("repeat"), repeat).await;
        if let Some(v) = st.volume {
            self.publish(&t.state("volume"), ((v * 100.0).round() as u8).to_string())
                .await;
        }
        self.publish(&t.state("search"), self.search.clone()).await;

        // Select states: the queued source if it is one of the options, else the placeholder.
        let src = self.source.as_ref();
        let sel = |opts: &[(String, Item)]| {
            src.and_then(|s| opts.iter().find(|(_, i)| i.id == s.id))
                .map(|(l, _)| l.clone())
                .unwrap_or_else(|| NONE.to_string())
        };
        self.publish(&t.state("playlist"), sel(&self.playlist_opts))
            .await;
        self.publish(&t.state("album"), sel(&self.album_opts)).await;

        let title = track.and_then(|tr| tr.name.clone()).unwrap_or_default();
        self.publish(&t.state("now_playing"), truncate(&title))
            .await;
        if let Some(art) = track.and_then(|tr| tr.artwork.clone()) {
            self.publish(&t.state("artwork"), art).await;
        }
        let attrs = json!({
            "artist": track.and_then(|tr| tr.artist.as_ref()),
            "album": track.and_then(|tr| tr.album.as_ref()),
            "duration": track.map(|tr| tr.duration),
            "position": st.position,
            "position_updated_at": self.state_at,
            "artwork": track.and_then(|tr| tr.artwork.as_ref()),
            "playback_state": st.playback,
            "volume_level": st.volume,
            "shuffle": st.shuffle,
            "repeat": repeat,
            "source": src.map(|s| &s.name),
            "source_kind": src.map(|s| &s.kind),
            "source_id": src.map(|s| &s.id),
            "storefront": st.storefront,
            "signed_in": st.authorized,
            "error": self.error,
        });
        self.publish(&t.state("attributes"), attrs.to_string())
            .await;

        self.publish(&t.state("playlists"), self.playlists.len().to_string())
            .await;
        self.publish(
            &t.state("playlists_items"),
            wall_attrs("playlist", &self.playlists).to_string(),
        )
        .await;
        self.publish(&t.state("albums"), self.albums.len().to_string())
            .await;
        self.publish(
            &t.state("albums_items"),
            wall_attrs("album", &self.albums).to_string(),
        )
        .await;
    }
}

/// Cover URL template for the wall: rows carry only the part in place of `{}`.
const COVER_PREFIX: &str = "https://is1-ssl.mzstatic.com/image/thumb/";
const COVER_SUFFIX: &str = "/300x300bb.jpg";

/// Attributes of the Playlists/Albums sensors, kept compact because HA sends them to
/// every dashboard on load: `{"kind", "cover": template, "items": [[id, name, artist,
/// cover], …]}`. `artist` and `cover` are "" when missing; a cover that doesn't fit the
/// template is a full URL.
fn wall_attrs(kind: &str, items: &[Item]) -> serde_json::Value {
    let rows: Vec<_> = items
        .iter()
        .map(|i| {
            let cover = i.cover.as_deref().unwrap_or("");
            let cover = cover
                .strip_prefix(COVER_PREFIX)
                .and_then(|c| c.strip_suffix(COVER_SUFFIX))
                .unwrap_or(cover);
            json!([i.id, i.name, i.artist.as_deref().unwrap_or(""), cover])
        })
        .collect();
    json!({ "kind": kind, "cover": format!("{COVER_PREFIX}{{}}{COVER_SUFFIX}"), "items": rows })
}

/// Unique labels for a select.
fn labelled(items: &[Item], label: impl Fn(&Item) -> String) -> Vec<(String, Item)> {
    let mut seen = HashSet::new();
    items
        .iter()
        .map(|i| {
            let base: String = label(i).chars().take(120).collect();
            let mut l = base.clone();
            let mut n = 2;
            while l == NONE || !seen.insert(l.clone()) {
                l = format!("{base} ({n})");
                n += 1;
            }
            (l, i.clone())
        })
        .collect()
}

fn truncate(s: &str) -> String {
    if s.chars().count() <= 255 {
        return s.to_string();
    }
    let mut t: String = s.chars().take(254).collect();
    t.push('…');
    t
}

/// Current UTC time as ISO 8601 (for HA's media_position_updated_at).
fn iso_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    iso(secs)
}

fn iso(secs: i64) -> String {
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    // Howard Hinnant's civil_from_days.
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}+00:00",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_dates() {
        assert_eq!(iso(0), "1970-01-01T00:00:00+00:00");
        assert_eq!(iso(1_795_550_400), "2026-11-24T20:00:00+00:00");
        assert_eq!(iso(951_782_400), "2000-02-29T00:00:00+00:00");
    }

    #[test]
    fn labels_are_unique() {
        let it = |n: &str| Item {
            kind: "album".into(),
            id: n.into(),
            name: n.into(),
            artist: None,
            cover: None,
            sort: None,
        };
        let l: Vec<String> = labelled(&[it("A"), it("A"), it("—")], |i| i.name.clone())
            .into_iter()
            .map(|(l, _)| l)
            .collect();
        assert_eq!(l, ["A", "A (2)", "— (2)"]);
    }

    #[test]
    fn wall_rows_are_compact() {
        let it = |id: &str, artist: Option<&str>, cover: Option<&str>| Item {
            kind: "album".into(),
            id: id.into(),
            name: "N".into(),
            artist: artist.map(Into::into),
            cover: cover.map(Into::into),
            sort: None,
        };
        let v = wall_attrs(
            "album",
            &[
                it(
                    "l.a",
                    Some("X"),
                    Some(&format!("{COVER_PREFIX}Music/1/a.jpg{COVER_SUFFIX}")),
                ),
                it("l.b", None, Some("https://example.com/b.jpg")),
                it("l.c", None, None),
            ],
        );
        assert_eq!(v["kind"], "album");
        assert_eq!(
            v["cover"],
            "https://is1-ssl.mzstatic.com/image/thumb/{}/300x300bb.jpg"
        );
        assert_eq!(
            v["items"],
            json!([
                ["l.a", "N", "X", "Music/1/a.jpg"],
                ["l.b", "N", "", "https://example.com/b.jpg"],
                ["l.c", "N", "", ""],
            ])
        );
    }
}
