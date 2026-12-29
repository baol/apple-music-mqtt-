# apple-music-mqtt — system design

## 1. Goal

Play Apple Music on a Linux machine connected to speakers and control it from Home Assistant like any other media device: pick a playlist or an album from a
**wall of covers**, play/pause/skip, shuffle/repeat, volume, see what's playing.

### Constraints

- An Apple Music **subscription only**: no Apple Developer membership, so no MusicKit
  developer token and no official API access of our own.
- Runs as a background service and may share the audio output with other players.
- Home Assistant is reached only through MQTT and can run on another machine.

### Non-goals

- A general Apple Music client.
- Multi-room or AirPlay; casting to other devices.
- Managing the library (creating playlists, adding albums).

## 2. Key decision: drive music.apple.com

Full-track Apple Music playback needs Apple's DRM (Widevine in Chrome) and a MusicKit
instance with a developer token. music.apple.com already has both, signed in with the
user's normal Apple account. Its MusicKit instance is reachable from page scripts
(`MusicKit.getInstance()`).

So the service runs **Google Chrome headless on music.apple.com** with a dedicated
profile and drives that instance over the **Chrome DevTools Protocol** (CDP). Every API
call (library, search) runs inside Apple's page, with Apple's token and the user's session.

A feasibility test verified this: headless
mode, session reuse, library and search calls, DRM playback reaching PipeWire, and skip.

| Alternative | Why not |
|---|---|
| Own page + MusicKit JS | Needs a developer token (Apple Developer Program) |
| Apple Music API from Rust | Same; and the API does not stream audio anyway |
| Native client / AirPlay receiver | No Linux client; AirPlay would need an Apple device as the source |
| Visible Chrome on the desktop | Works, but headless is enough and survives "nobody logged in" |
| Xvfb | Works too, but not needed |

**Accepted risk:** this automates an unofficial surface. Apple can change the page at any
time. Mitigation: all page-specific code lives in one file (`src/bridge.js`), and the
service degrades to `status: offline/error` instead of crashing.

## 3. Context

```
                           MQTT
  ┌──────────────────┐         ┌──────────────────────────────────────────────┐
  │  Home Assistant  │◄───────►│ Linux machine                                │
  │  - entities      │         │                                              │
  │  - cover wall    │         │  apple-music-mqtt ──CDP──► Chrome (headless) │
  │    card          │         │        ▲                      music.apple.com│
  │  - media_player  │         │        │ audio owner topic          │        │
  │    (universal)   │         │  other players (optional) ───┐      │ DRM    │
  └──────────────────┘         │                              ▼      ▼ audio  │
                               │                            default audio sink│
                               └──────────────────────────────┬───────────────┘
                                                              ▼
                                                           speakers
```

## 4. Components

```
apple-music-mqtt (Rust, tokio)
├── main.rs        CLI (run | login), MQTT event loop, signal handling
├── controller.rs  single-owner state machine; HA publishing (dedup cache)
├── ha.rs          topics, discovery payload, command parsing
├── chrome.rs      Chrome supervisor, Player (commands), BridgeEvent stream
├── cdp.rs         minimal CDP client (request/response by id, event channel)
├── bridge.js      injected into music.apple.com (the only Apple-specific code)
└── config.rs      TOML config with defaults
card/apple-music-wall-card.js   Lovelace card: cover grid
```

### 4.1 Chrome supervisor (`chrome.rs`)

- Launches Google Chrome (configured, or found on `PATH`) with:
  - the dedicated profile (`~/.local/share/apple-music-mqtt/chrome`)
  - `--headless=new`, with a normal-Chrome user agent
  - DevTools on `127.0.0.1:9223`
  - autoplay allowed and background throttling disabled
- Finds the music.apple.com tab, or opens one with `/json/new`, and connects a CDP
  session. Then:
  - `Runtime.addBinding("__ammEvent")`: the page pushes events through it.
  - `Page.addScriptToEvaluateOnNewDocument(bridge.js)`, plus an immediate evaluate, so
    the bridge survives reloads.
- Watchdog: if MusicKit isn't ready 90 s after connecting, it reloads the page.
- Restarts: if Chrome exits or the socket drops, it reconnects or relaunches with
  exponential backoff (2 s up to 60 s).
