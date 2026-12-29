# apple-music-mqtt

Play Apple Music on a Linux box and control it from Home Assistant over MQTT. It needs
only an Apple Music subscription: no Apple Developer account, no MusicKit key.

It runs **music.apple.com in headless Google Chrome** with its own profile, signed in once
with your Apple account, and drives Apple's web player over the Chrome DevTools Protocol.
Home Assistant gets an *Apple Music* device:

- dropdowns for your playlists and recent albums
- a **cover wall card** for all your albums and playlists
- transport, shuffle, repeat and volume
- now playing with artwork

How it works: [docs/DESIGN.md](docs/DESIGN.md).

> **Unofficial.** This project is not affiliated with or endorsed by Apple, Google or Home
> Assistant. It automates Apple's web player, which isn't an official API: Apple can change
> the page at any time, and you are responsible for checking that your use fits Apple's
> terms. In headless mode it sends a normal Chrome user agent instead of "HeadlessChrome".
> You need your own Apple Music subscription; nothing is downloaded and DRM is untouched.

## Requirements

- A Linux machine with speakers (or HDMI/USB audio) where the music should play, with a
  systemd user session and PipeWire or PulseAudio. It can be a different machine from the
  one running Home Assistant. There is no Home Assistant add-on, so on Home Assistant OS
  you need a second machine.
