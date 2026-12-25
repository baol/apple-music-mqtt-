// Injected into music.apple.com. The only code that knows about Apple's web player.
//
// Exposes window.__amm with commands, and pushes state to the Rust side through the CDP
// binding window.__ammEvent (Runtime.addBinding) whenever MusicKit reports a change.
(() => {
  // Already here (the service reconnected to a running page): just report the state.
  if (window.__amm) { window.__amm.announce(); return; }

  const emit = (type, data = {}) => {
    try { window.__ammEvent?.(JSON.stringify({ type, ...data })); } catch (_) {}
  };
  const cover = (artwork, size = 300) =>
    artwork?.url ? artwork.url.replace('{w}', size).replace('{h}', size).replace('{f}', 'jpg') : null;

  let m = null;
  const mk = () => {
    if (!m) throw new Error('MusicKit not ready');
    return m;
  };

  const STATES = ['none', 'loading', 'playing', 'paused', 'stopped', 'ended', 'seeking',
                  'waiting', 'stalled', 'completed'];

  function state() {
    const it = m?.nowPlayingItem;
    const a = it?.attributes || {};
    const c = it?.container;
    return {
      ready: !!m,
      authorized: !!m?.isAuthorized,
      storefront: m?.storefrontId ?? null,
      playback: STATES[m?.playbackState] ?? String(m?.playbackState ?? 'none'),
      position: Math.round(m?.currentPlaybackTime || 0),
      volume: typeof m?.volume === 'number' ? m.volume : null,
      shuffle: !!m?.shuffleMode,
      repeat: ['off', 'one', 'all'][m?.repeatMode] ?? 'off',
      track: it ? {
        id: it.id,
        name: a.name ?? null,
        artist: a.artistName ?? null,
        album: a.albumName ?? null,
        duration: Math.round((a.durationInMillis || 0) / 1000),
        artwork: cover(a.artwork, 600),
        container: c ? { id: c.id ?? null, type: c.type ?? null,
                         name: c.attributes?.name ?? c.name ?? null } : null,
      } : null,
    };
  }

  // Page through a library endpoint.
  async function all(path, params, limit) {
    const out = [];
    let offset = 0;
    while (out.length < limit) {
      const r = await mk().api.music(path, { ...params, limit: Math.min(100, limit - out.length), offset });
      const data = r.data?.data || [];
      out.push(...data);
      if (!r.data?.next || data.length === 0) break;
      offset += data.length;
    }
    return out;
  }

  const item = (kind, x) => ({
    kind, id: x.id,
    name: x.attributes?.name ?? '',
    artist: x.attributes?.artistName ?? x.attributes?.curatorName ?? null,
    cover: cover(x.attributes?.artwork),
  });

  // Artist/Year order for the cover wall: artist without a leading "The", accents and
  // case ignored, then release date, then title.
  const fold = (s) => (s || '').normalize('NFD').replace(/[\u0300-\u036f]/g, '').toLowerCase();
  const albumSort = (x) => [fold(x.attributes?.artistName).replace(/^the\s+/, ''),
                            x.attributes?.releaseDate ?? '', fold(x.attributes?.name)].join('\u0000');

  // Catalog id of a library album, or null (uploads, not in this storefront).
  async function catalogAlbum(id) {
    try {
      const r = await mk().api.music(`/v1/me/library/albums/${id}/catalog`);
      return r.data?.data?.[0]?.id ?? null;
    } catch (_) {
      return null;
    }
  }

  const KIND = { songs: 'song', albums: 'album', playlists: 'playlist', stations: 'station',
                 'library-songs': 'song', 'library-albums': 'album', 'library-playlists': 'playlist' };

  window.__amm = {
    state,
    announce() { if (m) emit('state', state()); },
    async playlists(limit = 500) {
      return (await all('/v1/me/library/playlists', {}, limit)).map(x => item('playlist', x));
    },
    async albums(limit = 300) {
      // Newest first (the Album dropdown takes the first N); `sort` orders the wall.
      return (await all('/v1/me/library/albums', { sort: '-dateAdded' }, limit))
        .map(x => ({ ...item('album', x), sort: albumSort(x) }));
    },
    // Best catalog match: the API's "top results", restricted to playable kinds.
    async search(term) {
      const r = await mk().api.music(`/v1/catalog/${mk().storefrontId}/search`,
        { term, types: 'songs,albums,playlists,stations', limit: 5, with: 'topResults' });
      const res = r.data?.results || {};
      const top = (res.topResults?.data || res.top?.data || []).find(x => KIND[x.type]);
      const x = top || ['albums', 'playlists', 'songs'].map(k => res[k]?.data?.[0]).find(Boolean);
      return x ? item(KIND[x.type], x) : null;
    },
    async play(kind, id) {
      if (!['song', 'album', 'playlist', 'station'].includes(kind)) throw new Error('bad kind ' + kind);
      // A library album holds only the songs added to the library (adding a playlist can
      // add single songs), so play the whole catalog album; the library album is the
      // fallback for uploads and albums not available in this storefront.
      const full = kind === 'album' && id.startsWith('l.') ? await catalogAlbum(id) : null;
      if (full) {
        try {
          await mk().setQueue({ album: full, startPlaying: true });
          return state();
        } catch (e) {
          console.warn('catalog album', full, 'for', id, 'failed:', e);
        }
      }
      await mk().setQueue({ [kind]: id, startPlaying: true });
      return state();
    },
    async resume() { await mk().play(); return state(); },
    async pause() { await mk().pause(); return state(); },
    async next() { await mk().skipToNextItem(); return state(); },
    async prev() { await mk().skipToPreviousItem(); return state(); },
    async seek(s) { await mk().seekToTime(s); return state(); },
    volume(v) { mk().volume = Math.max(0, Math.min(1, v)); return state(); },
    shuffle(on) { mk().shuffleMode = on ? 1 : 0; return state(); },
    repeat(mode) { mk().repeatMode = { off: 0, one: 1, all: 2 }[mode] ?? 0; return state(); },
  };

  function hook() {
    const E = MusicKit.Events;
    const push = () => emit('state', state());
    for (const name of ['playbackStateDidChange', 'nowPlayingItemDidChange',
                        'authorizationStatusDidChange', 'shuffleModeDidChange',
                        'repeatModeDidChange', 'playbackVolumeDidChange', 'queueItemsDidChange']) {
      if (E[name]) m.addEventListener(E[name], push);
    }
    if (E.mediaPlaybackError) {
      m.addEventListener(E.mediaPlaybackError, e =>
        emit('error', { message: String(e?.message || e?.errorCode || e) }));
    }
    // Position heartbeat while playing (HA extrapolates in between).
    setInterval(() => { if (m.isPlaying) push(); }, 15000);
  }

  const wait = setInterval(() => {
    let inst = null;
    try { inst = typeof MusicKit !== 'undefined' && MusicKit.getInstance?.(); } catch (_) {}
    if (!inst) return;
    clearInterval(wait);
    m = inst;
    hook();
    emit('ready', state());
  }, 500);
})();