- Shutdown: `Browser.close` over CDP, so the profile and its sign-in are flushed cleanly.
  The supervisor then waits for Chrome instead of relaunching it.
  The child also has `kill_on_drop`, and systemd kills the cgroup.

### 4.2 Page bridge (`bridge.js`)

- Waits for `MusicKit.getInstance()` and hooks its events:
  - playback state, now playing, authorization, shuffle, repeat, volume, queue
  - `mediaPlaybackError`
- Pushes a compact state snapshot on every change, plus a 15 s heartbeat while playing.
  The snapshot contains: ready, authorized, storefront, playback, position, volume,
  shuffle, repeat, and the track (name, artist, album, duration, artwork, container).
- Exposes `window.__amm`:
  - library: `playlists()`, `albums(limit)` (sorted by date added, newest first, each
    with an Artist/Year `sort` key; the controller sorts the wall by it after taking the
    dropdown's newest albums)
  - `play(kind, id)`: a library album (`l.…`) plays its catalog album, since the library
    copy may hold only the songs that were added (often one); fallback: the library album
  - `search(term)`, which returns the top playable result
  - transport: `play(kind, id)`, `resume`, `pause`, `next`, `prev`, `seek`
  - settings: `volume`, `shuffle`, `repeat`
- Covers are normalised to fixed-size public `mzstatic.com` URLs that Home Assistant can
  load directly.

### 4.3 Controller (`controller.rs`)

One task owns all state; everything else sends it `Input` messages:

| Input | From |
|---|---|
| `Announce`, `Discovery`, `Command`, `Owner` | MQTT event loop |
| `Bridge(Connected/Ready/State/Error/Disconnected)` | Chrome supervisor |
| `Library{playlists, albums}`, `Failed` | background page calls |
| `RefreshTimer` | interval (default 30 min) |

Page commands run in spawned tasks and never block the controller. Results come back as
state events from the page, or as `Failed`. This avoids reading state right after a
command, which can be stale.

After every input, the controller publishes the full HA state. A per-topic cache sends
only what changed. When an option list changes, the discovery config is republished
first, so a new select state is always a valid option.

### 4.4 Status model

| `status` | Condition |
|---|---|
| `offline` | no CDP connection (Chrome starting/restarting) |
| `loading` | connected, MusicKit not ready yet; or playback loading/stalled/seeking |
| `signed_out` | MusicKit ready, not authorized → run `apple-music-mqtt login` |
| `playing` / `paused` | MusicKit playback state |
| `error` | last command or playback failed, nothing playing |
| `idle` | otherwise |

`power` is ON while playing or loading.

## 5. Home Assistant interface

Device-based MQTT discovery at `homeassistant/device/apple_music/config`, with
availability through the MQTT last will. Topics live under
`apple-music-mqtt/apple_music/`: state on `<name>`, commands on `<name>/set`.

| Entity | Platform | Notes |
|---|---|---|
| Power | switch | ON: resume, or replay the last source, or play the first playlist. OFF: pause |
| Playlist | select | `—` + library playlists |
| Album | select | `—` + the 50 most recently added albums ("Album – Artist") |
| Search and play | text | catalog search, plays the top result |
| Next / Previous track | button | |
| Refresh library | button (config) | |
| Shuffle | switch | |
| Repeat | select | off / one / all |
| Volume | number | Apple Music player volume. Not the system volume |
| Now playing | sensor | track title. Attributes: artist, album, duration, position, `position_updated_at`, artwork, source, source_id, error |
| Status | sensor (enum) | see 4.4 |
| Artwork | image | current cover |
| Playlists / Albums | sensor | state = count. Attributes `kind`, `cover` (URL template with `{}`) and `items` = `[[id,name,artist,cover]]`, for the cover wall. Albums in Artist/Year order (artist without leading "The", accents and case ignored, then release date) |

Command topic without an entity: `play/set` takes `{"kind":"album","id":"l.xxx"}` or
`album:l.xxx` (kinds: playlist, album, song, station). The cover wall card and
automations use it.

The selects use the placeholder `—`. A select's state must be one of its options, so it
shows the current source only when that source is in the list.

### 5.1 Cover wall

There's no built-in card that turns a dynamic list into tappable images, so the repo
ships a small dependency-free Lovelace card:

```yaml
type: custom:apple-music-wall-card
entity: sensor.apple_music_albums       # or sensor.apple_music_playlists
now_playing: sensor.apple_music_now_playing   # highlights the current source
topic: apple-music-mqtt/apple_music/play/set
tile: 120                                 # px, square
filter: true                              # text box to filter by name/artist
```

- It renders a responsive grid of square covers, lazy-loaded, with names on hover or
  below. Tapping calls `mqtt.publish` with `{"kind","id"}`.
- It rebuilds the DOM only when `items` changes, and only updates the highlight on other
  state changes.
- Install by copying it to `/config/www/` and adding it as a dashboard resource
  (`/local/apple-music-wall-card.js`). It can move to HACS later.

**Size:** HA sends every state attribute to each dashboard when it loads or reconnects,
so the rows are compact: arrays instead of objects, `kind` once per sensor, and `cover`
holding only the part of the mzstatic URL that varies (a full URL if it doesn't fit the
template; `""` if none). 517 albums: 126 kB as objects, 75 kB compact. HA keeps it in the state
machine, but the recorder refuses attributes over 16 kB and logs a warning. Exclude both
sensors from the recorder. MQTT max packet size is raised to 4 MB.

### 5.2 media_player

A `universal` media_player in HA YAML maps the entities to a real
`media_player`:
- source/source_list from the Playlist select
- position, position updated-at, duration, artist and album from Now playing attributes
- entity picture from Artwork; play/pause through Power; next/previous buttons
- volume_set through Volume

## 6. Sharing the speakers

Optional (`audio_owner_topic`, off by default). A retained topic holds the device id of the
player that last started playing:

1. When a player starts, it publishes its id there (retained).
2. Every player subscribes; if another id appears while it is playing, it pauses or stops.

## 7. Lifecycle

- **Install:** `install.sh` builds, installs the binary and
  a systemd **user** unit, and creates the config once. With lingering
  enabled, the service runs without a desktop login.
- **First sign-in:**
  1. `systemctl --user stop apple-music-mqtt`
  2. `apple-music-mqtt login`, which opens visible Chrome on the same profile
  3. sign in, close the window
  4. start the service again

- **Session expiry:** status becomes `signed_out`. An HA automation can notify you, and
  you repeat the sign-in.
- **Crash or hang:** the supervisor restarts Chrome or reloads the page. HA shows
  `offline` meanwhile. systemd restarts the service itself if it dies.
- **Update:** `git pull && ./install.sh`.

## 8. Security

- DevTools listens on 127.0.0.1 only. Any local process could drive that profile; that's
  acceptable on a single-user machine only.
- The profile holds the Apple session. It lives under `~/.local/share` and is never
  copied elsewhere.
- No Apple credentials ever pass through the service. Sign-in happens only in the
  visible Chrome window.
- Anyone who can publish to the broker can control playback. MQTT username/password is
  supported, TLS is not.

## 9. Failure modes

| Failure | Detection | Behaviour |
|---|---|---|
| Chrome crash / exit | child exit, socket drop | relaunch with backoff; `offline` |
| Page stalls before MusicKit | 90 s watchdog | `Page.reload` |
| Apple changes the page | bridge never reports ready, or page errors | `loading`/`error` in HA, errors in the log; fix `bridge.js` |
| Signed out | `authorized: false` | `signed_out`; library not refreshed |
| Preview mode | `previewOnly` while signed in with a subscription | page reloaded on the account's storefront (at most 3 times), then playback resumes |
| CPU busy | none | `priority.rs` raises the CPU weight of Chrome's scope and makes its audio process real-time |
| DRM/playback error | `mediaPlaybackError` | `error` + message attribute |
| MQTT down | rumqttc errors | retry every 5 s; LWT marks HA unavailable |
| Two players at once | owner topic (if configured) | the earlier one pauses |

## 10. Resources

- Headless Chrome on music.apple.com: about 750 MB PSS. CPU is low while playing.
- Network: the audio stream plus a library refresh every 30 min (up to about 12 API
  calls).
