/*
 * apple-music-wall-card — a wall of square covers for apple-music-mqtt.
 *
 * Reads the compact `items` attribute of sensor.apple_music_albums /
 * sensor.apple_music_playlists (published by apple-music-mqtt: `kind`, a `cover` URL
 * template and rows of [id, name, artist, cover]) and plays the tapped item by publishing
 * {"kind","id","name"} to the service's play topic through mqtt.publish.
 *
 *   type: custom:apple-music-wall-card
 *   entity: sensor.apple_music_albums          # required
 *   title: Albums                              # optional
 *   topic: apple-music-mqtt/apple_music/play/set
 *   now_playing: sensor.apple_music_now_playing   # highlights the current source
 *   tile: 120                                  # min tile width, px
 *   filter: true                               # show a filter box
 *   names: true                                # show name/artist under covers
 *   max_height: 640px                          # optional; scroll inside the card
 *
 * No dependencies. Install: copy to /config/www/ and add /local/apple-music-wall-card.js
 * as a dashboard resource (JavaScript module).
 */

const VERSION = '0.2.2';

// Expand the sensor's attributes into {kind, id, name, artist, cover} objects.
// Also accepts the old format, where `items` held those objects directly.
function decode(attrs) {
  const rows = attrs && Array.isArray(attrs.items) ? attrs.items : [];
  const tpl = typeof attrs?.cover === 'string' ? attrs.cover : '{}';
  return rows.map((r) => {
    if (!Array.isArray(r)) return r;
    const [id, name, artist, cover] = r;
    return {
      kind: attrs.kind, id, name, artist: artist || null,
      cover: !cover ? null : /^https?:/.test(cover) ? cover : tpl.replace('{}', cover),
    };
  });
}

const fold = (s) =>
  (s || '').normalize('NFD').replace(/[̀-ͯ]/g, '').toLowerCase();

class AppleMusicWallCard extends HTMLElement {
  constructor() {
    super();
    this.attachShadow({ mode: 'open' });
    this._items = [];
    this._sig = '';
    this._query = '';
    this._current = null;
  }

  setConfig(config) {
    if (!config || !config.entity) throw new Error('entity is required (e.g. sensor.apple_music_albums)');
    this._config = {
      topic: 'apple-music-mqtt/apple_music/play/set',
      now_playing: 'sensor.apple_music_now_playing',
      tile: 120,
      filter: true,
      names: true,
      ...config,
    };
    this._sig = '';
    this._raw = undefined;
    this._build();
  }

  static getStubConfig() {
    return { entity: 'sensor.apple_music_albums', title: 'Albums' };
  }

  getCardSize() {
    return 8;
  }

  getGridOptions() {
    return { columns: 12, min_columns: 6, rows: 'auto' };
  }

  set hass(hass) {
    this._hass = hass;
    if (!this._config) return;
    const st = hass.states[this._config.entity];
    // Rebuild tiles only when the list itself changed (hass updates arrive constantly,
    // but an unchanged entity keeps the same attributes object).
    const raw = st ? st.attributes : null;
    if (raw !== this._raw) {
      this._raw = raw;
      const items = decode(raw);
      const sig = JSON.stringify(items);
      if (sig !== this._sig) {
        this._sig = sig;
        this._items = items;
        this._renderTiles();
      }
    }
    const np = hass.states[this._config.now_playing];
    const current = np ? np.attributes.source_id || null : null;
    if (current !== this._current) {
      this._current = current;
      this._markCurrent();
    }
    if (this._empty) {
      this._empty.textContent = st ? 'Nothing here yet — the library is still loading.'
                                   : `Entity ${this._config.entity} not found.`;
    }
  }

