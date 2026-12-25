#!/usr/bin/env bash
# Build apple-music-mqtt and (re)install it as a systemd user service.
#
#   ./install.sh                                       first install, or update after `git pull`
#   MQTT_HOST=broker.lan STOREFRONT=de ./install.sh    settings for a *new* config
#
# Installs:
#   ~/.local/bin/apple-music-mqtt                        (always replaced)
#   ~/.config/systemd/user/apple-music-mqtt.service      (always replaced, from deploy/)
#   ~/.config/apple-music-mqtt/config.toml               (created once, never overwritten)
set -euo pipefail

cd "$(dirname "$0")"
MQTT_HOST="${MQTT_HOST:-localhost}"
STOREFRONT="${STOREFRONT:-us}"
BIN="$HOME/.local/bin/apple-music-mqtt"
UNIT_DIR="$HOME/.config/systemd/user"
CONF_DIR="$HOME/.config/apple-music-mqtt"
CONF="$CONF_DIR/config.toml"

die() { echo "!! $*" >&2; exit 1; }

[[ $EUID -ne 0 ]] || die "Run this as your normal user, not root: it installs a user service."
[[ "$MQTT_HOST" =~ ^[A-Za-z0-9._:-]+$ ]] || die "MQTT_HOST is not a host name: $MQTT_HOST"
[[ "$STOREFRONT" =~ ^[a-z]{2}$ ]] || die "STOREFRONT is a two-letter country code, e.g. us"
command -v cargo >/dev/null || die "cargo not found. Install Rust 1.88 or newer: https://rustup.rs"
systemctl --user show-environment >/dev/null 2>&1 || die "No systemd user session (systemctl --user)."
if ! command -v google-chrome-stable >/dev/null && ! command -v google-chrome >/dev/null \
    && [[ ! -x /opt/google/chrome/google-chrome ]]; then
    echo "!! Google Chrome not found. Install it, or set [chrome] binary in $CONF." >&2
fi

echo "==> Building release binary"
cargo build --release --locked

echo "==> Installing $BIN"
install -Dm755 target/release/apple-music-mqtt "$BIN"

echo "==> Installing $UNIT_DIR/apple-music-mqtt.service"
install -Dm644 deploy/apple-music-mqtt.service "$UNIT_DIR/apple-music-mqtt.service"

if [[ -e "$CONF" ]]; then
    echo "==> Keeping existing $CONF"
else
    echo "==> Creating $CONF (broker: $MQTT_HOST, storefront: $STOREFRONT)"
    mkdir -p "$CONF_DIR"
    # Only readable by you: it may hold the MQTT password.
    install -m600 /dev/null "$CONF"
    sed -e "s/^host = \"localhost\"/host = \"$MQTT_HOST\"/" \
        -e "s/^storefront = \"us\"/storefront = \"$STOREFRONT\"/" config.example.toml > "$CONF"
fi

echo "==> (Re)starting service"
systemctl --user daemon-reload
systemctl --user enable apple-music-mqtt.service >/dev/null
systemctl --user restart apple-music-mqtt.service
sleep 3
systemctl --user --no-pager --lines=8 status apple-music-mqtt.service || true

cat <<MSG

Done. If you haven't signed in to Apple Music yet (status "signed_out"), do it once:
  systemctl --user stop apple-music-mqtt
  $BIN login          # visible Chrome window; close it when done
  systemctl --user start apple-music-mqtt

Useful commands:
  journalctl --user -u apple-music-mqtt -f     follow logs
  systemctl --user restart apple-music-mqtt    after editing $CONF
  git pull && ./install.sh                     update
Home Assistant card: copy card/apple-music-wall-card.js to /config/www/ (see README).
MSG
