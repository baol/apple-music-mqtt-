//! Runs Google Chrome on music.apple.com and keeps a DevTools connection to it.
//!
//! The supervisor (re)starts Chrome when needed, injects `bridge.js`, and forwards what the
//! page reports. Commands go through [`Player`], which calls `window.__amm.*` in the page.

use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::process::{Child, Command};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, info, warn};

use crate::cdp::Cdp;
use crate::config::ChromeConfig;

const BRIDGE: &str = include_str!("bridge.js");
const BINDING: &str = "__ammEvent";
const MIN_BACKOFF: Duration = Duration::from_secs(2);

/// What the page reports.
#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
pub struct PlayerState {
    pub ready: bool,
    pub authorized: bool,
    pub storefront: Option<String>,
    pub playback: String,
    pub position: u64,
    pub volume: Option<f64>,
    pub shuffle: bool,
    pub repeat: String,
    pub track: Option<Track>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Track {
    pub id: Option<String>,
    pub name: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub duration: u64,
    pub artwork: Option<String>,
    pub container: Option<Container>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Container {
    pub id: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub name: Option<String>,
}

/// A playlist, album, song or station.
#[derive(Debug, Clone, Deserialize, serde::Serialize, PartialEq)]
pub struct Item {
    pub kind: String,
    pub id: String,
    pub name: String,
    pub artist: Option<String>,
    pub cover: Option<String>,
    /// Albums only: Artist/Year sort key for the cover wall.
    #[serde(default, skip_serializing)]
    pub sort: Option<String>,
}

#[derive(Debug)]
pub enum BridgeEvent {
    /// DevTools connected and bridge injected (MusicKit may not be ready yet).
    Connected,
    /// MusicKit found on the page.
    Ready(PlayerState),
    State(PlayerState),
    Error(String),
    /// Worth logging, not an error.
    Notice(String),
    /// Chrome or the page went away; the supervisor is restarting it.
    Disconnected,
}

#[derive(Clone)]
pub struct Player {
    cdp: Arc<Mutex<Option<Cdp>>>,
    cfg: ChromeConfig,
    /// Set on shutdown: the supervisor must not kill or relaunch Chrome any more.
    stopping: Arc<AtomicBool>,
}

impl Player {
    /// Call `window.__amm.<method>(...args)` in the page.
    pub async fn call(&self, method: &str, args: &[Value]) -> Result<Value> {
        let cdp = self.cdp.lock().unwrap().clone();
        let Some(cdp) = cdp else {
            bail!("Chrome is not connected")
        };
        let args: Vec<String> = args.iter().map(Value::to_string).collect();
        cdp.eval(&format!(
            "(async () => {{ if (!window.__amm) throw new Error('bridge not loaded'); \
             return await window.__amm.{method}({}); }})()",
            args.join(", ")
        ))
        .await
    }

    pub async fn playlists(&self, limit: usize) -> Result<Vec<Item>> {
        Ok(serde_json::from_value(
            self.call("playlists", &[json!(limit)]).await?,
        )?)
    }

    pub async fn albums(&self, limit: usize) -> Result<Vec<Item>> {
        Ok(serde_json::from_value(
            self.call("albums", &[json!(limit)]).await?,
        )?)
    }

    pub async fn search(&self, term: &str) -> Result<Option<Item>> {
        Ok(serde_json::from_value(
            self.call("search", &[json!(term)]).await?,
        )?)
    }

    /// Close Chrome cleanly so the profile (and the sign-in) is flushed to disk.
    pub async fn shutdown(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        let port = self.cfg.debug_port;
        let ws = tokio::task::spawn_blocking(move || browser_ws(port)).await;
        if let Ok(Ok(ws)) = ws
            && let Ok((cdp, _)) = Cdp::connect(&ws).await
        {
            let _ =
                tokio::time::timeout(Duration::from_secs(5), cdp.call("Browser.close", json!({})))
                    .await;
        }
        // Chrome removes its profile lock as the last step of a clean exit; wait for it so
        // systemd (KillMode=mixed) doesn't SIGKILL it halfway through flushing the profile.
        let lock = self.cfg.profile.join("SingletonLock");
        for _ in 0..80 {
            if std::fs::symlink_metadata(&lock).is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        warn!("Chrome did not exit within 8 s");
    }
}

/// Start the supervisor. Returns the command handle; events go to `events`.
pub fn spawn(cfg: ChromeConfig, events: UnboundedSender<BridgeEvent>) -> Player {
    let player = Player {
        cdp: Arc::default(),
        cfg: cfg.clone(),
        stopping: Arc::default(),
    };
    let shared = player.cdp.clone();
    let stopping = player.stopping.clone();
    tokio::spawn(crate::priority::guard(cfg.profile.clone()));
    tokio::spawn(async move {
        let mut child: Option<Child> = None;
        let mut backoff = MIN_BACKOFF;
        loop {
            let started = Instant::now();
            let Err(e) = session(&cfg, &mut child, &shared, &events).await;
            if stopping.load(Ordering::SeqCst) {
                // `child` has kill_on_drop: hold it until Chrome has exited by itself.
                if let Some(c) = child.as_mut() {
                    let _ = c.wait().await;
                }
                return;
            }
            warn!("chrome: {e:#}");
            if started.elapsed() > Duration::from_secs(120) {
                backoff = MIN_BACKOFF; // it had been working
            }
            *shared.lock().unwrap() = None;
            if events.send(BridgeEvent::Disconnected).is_err() {
                return;
            }
            if let Some(c) = child.as_mut()
                && let Ok(Some(status)) = c.try_wait()
            {
                warn!("chrome exited: {status}");
                child = None;
            }
            tokio::time::sleep(backoff).await;
            if stopping.load(Ordering::SeqCst) {
                if let Some(c) = child.as_mut() {
                    let _ = c.wait().await;
                }
                return;
            }
            backoff = (backoff * 2).min(Duration::from_secs(60));
        }
    });
    player
}

/// One connected period: ensure Chrome runs, connect, inject, forward events until it
/// drops (so it only ever returns an error).
async fn session(
    cfg: &ChromeConfig,
    child: &mut Option<Child>,
    shared: &Arc<Mutex<Option<Cdp>>>,
    events: &UnboundedSender<BridgeEvent>,
) -> Result<Infallible> {
    let port = cfg.debug_port;
    if !reachable(port).await {
        if child.is_some() {
            // Ours, but DevTools is gone: replace it.
            if let Some(mut c) = child.take() {
                let _ = c.kill().await;
            }
        }
        let c = child.insert(launch(cfg)?);
        let mut up = false;
        for _ in 0..60 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if reachable(port).await {
                up = true;
                break;
            }
            if let Ok(Some(status)) = c.try_wait() {
                bail!(
                    "Chrome exited at startup ({status}); is another Chrome using {}? \
                     Run with RUST_LOG=apple_music_mqtt=debug to see its output",
                    cfg.profile.display()
                );
            }
        }
        if !up {
            bail!("DevTools did not come up on 127.0.0.1:{port}");
        }
    } else if child.is_none() {
        info!("reusing the Chrome already listening on 127.0.0.1:{port}");
    }

    let url = start_url(cfg);
    let ws = tokio::task::spawn_blocking(move || page_ws(port, &url)).await??;
    let (cdp, mut rx) = Cdp::connect(&ws).await?;
    cdp.call("Runtime.enable", json!({})).await?;
    cdp.call("Page.enable", json!({})).await?;
    cdp.call("Runtime.addBinding", json!({ "name": BINDING }))
        .await?;
    cdp.call(
        "Page.addScriptToEvaluateOnNewDocument",
        json!({ "source": BRIDGE }),
    )
    .await?;
    cdp.eval(BRIDGE).await?;
    *shared.lock().unwrap() = Some(cdp.clone());
    info!("connected to music.apple.com");
    let _ = events.send(BridgeEvent::Connected);

    // Reload once if MusicKit never shows up (e.g. the page stalled while loading).
    let mut ready = false;
    let watchdog = tokio::time::sleep(Duration::from_secs(90));
    tokio::pin!(watchdog);
    loop {
        tokio::select! {
            ev = rx.recv() => {
                let Some(ev) = ev else { bail!("DevTools connection closed") };
                match ev.method.as_str() {
                    "Runtime.bindingCalled" if ev.params["name"] == BINDING => {
                        let payload = ev.params["payload"].as_str().unwrap_or("{}");
                        match parse_event(payload) {
                            Some(e) => {
                                if let BridgeEvent::Ready(s) | BridgeEvent::State(s) = &e {
                                    ready |= s.ready;
                                }
                                let _ = events.send(e);
                            }
                            None => debug!("unparsed bridge event {payload}"),
                        }
                    }
                    "Inspector.detached" | "Inspector.targetCrashed" => {
                        bail!("page {}", ev.method)
                    }
                    _ => {}
                }
            }
            _ = &mut watchdog, if !ready => {
                warn!("MusicKit not ready after 90 s; reloading the page");
                cdp.call("Page.reload", json!({ "ignoreCache": true })).await?;
                watchdog.as_mut().reset(tokio::time::Instant::now() + Duration::from_secs(90));
            }
        }
    }
}

fn parse_event(payload: &str) -> Option<BridgeEvent> {
    let v: Value = serde_json::from_str(payload).ok()?;
    let state = || serde_json::from_value::<PlayerState>(v.clone()).ok();
    Some(match v["type"].as_str()? {
        "ready" => BridgeEvent::Ready(state()?),
        "state" => BridgeEvent::State(state()?),
        "notice" => BridgeEvent::Notice(v["message"].as_str().unwrap_or("").to_string()),
        "error" => BridgeEvent::Error(v["message"].as_str().unwrap_or("error").to_string()),
        _ => return None,
    })
}

pub fn start_url(cfg: &ChromeConfig) -> String {
    format!("https://music.apple.com/{}/home", cfg.storefront)
}

fn base_args(cfg: &ChromeConfig) -> Vec<String> {
    let mut args = vec![
        format!("--user-data-dir={}", cfg.profile.display()),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        "--autoplay-policy=no-user-gesture-required".into(),
        "--disable-background-media-suspend".into(),
        "--disable-background-timer-throttling".into(),
        "--disable-renderer-backgrounding".into(),
        "--disable-backgrounding-occluded-windows".into(),
    ];
    args.extend(cfg.extra_args.iter().cloned());
    args
}

fn launch(cfg: &ChromeConfig) -> Result<Child> {
    create_profile_dir(&cfg.profile)?;
    let binary = find_chrome(cfg)?;
    let mut args = base_args(cfg);
    args.push(format!("--remote-debugging-port={}", cfg.debug_port));
    if cfg.headless {
        args.push("--headless=new".into());
        // Headless announces itself as "HeadlessChrome"; present as normal Chrome.
        args.push(format!(
            "--user-agent=Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 \
             (KHTML, like Gecko) Chrome/{}.0.0.0 Safari/537.36",
            chrome_major(&binary).unwrap_or(140)
        ));
    }
    args.push(start_url(cfg));
    info!(binary = %binary.display(), headless = cfg.headless, "starting Chrome");
    // Chrome is chatty on stderr; show it only when debugging.
    let stderr = if tracing::enabled!(tracing::Level::DEBUG) {
        std::process::Stdio::inherit()
    } else {
        std::process::Stdio::null()
    };
    Command::new(&binary)
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(stderr)
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("starting {}", binary.display()))
}

/// Only accessible by the user: the profile holds the Apple session.
fn create_profile_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))
}