  _build() {
    const c = this._config;
    this.shadowRoot.innerHTML = `
      <style>
        :host { display: block; }
        ha-card { padding: 12px; }
        .head { display: flex; align-items: center; gap: 12px; margin: 0 4px 12px; }
        h2 { margin: 0; font-size: 1.15rem; font-weight: 500; color: var(--primary-text-color); flex: 1; }
        input { font: inherit; padding: 6px 10px; border-radius: 8px; min-width: 0; width: 12rem;
                border: 1px solid var(--divider-color, #ccc); background: var(--card-background-color, #fff);
                color: var(--primary-text-color); }
        .count { color: var(--secondary-text-color); font-size: 0.85rem; white-space: nowrap; }
        .grid { display: grid; gap: 10px;
                grid-template-columns: repeat(auto-fill, minmax(${Number(c.tile) || 120}px, 1fr));
                ${c.max_height ? `max-height: ${c.max_height}; overflow-y: auto;` : ''} }
        button { all: unset; cursor: pointer; display: flex; flex-direction: column; gap: 4px;
                 border-radius: 10px; padding: 4px; outline-offset: 2px; min-width: 0; }
        button[hidden] { display: none; }
        button:focus-visible { outline: 2px solid var(--primary-color); }
        button:hover .cover { filter: brightness(1.08); }
        button.busy .cover { opacity: 0.6; }
        .cover { width: 100%; aspect-ratio: 1; object-fit: cover; border-radius: 8px; display: block;
                 background: var(--secondary-background-color, #eee); }
        .ph { display: flex; align-items: center; justify-content: center; font-size: 1.6rem;
              color: var(--secondary-text-color); }
        button.current .cover { box-shadow: 0 0 0 3px var(--primary-color); }
        .name, .artist { overflow: hidden; display: -webkit-box; -webkit-box-orient: vertical; }
        .name { -webkit-line-clamp: 2; font-size: 0.85rem; line-height: 1.25;
                color: var(--primary-text-color); }
        .artist { -webkit-line-clamp: 1; font-size: 0.78rem; color: var(--secondary-text-color); }
        .empty { color: var(--secondary-text-color); padding: 8px 4px; }
      </style>
      <ha-card>
        <div class="head">
          <h2></h2>
          <span class="count"></span>
          ${c.filter ? '<input type="search" placeholder="Filter" aria-label="Filter">' : ''}
        </div>
        <div class="grid" role="list"></div>
        <div class="empty" hidden></div>
      </ha-card>`;
    const root = this.shadowRoot;
    root.querySelector('h2').textContent = c.title || '';
    this._grid = root.querySelector('.grid');
    this._count = root.querySelector('.count');
    this._empty = root.querySelector('.empty');
    const input = root.querySelector('input');
    if (input) {
      input.addEventListener('input', () => {
        this._query = fold(input.value.trim());
        this._applyFilter();
      });
    }
    this._grid.addEventListener('click', (e) => {
      const btn = e.target.closest('button');
      if (btn) this._play(btn);
    });
    this._renderTiles();
  }

  _renderTiles() {
    if (!this._grid) return;
    const frag = document.createDocumentFragment();
    for (const it of this._items) {
      const b = document.createElement('button');
      b.setAttribute('role', 'listitem');
      b.dataset.id = it.id;
      b.dataset.kind = it.kind;
      b.dataset.name = it.name || '';
      b.dataset.search = fold(`${it.name} ${it.artist || ''}`);
      b.setAttribute('aria-label', it.artist ? `${it.name} – ${it.artist}` : it.name);
      b.title = b.getAttribute('aria-label');
      let cover;
      if (it.cover) {
        cover = document.createElement('img');
        cover.loading = 'lazy';
        cover.decoding = 'async';
        cover.alt = '';
        cover.src = it.cover;
      } else {
        cover = document.createElement('div');
        cover.className = 'ph';
        cover.textContent = (it.name || '?').trim().charAt(0).toUpperCase();
      }
      cover.classList.add('cover');
      b.appendChild(cover);
      if (this._config.names) {
        const n = document.createElement('div');
        n.className = 'name';
        n.textContent = it.name || '';
        b.appendChild(n);
        if (it.artist) {
          const a = document.createElement('div');
          a.className = 'artist';
          a.textContent = it.artist;
          b.appendChild(a);
        }
      }
      frag.appendChild(b);
    }
    this._grid.replaceChildren(frag);
    this._applyFilter();
    this._markCurrent();
  }

  _applyFilter() {
    let shown = 0;
    for (const b of this._grid.children) {
      const hit = !this._query || b.dataset.search.includes(this._query);
      b.hidden = !hit;
      if (hit) shown += 1;
    }
    const total = this._items.length;
    this._count.textContent = total ? (shown === total ? `${total}` : `${shown} / ${total}`) : '';
    this._empty.hidden = total > 0;
  }

  _markCurrent() {
    if (!this._grid) return;
    for (const b of this._grid.children) {
      b.classList.toggle('current', b.dataset.id === this._current);
    }
  }

  _play(btn) {
    if (!this._hass) return;
    const payload = JSON.stringify({ kind: btn.dataset.kind, id: btn.dataset.id, name: btn.dataset.name });
    btn.classList.add('busy');
    setTimeout(() => btn.classList.remove('busy'), 800);
    this._hass.callService('mqtt', 'publish', { topic: this._config.topic, payload });
  }
}

if (!customElements.get('apple-music-wall-card')) {
  customElements.define('apple-music-wall-card', AppleMusicWallCard);
  window.customCards = window.customCards || [];
  window.customCards.push({
    type: 'apple-music-wall-card',
    name: 'Apple Music cover wall',
    description: 'Tap a cover to play an album or playlist through apple-music-mqtt.',
  });
  console.info(`%c apple-music-wall-card ${VERSION} `, 'background:#fa2d48;color:#fff;border-radius:3px');
}
