mod cdp;
mod chrome;
mod config;
mod controller;
mod ha;
mod priority;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use clap::{Parser, Subcommand};
use rumqttc::{AsyncClient, Event, LastWill, MqttOptions, Packet, QoS};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::config::Config;
use crate::controller::{Controller, Input};
use crate::ha::Topics;

#[derive(Parser)]
#[command(
    version,
    about = "Apple Music (music.apple.com in headless Chrome) for Home Assistant over MQTT"
)]
struct Cli {
    /// TOML config file [default: ~/.config/apple-music-mqtt/config.toml if it exists,
    /// else built-in defaults]
    #[arg(short, long, env = "APPLE_MUSIC_MQTT_CONFIG", global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the service (default).
    Run,
    /// Open a visible Chrome window on the service's profile to sign in to Apple Music.
    Login,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "apple_music_mqtt=info".into()),
        )
        .init();
    let cli = Cli::parse();
    let cfg = Config::load(cli.config.or_else(Config::default_path).as_deref())?;
    match cli.cmd.unwrap_or(Cmd::Run) {
        Cmd::Run => run(cfg).await,
        Cmd::Login => chrome::login(&cfg.chrome).await,
    }
}

async fn run(cfg: Config) -> Result<()> {
    let topics = Topics::new(&cfg.mqtt);
    let availability = topics.availability();
    let owner_topic = cfg.mqtt.audio_owner_topic.clone();
    let (tx, rx) = mpsc::unbounded_channel::<Input>();

    let (bridge_tx, mut bridge_rx) = mpsc::unbounded_channel();
    let player = chrome::spawn(cfg.chrome.clone(), bridge_tx);
    let fwd = tx.clone();
    tokio::spawn(async move {
        while let Some(ev) = bridge_rx.recv().await {
            let _ = fwd.send(Input::Bridge(ev));
        }
    });

    let m = &cfg.mqtt;
    let mut opts = MqttOptions::new(&m.client_id, &m.host, m.port);
    opts.set_keep_alive(Duration::from_secs(30));
    // Library lists for the cover wall can be a few hundred kB.
    opts.set_max_packet_size(4 * 1024 * 1024, 4 * 1024 * 1024);
    opts.set_last_will(LastWill::new(
        &availability,
        "offline",
        QoS::AtLeastOnce,
        true,
    ));
    if let Some(user) = &m.username {
        opts.set_credentials(user, m.password.clone().unwrap_or_default());
    }
    let (client, mut eventloop) = AsyncClient::new(opts, 100);
    info!(host = %m.host, port = m.port, base = %topics.base, "connecting to MQTT");

    let net_tx = tx.clone();
    tokio::spawn(async move {
        loop {
            match eventloop.poll().await {
                Ok(Event::Incoming(Packet::ConnAck(_))) => {
                    info!("MQTT connected");
                    let _ = net_tx.send(Input::Announce);
                }
                Ok(Event::Incoming(Packet::Publish(p))) => {
                    if p.topic == topics.discovery {
                        let _ = net_tx.send(Input::Discovery(p.payload.to_vec()));
                    } else if p.topic == topics.ha_status {
                        if p.payload.as_ref() == b"online" {
                            let _ = net_tx.send(Input::Announce);
                        }
                    } else if !owner_topic.is_empty() && p.topic == owner_topic {
                        let id = String::from_utf8_lossy(&p.payload).trim().to_string();
                        let _ = net_tx.send(Input::Owner(id));
                    } else if let Some(cmd) = ha::parse_command(&topics, &p.topic, &p.payload) {
                        let _ = net_tx.send(Input::Command(cmd));
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    warn!("MQTT connection error: {e}; retrying in 5s");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
        }
    });

    let controller = Controller::new(cfg, client.clone(), player.clone(), tx);
    let mut task = tokio::spawn(controller.run(rx));
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => info!("shutting down"),
        _ = term.recv() => info!("shutting down (SIGTERM)"),
        _ = &mut task => warn!("controller stopped"),
    }
    // With the broker down the request queue can be full; never let that keep us from
    // closing Chrome cleanly.
    let patience = Duration::from_secs(2);
    let offline = client.publish(&availability, QoS::AtLeastOnce, true, "offline");
    let _ = tokio::time::timeout(patience, offline).await;
    player.shutdown().await;
    let _ = tokio::time::timeout(patience, client.disconnect()).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    Ok(())
}