/// The configured binary, or the first Google Chrome found on PATH or in /opt.
fn find_chrome(cfg: &ChromeConfig) -> Result<PathBuf> {
    if !cfg.binary.as_os_str().is_empty() {
        return Ok(cfg.binary.clone());
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    ["google-chrome-stable", "google-chrome"]
        .iter()
        .flat_map(|name| std::env::split_paths(&path).map(move |dir| dir.join(name)))
        .chain([PathBuf::from("/opt/google/chrome/google-chrome")])
        .find(|p| p.is_file())
        .context("Google Chrome not found; install it or set [chrome] binary in the config")
}

fn chrome_major(binary: &Path) -> Option<u32> {
    let out = std::process::Command::new(binary)
        .arg("--version")
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .split(|c: char| !c.is_ascii_digit())
        .find(|s| !s.is_empty())?
        .parse()
        .ok()
}

/// Visible Chrome on the same profile, to sign in. Blocks until the window is closed.
pub async fn login(cfg: &ChromeConfig) -> Result<()> {
    if reachable(cfg.debug_port).await {
        bail!(
            "Chrome is already running on this profile (port {}); stop the service first:\n  \
             systemctl --user stop apple-music-mqtt",
            cfg.debug_port
        );
    }
    let binary = find_chrome(cfg)?;
    create_profile_dir(&cfg.profile)?;
    let mut args = base_args(cfg);
    args.push(format!("--app={}", start_url(cfg)));
    println!("Sign in to Apple Music in the window that opens, then close it.");
    let status = Command::new(&binary).args(&args).status().await?;
    println!(
        "Chrome exited ({status}). Start the service again:\n  systemctl --user start apple-music-mqtt"
    );
    Ok(())
}

async fn reachable(port: u16) -> bool {
    tokio::task::spawn_blocking(move || browser_ws(port).is_ok())
        .await
        .unwrap_or(false)
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(5)))
        .build()
        .into()
}

fn browser_ws(port: u16) -> Result<String> {
    let v: Value = agent()
        .get(format!("http://127.0.0.1:{port}/json/version"))
        .call()?
        .body_mut()
        .read_json()?;
    v["webSocketDebuggerUrl"]
        .as_str()
        .map(String::from)
        .context("no browser websocket")
}

/// The music.apple.com tab's websocket, opening one if there is none.
fn page_ws(port: u16, url: &str) -> Result<String> {
    let a = agent();
    let targets: Vec<Value> = a
        .get(format!("http://127.0.0.1:{port}/json/list"))
        .call()?
        .body_mut()
        .read_json()?;
    let found = targets.iter().find(|t| {
        t["type"] == "page"
            && t["url"]
                .as_str()
                .is_some_and(|u| u.contains("music.apple.com"))
    });
    let target = match found {
        Some(t) => t.clone(),
        None => a
            .put(format!("http://127.0.0.1:{port}/json/new?{url}"))
            .send_empty()?
            .body_mut()
            .read_json()?,
    };
    target["webSocketDebuggerUrl"]
        .as_str()
        .map(String::from)
        .context("target has no websocket")
}