- [Google Chrome](https://www.google.com/chrome/). It includes the Widevine DRM module that
  Apple Music needs; most Chromium packages don't. Tested on x86-64 only.
- An MQTT broker that both this machine and Home Assistant (2024.11 or newer) can reach,
  with HA's [MQTT integration](https://www.home-assistant.io/integrations/mqtt/) set up.
  Plain MQTT with optional username and password; TLS is not supported.
- Rust 1.88 or newer ([rustup](https://rustup.rs); distribution packages are often older)
  and a C linker (`build-essential`, `base-devel`, …) to build it.
- A desktop session for signing in once.

## Install (systemd user service)

```bash
git clone https://github.com/baol/apple-music-mqtt-.git
cd apple-music-mqtt-
MQTT_HOST=broker.lan STOREFRONT=us ./install.sh   # your broker and country code
```

This builds the program, installs `~/.local/bin/apple-music-mqtt` and a user unit, and
creates `~/.config/apple-music-mqtt/config.toml` once. If your broker needs a login, set
`username` and `password` there and run `systemctl --user restart apple-music-mqtt`.

**Sign in once.** The service and the sign-in window share one Chrome profile, so stop the
service first:

```bash
systemctl --user stop apple-music-mqtt
~/.local/bin/apple-music-mqtt login   # sign in, then close the window
systemctl --user start apple-music-mqtt
```

Repeat that when Home Assistant shows status `signed_out` (Apple ends web sessions every
few months). For the service to run with nobody logged in, enable lingering:
`loginctl enable-linger $USER`.

Update: `git pull && ./install.sh`. Logs: `journalctl --user -u apple-music-mqtt -f`.

## What appears in Home Assistant

One device, **Apple Music** (device-based MQTT discovery, HA 2024.11+), with availability
through the MQTT last will.

| Entity | Type | Notes |
|---|---|---|
| Power | `switch` | ON resumes, else replays the last source, else plays the first playlist. OFF pauses |
| Playlist | `select` | `—` + your library playlists |
| Album | `select` | `—` + the 50 most recently added library albums ("Album – Artist") |
| Search and play | `text` | Catalogue search; plays the best match (song, album, playlist or station) |
| Next / Previous track | `button` | |
| Refresh library | `button` | Re-reads playlists and albums (also every 30 min) |
| Shuffle | `switch` | |
| Repeat | `select` | `off` / `one` / `all` |
| Volume | `number` | Apple Music's own volume. Not the system volume |
| Now playing | `sensor` | Track title; attributes: `artist`, `album`, `duration`, `position`, `position_updated_at`, `artwork`, `source`, `source_id`, `error`, … |
| Status | `sensor` (enum) | `offline` / `loading` / `signed_out` / `idle` / `playing` / `paused` / `error` |
| Artwork | `image` | Cover of the current track |
| Playlists / Albums | `sensor` | Count; attributes `kind`, `cover` (URL template) and `items` = `[[id, name, artist, cover], …]`, used by the cover wall. Albums are sorted by artist (ignoring a leading "The") and release date |

Topics: `apple-music-mqtt/apple_music/<name>` (state), `<name>/set` (command). For
automations, `apple-music-mqtt/apple_music/play/set` takes
`{"kind": "album", "id": "l.xxxx", "name": "…"}` (kinds `playlist`, `album`, `song`,
`station`), or the short form `album:l.xxxx`.

Albums always play in full. A library album holds only the songs that are in your
library, and adding a playlist with Apple Music's "Add Playlist Songs" setting on adds
single songs, so you get albums with one track. apple-music-mqtt queues the matching
catalogue album instead, and the library album only when there is none (uploads, albums
not available in your storefront).

### Keep the library lists out of the recorder

The `items` attributes are large: about 75 kB for 500 albums, even in their compact
form (rows as arrays, cover URLs shortened to the part that varies). HA's recorder refuses
attributes over 16 kB, and logs a warning each time. Exclude both sensors in
`configuration.yaml`:

```yaml
recorder:
  exclude:
    entities:
      - sensor.apple_music_albums
      - sensor.apple_music_playlists
```

## Cover wall card

[card/apple-music-wall-card.js](card/apple-music-wall-card.js) is a dependency-free
Lovelace card. It shows a grid of square covers with a filter box, rings the cover that is
playing, and plays an item when you tap it.

1. Copy `card/apple-music-wall-card.js` to Home Assistant's `/config/www/`. Use the
   File editor or Samba add-on, or `scp` to the HA host.
2. Go to *Settings → Dashboards → ⋮ → Resources → Add resource*. Use the URL
   `/local/apple-music-wall-card.js?v=1` and the type *JavaScript module*. Bump `v` after
   updating the file.
3. Add cards:

```yaml
type: custom:apple-music-wall-card
entity: sensor.apple_music_albums
title: Albums
max_height: 640px        # optional: scroll inside the card
# tile: 120              # min cover size in px
# filter: true           # filter box
# names: true            # names under covers
# now_playing: sensor.apple_music_now_playing
# topic: apple-music-mqtt/apple_music/play/set
```

```yaml
type: custom:apple-music-wall-card
entity: sensor.apple_music_playlists
title: Playlists
```

### A real `media_player` entity

MQTT discovery has no `media_player` platform. HA's built-in
[`universal`](https://www.home-assistant.io/integrations/universal/) player wraps the
entities above into one. Put this in `configuration.yaml`, and check the entity ids:

```yaml
media_player:
  - platform: universal
    name: Apple Music Player
    unique_id: apple_music_player
    state_template: >
      {% set s = states('sensor.apple_music_status') %}
      {% if s in ['playing', 'loading'] %}playing{% elif s == 'paused' %}paused
      {% elif s in ['offline', 'signed_out'] %}off{% else %}idle{% endif %}
    attributes:
      media_title: sensor.apple_music_now_playing
      media_artist: sensor.apple_music_now_playing|artist
      media_album_name: sensor.apple_music_now_playing|album
      media_duration: sensor.apple_music_now_playing|duration
      media_position: sensor.apple_music_now_playing|position
      media_position_updated_at: sensor.apple_music_now_playing|position_updated_at
      entity_picture: image.apple_music_artwork|entity_picture
      volume_level: sensor.apple_music_now_playing|volume_level
      shuffle: sensor.apple_music_now_playing|shuffle
      repeat: select.apple_music_repeat
      source: select.apple_music_playlist
      source_list: select.apple_music_playlist|options
    commands:
      media_play:  { action: switch.turn_on,  target: { entity_id: switch.apple_music_power } }
      media_pause: { action: switch.turn_off, target: { entity_id: switch.apple_music_power } }
      media_stop:  { action: switch.turn_off, target: { entity_id: switch.apple_music_power } }
      media_play_pause: { action: switch.toggle, target: { entity_id: switch.apple_music_power } }
      media_next_track:     { action: button.press, target: { entity_id: button.apple_music_next_track } }
      media_previous_track: { action: button.press, target: { entity_id: button.apple_music_previous_track } }
      select_source:
        action: select.select_option
        target: { entity_id: select.apple_music_playlist }
        data: { option: "{{ source }}" }
      volume_set:
        action: number.set_value
        target: { entity_id: number.apple_music_volume }
        data: { value: "{{ (volume_level * 100) | round }}" }
      shuffle_set:
        action: "switch.turn_{{ 'on' if shuffle else 'off' }}"
        target: { entity_id: switch.apple_music_shuffle }
      repeat_set:
        action: select.select_option
        target: { entity_id: select.apple_music_repeat }
        data: { option: "{{ repeat }}" }
```

### Dashboard example

```yaml
type: vertical-stack
cards:
  - type: media-control
    entity: media_player.apple_music_player
  - type: custom:apple-music-wall-card
    entity: sensor.apple_music_playlists
    title: Playlists
  - type: custom:apple-music-wall-card
    entity: sensor.apple_music_albums
    title: Albums
    max_height: 640px
```

## Sharing the speakers with other players

Optional. Set `audio_owner_topic` (for example `"home-audio/owner"`) if another MQTT player
uses the same speakers. apple-music-mqtt publishes its `device_id` to that retained topic
when it starts playing, and pauses when another id appears there. The other player, or an
automation, has to follow the same convention.

## Configuration

See [config.example.toml](config.example.toml). Notable settings:
- `[mqtt] host`, `username`, `password`
- `[chrome] storefront`, `binary`, `headless`, `debug_port`
- `[library] albums_limit` and `albums_select_limit`

## Limitations

- **Unofficial:** if Apple changes music.apple.com, status turns `loading` or `error` until
  `src/bridge.js` is adapted.
- **No resume after a crash:** if Chrome crashes, the supervisor restarts it (status
  `offline`, then `idle`), but the queue is lost.
- **Not real-time position:** position updates arrive about every 15 s while playing. HA
  extrapolates in between through `position_updated_at`.
- **Big attributes:** the Albums sensor carries the whole list, so exclude it from the
  recorder (above). HA also sends it to every dashboard when it loads or reconnects;
  lower `albums_limit` if that is noticeable.
- **One Chrome per profile:** `login` refuses to run while the service is running.
- **Resources:** headless Chrome uses roughly 750 MB of RAM.
- **Heavy CPU load:** playback can skip while the machine is saturated (e.g. big builds).

## Security

- Chrome's DevTools port (9223) listens on 127.0.0.1 without a password. Any local user or
  process can use it to control this Chrome profile, including its signed-in Apple Music
  session. Don't run this on a machine shared with people you don't trust, and never
  forward the port.
- Your Apple credentials are only entered in Chrome's own window. The session is stored in
  `~/.local/share/apple-music-mqtt/chrome`; treat that folder like a password.
- Anyone who can publish to your MQTT broker can control playback, and your library's
  titles are published there. Use broker logins. The connection is not encrypted.

## Troubleshooting

| Symptom | Try |
|---|---|
| No device in HA | `journalctl --user -u apple-music-mqtt` for MQTT errors; check broker, login and `discovery_prefix` |
| Status `offline` | Chrome isn't starting. Add `Environment=RUST_LOG=apple_music_mqtt=debug` with `systemctl --user edit apple-music-mqtt`, restart, and read the log |
| Status `signed_out` | Sign in again (see [Install](#install-systemd-user-service)) |
| Status `loading` for minutes | Check the network and `storefront`; Apple may have changed the page |
| Songs stop after 30-90 s | Apple's player is in preview mode. The service detects this and reloads the page; if it lasts, the log says why |
| Stutters when the CPU is busy | The log should show `raised Chrome's CPU weight` and `audio process is real-time`; the second needs a real-time limit (`ulimit -r`) above 0 |
| Playing, but no sound | Check the default output (`wpctl status`) |

## Uninstall

```bash
systemctl --user disable --now apple-music-mqtt
rm ~/.local/bin/apple-music-mqtt ~/.config/systemd/user/apple-music-mqtt.service
rm -r ~/.config/apple-music-mqtt ~/.local/share/apple-music-mqtt   # config and Apple sign-in
```

To remove the device from Home Assistant, publish an empty retained message to
`homeassistant/device/apple_music/config`.

## License

[MIT](LICENSE). Apple Music is a trademark of Apple Inc.
