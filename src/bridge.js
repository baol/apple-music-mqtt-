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

  // Apple's pages loop silent promo videos. Nobody sees them here, and decoding and drawing
  // them takes most of a CPU core. Music is never a muted, looping <video>.
  const isPromo = (v) => v instanceof HTMLVideoElement && v.muted && v.loop;
  const stopPromo = (e) => { if (isPromo(e.target)) e.target.pause(); };
  document.addEventListener('play', stopPromo, true);
  document.addEventListener('playing', stopPromo, true);
  document.querySelectorAll('video').forEach(v => { if (isPromo(v)) v.pause(); });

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

  // Apple can leave a library album without artist, artwork and catalog album while its
  // songs have them (seen on albums with a single song added). Take them from the first song.
  async function fillAlbum(x) {
    try {
      const r = await mk().api.music(`/v1/me/library/albums/${x.id}/tracks`, { limit: 1 });
      const t = r.data?.data?.[0]?.attributes;
      if (!t) return x;
      const a = x.attributes ?? {};
      return { ...x, attributes: { ...a, artistName: a.artistName || t.artistName,
                                   artwork: a.artwork?.url ? a.artwork : t.artwork,
                                   releaseDate: a.releaseDate || t.releaseDate } };
    } catch (_) {
      return x;
    }
  }

  // Fill the incomplete albums, a few requests at a time.
  async function fillAlbums(albums) {
    const out = [...albums];
    const todo = out.flatMap((x, i) => x.attributes?.artistName && x.attributes?.artwork?.url ? [] : [i]);
    for (let n = 0; n < todo.length; n += 5) {
      await Promise.all(todo.slice(n, n + 5).map(async (i) => { out[i] = await fillAlbum(out[i]); }));
    }
    return out;
  }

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
      return (await fillAlbums(await all('/v1/me/library/albums', { sort: '-dateAdded' }, limit)))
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
      lastPlay = { kind, id };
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

  // Preview guard. At page load Apple's player compares the page's country with the
  // account's, and plays only previews when they differ. Just after a sign-in the account's
  // country may not be known yet, and the check is not repeated: previews until a reload.
  // So reload, on the account's country, and carry on with what was playing.
  const KEY = '__ammPreviewGuard';
  const MAX_RELOADS = 3;
  let lastPlay = null;
  let previewChecks = 0;
  let previewTrack = null;
  const saved = () => {
    try { return JSON.parse(sessionStorage.getItem(KEY)) || {}; } catch (_) { return {}; }
  };

  async function guardPreview() {
    if (!m.isAuthorized) { previewChecks = 0; return; }
    if (!m.previewOnly) {
      previewChecks = 0;
      const { resume, at } = saved();
      if (at) sessionStorage.removeItem(KEY);
      if (resume) {
        emit('notice', { message: 'full playback is back; resuming ' + resume.kind });
        if (Date.now() - at < 120000) await window.__amm.play(resume.kind, resume.id);
      }
      // One track can still be a preview, e.g. when it is not in the subscription.
      const it = m.nowPlayingItem;
      if (it?.playbackType === 1 && it.id !== previewTrack) {
        previewTrack = it.id;
        emit('notice', { message: 'only a preview is available of ' + (it.attributes?.name ?? it.id) });
      }
      return;
    }
    // Twice in a row, so the page has finished its own check.
    if (++previewChecks < 2) return;
    const s = saved();
    const tries = s.tries || 0;
    if (tries >= MAX_RELOADS) {
      if (previewChecks === 2) emit('error', { message: 'Apple plays previews only, also after reloading' });
      return;
    }
    const r = await m.api.music('/v1/me/account', { meta: 'subscription' });
    const sub = r.data?.meta?.subscription;
    if (!sub?.active || !/^[a-z]{2}$/.test(sub.storefront || '')) {
      if (previewChecks === 2) emit('error', { message: 'Previews only: Apple reports no active subscription' });
      return;
    }
    const resume = m.isPlaying ? lastPlay : s.resume ?? null;
    sessionStorage.setItem(KEY, JSON.stringify({ tries: tries + 1, at: Date.now(), resume }));
    emit('notice', { message: `player is in preview mode; reloading on storefront ${sub.storefront}` });
    const url = `/${sub.storefront}/home`;
    if (location.pathname === url) location.reload(); else location.replace(url);
  }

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
    let checking = false;
    setInterval(async () => {
      if (checking) return;
      checking = true;
      try { await guardPreview(); } catch (e) { console.warn('preview guard:', e); }
      checking = false;
    }, 3000);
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
