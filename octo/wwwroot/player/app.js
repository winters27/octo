// Octo Built-in Web Player SPA controller.
// Pure OpenSubsonic client UI: Home, Albums, Album Detail, Artists, Artist Detail,
// Playlists, Favorites, Genres & Radio, Instant Search, Queue Drawer, and Immersive Now Playing.
(function (root) {
  'use strict';

  const ALBUMS_PAGE_SIZE = 60;

  function esc(value) {
    return String(value ?? '')
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
  }

  function fmtTime(sec) {
    const s = Math.max(0, Math.floor(Number(sec) || 0));
    const h = Math.floor(s / 3600);
    const m = Math.floor((s % 3600) / 60);
    const rem = s % 60;
    if (h > 0) return `${h}:${String(m).padStart(2, '0')}:${String(rem).padStart(2, '0')}`;
    return `${m}:${String(rem).padStart(2, '0')}`;
  }

  function fmtTotalDuration(sec) {
    const s = Math.max(0, Math.floor(Number(sec) || 0));
    const h = Math.floor(s / 3600);
    const m = Math.floor((s % 3600) / 60);
    if (h > 0) return `${h} hr ${m} min`;
    return `${Math.max(1, m)} min`;
  }

  function greetingForHour(hour) {
    if (hour < 5) return 'Late night listening';
    if (hour < 12) return 'Good morning';
    if (hour < 18) return 'Good afternoon';
    return 'Good evening';
  }

  function formatCodecBadge(track, streamSpec = null) {
    if (!track) return '';
    if (streamSpec && streamSpec.isTranscoded) {
      const src = track.suffix ? String(track.suffix).toUpperCase() : '';
      const dst = streamSpec.label || (streamSpec.format ? String(streamSpec.format).toUpperCase() : 'Transcoded');
      return src ? `${src} → ${dst}` : `${dst} (Transcoded)`;
    }
    const parts = [];
    if (track.suffix) parts.push(String(track.suffix).toUpperCase());
    if (track.bitDepth && track.samplingRate) {
      parts.push(`${track.bitDepth}-bit / ${(track.samplingRate / 1000).toFixed(1).replace(/\.0$/, '')} kHz`);
    }
    if (track.bitRate) parts.push(`${track.bitRate} kbps`);
    return parts.join(' · ');
  }

  function initials(name) {
    const raw = String(name || '?').trim();
    const words = raw.split(/\s+/).filter(w => /[A-Za-z0-9]/.test(w));
    if (words.length >= 2) return `${words[0][0]}${words[1][0]}`.toUpperCase();
    if (words.length === 1) return words[0].slice(0, 2).toUpperCase();
    return (raw || '?').slice(0, 2).toUpperCase();
  }

  function isSubsonicAuthError(err) {
    const code = Number(err?.code || 0);
    return code === 40 || code === 41 || code === 42 || code === 44;
  }

  // Samples warm/vivid ambient tint colors from an artwork URL (best-effort, zero hard failure).
  function applyAmbientFromImage(doc, url) {
    if (!url || typeof Image === 'undefined') return;
    const img = new Image();
    img.crossOrigin = 'anonymous';
    img.onload = () => {
      try {
        const canvas = doc.createElement('canvas');
        canvas.width = 16;
        canvas.height = 16;
        const ctx = canvas.getContext('2d');
        ctx.drawImage(img, 0, 0, 16, 16);
        const data = ctx.getImageData(0, 0, 16, 16).data;
        let r1 = 0; let g1 = 0; let b1 = 0; let c1 = 0;
        let r2 = 0; let g2 = 0; let b2 = 0; let c2 = 0;
        for (let i = 0; i < data.length; i += 4) {
          const r = data[i]; const g = data[i + 1]; const b = data[i + 2];
          const max = Math.max(r, g, b); const min = Math.min(r, g, b);
          if (max < 35) continue;
          if (max - min > 35) {
            r1 += r; g1 += g; b1 += b; c1 += 1;
          } else {
            r2 += r; g2 += g; b2 += b; c2 += 1;
          }
        }
        if (c1 > 0) {
          doc.documentElement.style.setProperty('--glow-1', `rgba(${Math.round(r1 / c1)}, ${Math.round(g1 / c1)}, ${Math.round(b1 / c1)}, 0.28)`);
        }
        if (c2 > 0) {
          doc.documentElement.style.setProperty('--glow-2', `rgba(${Math.round(r2 / c2)}, ${Math.round(g2 / c2)}, ${Math.round(b2 / c2)}, 0.22)`);
        }
      } catch { /* canvas tainted or unavailable */ }
    };
    img.src = url;
  }

  function parseRouteHash(rawHash) {
    const cleaned = String(rawHash || '').replace(/^#\/?/, '').trim();
    if (!cleaned) return { name: 'home' };
    const [pathPart, queryPart = ''] = cleaned.split('?');
    const segs = pathPart.split('/').filter(Boolean).map(s => {
      try { return decodeURIComponent(s); } catch { return s; }
    });
    const params = new URLSearchParams(queryPart);
    const head = segs[0] || 'home';
    if (head === 'albums') return { name: 'albums', sort: params.get('sort') || '' };
    if (head === 'album' && segs[1]) return { name: 'album', id: segs[1] };
    if (head === 'artists') return { name: 'artists' };
    if (head === 'artist' && segs[1]) return { name: 'artist', id: segs[1] };
    if (head === 'playlists') return { name: 'playlists' };
    if (head === 'playlist' && segs[1]) return { name: 'playlist', id: segs[1] };
    if (head === 'favorites') return { name: 'favorites', tab: params.get('tab') || '' };
    if (head === 'explore') return { name: 'explore' };
    if (head === 'genre' && segs[1]) return { name: 'genre', genre: segs[1] };
    if (head === 'search') return { name: 'search', q: params.get('q') || '' };
    return { name: 'home' };
  }

  function boot() {
    const doc = document;
    const $ = id => doc.getElementById(id);

    const client = root.OctoSubsonic.createClient({
      storage: window.localStorage,
      baseOrigin: '',
    });

    const prefs = root.OctoPlayerPrefs
      ? root.OctoPlayerPrefs.createPrefsStore({
          storage: window.localStorage,
          username: client.getSession()?.username || 'guest',
        })
      : null;

    const dsp = root.OctoPlayerDsp
      ? root.OctoPlayerDsp.createDspChain({
          deckA: $('audio-el'),
          deckB: $('audio-deck-b'),
        })
      : null;

    const ui = {
      view: 'home', // home | albums | album | artists | artist | playlists | playlist | favorites | explore | genre | search
      albumSort: 'newest',
      albumOffset: 0,
      albumsLoaded: [],
      favTab: 'songs',
      immTab: 'lyrics',
      queueTab: 'upnext',
      playlists: [],
      detailSongs: [],
      radioStations: new Map(),
      userProfile: null,
      searchTimer: null,
      searchQuery: '',
      lastArtId: '',
      lastAnnouncedTrackId: '',
      lyricsSongId: '',
      lyrics: { synced: false, lines: [] },
      activeLyricIdx: -1,
      authMode: 'password',
      viewNonce: 0,
      historyStack: [],
      suppressHashChange: false,
      isSeekingDock: false,
      isSeekingImm: false,
      lastRatingSig: '',
      lastQueueSig: '',
      lastRowPlayingSig: '',
      lastModalTrigger: null,
      lastUndo: null,
    };

    function announce(message) {
      const el = $('sr-announcer');
      if (!el || !message) return;
      el.textContent = '';
      setTimeout(() => { el.textContent = message; }, 20);
    }

    function applyAppearancePrefs(devicePrefs) {
      const d = devicePrefs || prefs?.getDevice?.() || {};
      const html = doc.documentElement;
      const prefersLight = typeof window !== 'undefined'
        && typeof window.matchMedia === 'function'
        && window.matchMedia('(prefers-color-scheme: light)').matches;
      const resolvedTheme = d.theme === 'system'
        ? (prefersLight ? 'daylight' : 'dark')
        : (d.theme || 'dark');
      html.dataset.theme = resolvedTheme;
      html.dataset.glow = d.dynamicGlow === false ? 'off' : 'on';
      html.dataset.badges = d.showFormatBadges === false ? 'off' : 'on';
      html.dataset.density = d.density || 'comfortable';
      html.dataset.motion = d.motionMode || 'system';
      html.dataset.lyricsSize = d.lyricsSize || 'm';
      const themeMeta = $('meta-theme-color');
      if (themeMeta) {
        themeMeta.setAttribute(
          'content',
          resolvedTheme === 'daylight' ? '#f5f3ef' : (resolvedTheme === 'oled' ? '#000000' : '#0c0c0d'),
        );
      }
    }

    applyAppearancePrefs();
    if (typeof window !== 'undefined' && typeof window.matchMedia === 'function') {
      const mq = window.matchMedia('(prefers-color-scheme: light)');
      if (typeof mq.addEventListener === 'function') {
        mq.addEventListener('change', () => {
          if (prefs?.getDevice?.().theme === 'system') applyAppearancePrefs();
        });
      }
    }
    if (prefs?.subscribe) {
      prefs.subscribe(({ device, user, scope }) => {
        if (scope === 'device') applyAppearancePrefs(device);
        const autoRadioBox = $('queue-autoradio-toggle');
        if (autoRadioBox) autoRadioBox.checked = user.autoRadio !== false;
      });
    }

    function toast(message, kind = 'info', opts = {}) {
      const host = $('toast-host');
      if (!host) return;
      const text = String(message || '');
      const key = `${kind}:${text}`;
      // Deduplicate identical active toasts and cap the stack to max 2 visible pills.
      host.querySelectorAll('.toast').forEach(existing => {
        if (existing.dataset?.toastKey === key) existing.remove();
      });
      while (host.children.length >= 2 && host.firstElementChild) {
        host.firstElementChild.remove();
      }
      const fallbackTrack = (kind !== 'error' && opts.showArt !== false && typeof engine !== 'undefined')
        ? (engine.getSnapshot?.()?.track || null)
        : null;
      const trackForArt = opts.track || fallbackTrack;
      const artUrl = opts.artUrl || (trackForArt?.coverArt && client?.coverArtUrl ? client.coverArtUrl(trackForArt.coverArt, 96) : '');
      const el = doc.createElement('div');
      el.dataset.toastKey = key;
      el.className = `toast${kind === 'error' ? ' error' : ''}${artUrl ? ' has-art' : ''}`;
      if (artUrl) {
        const img = doc.createElement('img');
        img.src = artUrl;
        img.alt = '';
        img.className = 'toast-art';
        img.loading = 'eager';
        img.decoding = 'async';
        img.addEventListener('error', () => img.remove());
        el.appendChild(img);
      }
      const span = doc.createElement('span');
      span.className = 'toast-msg';
      span.textContent = text;
      el.appendChild(span);
      if (opts.actionLabel && typeof opts.onAction === 'function') {
        const btn = doc.createElement('button');
        btn.type = 'button';
        btn.className = 'toast-action';
        btn.textContent = opts.actionLabel;
        btn.addEventListener('click', () => {
          opts.onAction();
          el.remove();
        });
        el.appendChild(btn);
      }
      host.appendChild(el);
      const duration = opts.duration || (opts.actionLabel ? 5200 : 3200);
      setTimeout(() => el.remove(), duration);
    }

    function recordUndo(label, restoreFn) {
      ui.lastUndo = {
        label,
        restore: restoreFn,
        expiresAt: Date.now() + 10000,
      };
    }

    function runUndo() {
      if (!ui.lastUndo || Date.now() > ui.lastUndo.expiresAt) return false;
      const entry = ui.lastUndo;
      ui.lastUndo = null;
      entry.restore();
      toast(`Restored ${entry.label}.`);
      return true;
    }

    const engine = root.OctoPlayerEngine.createEngine({
      audio: $('audio-el'),
      audioB: $('audio-deck-b'),
      radioAudio: $('audio-radio'),
      client,
      storage: window.localStorage,
      navigatorObj: window.navigator,
      dsp,
      prefs,
      onChange: renderPlayerChrome,
      onTick: renderPlaybackTick,
      onError: msg => toast(msg, 'error'),
    });

    function playTracksWithUndo(tracks, startIndex = 0, opts = {}) {
      const prev = engine.captureQueueState();
      engine.playTracks(tracks, startIndex);
      const activeTrack = tracks[startIndex] || tracks[0] || null;
      if (prev.queue.length > 1) {
        const prevKey = prev.queue.map(t => t.id).join(',');
        const nextKey = tracks.map(t => t.id).join(',');
        if (prevKey !== nextKey) {
          recordUndo('previous queue', () => engine.restoreQueueState(prev));
          toast(opts.toastMessage || 'Queue replaced.', 'info', {
            track: activeTrack,
            actionLabel: 'Undo',
            onAction: () => runUndo(),
          });
          return true;
        }
      }
      return false;
    }

    function clearQueueWithUndo() {
      const prev = engine.captureQueueState();
      if (!prev.queue.length && !engine.getSnapshot().activeRadio) return;
      engine.clearQueue();
      if (prev.queue.length > 0) {
        recordUndo('cleared queue', () => engine.restoreQueueState(prev));
        toast('Queue cleared.', 'info', {
          actionLabel: 'Undo',
          onAction: () => runUndo(),
        });
      }
    }

    function syncOverlayScrollLock() {
      const locked = !$('modal-backdrop').hidden
        || !$('immersive-view').hidden
        || !$('queue-drawer-backdrop').hidden;
      doc.body.classList.toggle('overlay-open', locked);
    }

    // ── Modal helper (--z-modal) with focus trap & trigger restore ────
    function getFocusable(rootEl) {
      if (!rootEl) return [];
      return Array.from(rootEl.querySelectorAll(
        'button:not([disabled]), a[href], input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])'
      )).filter(el => el.offsetParent !== null || el === doc.activeElement);
    }

    function openModal(title, html, onMount, { wide = false } = {}) {
      if ($('modal-backdrop').hidden) {
        ui.lastModalTrigger = doc.activeElement;
      }
      $('modal-card')?.classList.toggle('modal-wide', Boolean(wide));
      $('modal-title').textContent = title;
      $('modal-body').innerHTML = html;
      $('modal-backdrop').hidden = false;
      syncOverlayScrollLock();
      if (typeof onMount === 'function') onMount($('modal-body'));
      const focusables = getFocusable($('modal-backdrop'));
      if (focusables.length && !$('modal-backdrop').contains(doc.activeElement)) {
        focusables[0].focus();
      }
    }

    function closeModal() {
      $('modal-backdrop').hidden = true;
      $('modal-card')?.classList.remove('modal-wide');
      $('modal-body').innerHTML = '';
      syncOverlayScrollLock();
      if (ui.lastModalTrigger && typeof ui.lastModalTrigger.focus === 'function') {
        try { ui.lastModalTrigger.focus(); } catch { /* ignore */ }
      }
      ui.lastModalTrigger = null;
    }

    // ── Route hash synchronization ────────────────────────────────────
    function pushHash(hashStr) {
      if (typeof window === 'undefined' || !window.location) return;
      const normalized = hashStr.startsWith('#') ? hashStr : `#${hashStr}`;
      if (window.location.hash === normalized) return;
      if (window.location.hash) {
        ui.historyStack.push(window.location.hash);
        if (ui.historyStack.length > 40) ui.historyStack.shift();
      }
      ui.suppressHashChange = true;
      window.location.hash = normalized;
      setTimeout(() => { ui.suppressHashChange = false; }, 0);
    }

    function navigateBack(fallbackTarget) {
      if (ui.historyStack.length > 0) {
        const prevHash = ui.historyStack.pop();
        ui.suppressHashChange = true;
        window.location.hash = prevHash;
        setTimeout(() => { ui.suppressHashChange = false; }, 0);
        openRoute(parseRouteHash(prevHash), { updateHash: false });
        return;
      }
      if (fallbackTarget === 'albums') showAlbums();
      else if (fallbackTarget === 'artists') showArtists();
      else if (fallbackTarget === 'playlists') showPlaylists();
      else if (fallbackTarget === 'explore') showExplore();
      else showHome();
    }

    function openRoute(route, opts = { updateHash: false }) {
      const r = route || { name: 'home' };
      if (r.name === 'albums') return showAlbums(r.sort || ui.albumSort, opts);
      if (r.name === 'album' && r.id) return showAlbumDetail(r.id, opts);
      if (r.name === 'artists') return showArtists(opts);
      if (r.name === 'artist' && r.id) return showArtistDetail(r.id, opts);
      if (r.name === 'playlists') return showPlaylists(opts);
      if (r.name === 'playlist' && r.id) return showPlaylistDetail(r.id, opts);
      if (r.name === 'favorites') return showFavorites(r.tab || ui.favTab, opts);
      if (r.name === 'explore') return showExplore(opts);
      if (r.name === 'genre' && r.genre) return showGenreDetail(r.genre, opts);
      if (r.name === 'search' && r.q) {
        if ($('global-search')) $('global-search').value = r.q;
        if ($('search-clear')) $('search-clear').hidden = false;
        return showSearch(r.q, opts);
      }
      return showHome(opts);
    }

    // ── Art helpers ───────────────────────────────────────────────────
    function artImgTag(coverId, size = 300) {
      const url = client.coverArtUrl(coverId, size);
      if (!url) return '<svg class="ic"><use href="#pi-note"/></svg>';
      return `<img src="${esc(url)}" alt="" loading="lazy" onerror="this.remove()" />`;
    }

    function renderStarButtons(songId, currentRating) {
      const rating = Number(currentRating) || 0;
      let html = '';
      for (let star = 1; star <= 5; star += 1) {
        const filled = star <= rating;
        html += `<button type="button" class="star-btn${filled ? ' filled' : ''}" data-rate-song="${esc(songId)}" data-rate-val="${star}" aria-label="Rate ${star} star${star === 1 ? '' : 's'}">&#9733;</button>`;
      }
      return html;
    }

    function syncTrackRowIndicators(track, isPlaying) {
      doc.querySelectorAll('.track-row[data-song-id]').forEach(row => {
        const active = Boolean(track && row.dataset.songId === track.id);
        row.classList.toggle('is-playing', active);
        row.classList.toggle('is-paused', active && !isPlaying);
        const numEl = row.querySelector('.track-num');
        if (numEl) {
          if (active) {
            if (!numEl.querySelector('.eq-bars')) {
              numEl.innerHTML = '<span class="eq-bars" aria-label="Playing"><i></i><i></i><i></i></span>';
            }
          } else if (numEl.querySelector('.eq-bars')) {
            numEl.textContent = numEl.dataset.trackNum || '';
          }
        }
      });
    }

    function formatSleepBadge(snap) {
      if (!snap || snap.sleepMode === 'off') return '';
      if (snap.sleepMode === 'endOfTrack') return 'End of track';
      if (snap.sleepMode === 'endOfAlbum') return 'End of album';
      const sec = Math.max(0, Number(snap.sleepRemainingSec) || 0);
      return fmtTime(sec);
    }

    // Fast-path ~4 Hz tick updater: touches ONLY seek bars, timers, and lyric highlight (zero DOM rebuilds)
    function renderPlaybackTick(snap) {
      const track = snap.track;
      const radio = snap.activeRadio;
      const hasMedia = Boolean(track || radio);
      const dur = radio ? 0 : Math.max(0, Number(snap.duration) || 0);
      const cur = radio ? 0 : Math.max(0, Number(snap.currentTime) || 0);
      const pct = dur > 0 ? Math.min(100, (cur / dur) * 100) : 0;
      const pctStr = `${pct.toFixed(2)}%`;

      const dockSeek = $('dock-seek');
      if (dockSeek) {
        dockSeek.disabled = !hasMedia || Boolean(radio);
        if (!ui.isSeekingDock) {
          dockSeek.value = String(pct);
          dockSeek.style.setProperty('--range-pct', pctStr);
          if ($('dock-elapsed')) $('dock-elapsed').textContent = radio ? 'LIVE' : fmtTime(cur);
        }
      }
      if ($('dock-duration')) $('dock-duration').textContent = radio ? '' : fmtTime(dur);
      const mobileProg = $('dock-mobile-progress-fill');
      if (mobileProg && !ui.isSeekingDock) mobileProg.style.width = pctStr;

      const immSeek = $('imm-seek');
      if (immSeek) {
        immSeek.disabled = !hasMedia || Boolean(radio);
        if (!ui.isSeekingImm) {
          immSeek.value = String(pct);
          immSeek.style.setProperty('--range-pct', pctStr);
          if ($('imm-elapsed')) $('imm-elapsed').textContent = radio ? 'LIVE' : fmtTime(cur);
        }
      }
      if ($('imm-duration')) $('imm-duration').textContent = radio ? '' : fmtTime(dur);

      const sleepPill = $('dock-sleep-pill');
      const sleepText = $('dock-sleep-text');
      const sleepLabel = formatSleepBadge(snap);
      if (sleepPill && sleepText) {
        sleepPill.hidden = !sleepLabel;
        if (sleepLabel) sleepText.textContent = sleepLabel;
      }

      if (ui.lyrics.synced && !radio) {
        const nextIdx = root.OctoPlayerEngine.findActiveLyricIndex(ui.lyrics.lines, cur);
        if (nextIdx !== ui.activeLyricIdx) {
          ui.activeLyricIdx = nextIdx;
          highlightActiveLyric(nextIdx);
        }
        highlightActiveWords(nextIdx, cur);
      }
    }

    // ── Player Dock, Queue Drawer & Immersive Now Playing ─────────────
    function renderPlayerChrome(snap) {
      const track = snap.track;
      const radio = snap.activeRadio;
      const artId = track ? (track.coverArt || track.albumId || track.id) : '';

      // Dynamic browser tab title
      if (radio) {
        doc.title = `${snap.playing ? '▶ ' : ''}${radio.name} | Octo`;
      } else if (track) {
        const label = [track.title, track.artist].filter(Boolean).join(' · ');
        doc.title = `${snap.playing ? '▶ ' : ''}${label} | Octo`;
      } else {
        doc.title = 'Octo';
      }

      // Announce track change for screen readers
      const announcedId = radio ? `radio:${radio.streamUrl}` : (track ? track.id : '');
      if (announcedId && announcedId !== ui.lastAnnouncedTrackId) {
        ui.lastAnnouncedTrackId = announcedId;
        announce(radio
          ? `Now playing radio: ${radio.name}`
          : `Now playing: ${track.title}${track.artist ? ` by ${track.artist}` : ''}`);
      }

      // Update full-bleed ambient art backdrop & color glow when cover art changes
      if (artId && artId !== ui.lastArtId) {
        ui.lastArtId = artId;
        const ambientUrl = client.coverArtUrl(artId, 240);
        const ambientArt = $('ambient-art');
        if (ambientArt && ambientUrl) {
          ambientArt.style.backgroundImage = `url("${ambientUrl.replace(/"/g, '%22')}")`;
          ambientArt.classList.add('has-art');
        }
        applyAmbientFromImage(doc, ambientUrl);
      }

      // Dock track info
      $('dock-title').textContent = radio ? radio.name : (track ? track.title : 'Nothing playing');
      $('dock-sub').textContent = radio
        ? 'Live Internet Radio'
        : (track ? [track.artist, track.album].filter(Boolean).join(' · ') : 'Pick an album or press Shuffle library');

      const artUrl = artId ? client.coverArtUrl(artId, 160) : '';
      const dockArt = $('dock-art');
      if (artUrl) {
        if (dockArt.dataset.artUrl !== artUrl) {
          dockArt.dataset.artUrl = artUrl;
          dockArt.innerHTML = `<img src="${esc(artUrl)}" alt="" onerror="this.remove()" />`;
        }
      } else if (dockArt.dataset.artUrl) {
        dockArt.dataset.artUrl = '';
        dockArt.innerHTML = '<svg class="ic"><use href="#pi-note"/></svg>';
      }

      // Heart in dock
      const dockHeart = $('dock-heart');
      dockHeart.hidden = !track;
      if (track) {
        const loved = Boolean(track.starred);
        const lovedStr = String(loved);
        if (dockHeart.getAttribute('aria-pressed') !== lovedStr) {
          dockHeart.setAttribute('aria-pressed', lovedStr);
          dockHeart.innerHTML = `<svg class="ic"><use href="#${loved ? 'pi-heart-fill' : 'pi-heart'}"/></svg>`;
        }
      }

      // Play/pause buttons
      const playIconName = snap.playing ? 'pi-pause' : 'pi-play';
      const dockPlay = $('dock-play');
      const immPlay = $('imm-play');
      if (dockPlay.dataset.icon !== playIconName) {
        dockPlay.dataset.icon = playIconName;
        dockPlay.innerHTML = `<svg class="ic"><use href="#${playIconName}"/></svg>`;
        dockPlay.setAttribute('aria-label', snap.playing ? 'Pause' : 'Play');
      }
      if (immPlay.dataset.icon !== playIconName) {
        immPlay.dataset.icon = playIconName;
        immPlay.innerHTML = `<svg class="ic"><use href="#${playIconName}"/></svg>`;
        immPlay.setAttribute('aria-label', snap.playing ? 'Pause' : 'Play');
      }
      dockPlay.setAttribute('aria-busy', String(Boolean(snap.loading)));
      immPlay.setAttribute('aria-busy', String(Boolean(snap.loading)));

      // Shuffle & repeat
      $('dock-shuffle').setAttribute('aria-pressed', String(snap.shuffle));
      $('imm-shuffle').setAttribute('aria-pressed', String(snap.shuffle));
      $('dock-repeat').classList.toggle('is-active', snap.repeat !== 'off');
      $('imm-repeat').classList.toggle('is-active', snap.repeat !== 'off');
      $('dock-repeat-one').hidden = snap.repeat !== 'one';
      const immRepeatOne = $('imm-repeat-one');
      if (immRepeatOne) immRepeatOne.hidden = snap.repeat !== 'one';

      // Progress, sleep pill & active lyrics
      renderPlaybackTick(snap);

      // Playback speed pill
      const speedPill = $('dock-speed-pill');
      const rate = Number(snap.playbackRate) || 1;
      if (speedPill) {
        speedPill.hidden = Math.abs(rate - 1) < 0.01;
        if (!speedPill.hidden) speedPill.textContent = `${rate.toFixed(2).replace(/\.?0+$/, '')}x`;
      }

      // Volume, quality, Signal Path status dot & queue count
      const volVal = snap.muted ? 0 : snap.volume;
      const dockVol = $('dock-volume');
      dockVol.value = String(volVal);
      dockVol.style.setProperty('--range-pct', `${Math.round(volVal * 100)}%`);
      const volIconName = snap.muted || snap.volume === 0 ? 'pi-volume-mute' : 'pi-volume';
      const dockMute = $('dock-mute');
      if (dockMute.dataset.icon !== volIconName) {
        dockMute.dataset.icon = volIconName;
        dockMute.innerHTML = `<svg class="ic"><use href="#${volIconName}"/></svg>`;
      }
      const qLabel = snap.quality?.shortLabel || 'Original';
      const dockQualityLabel = $('dock-quality-label');
      if (dockQualityLabel) dockQualityLabel.textContent = qLabel;
      else $('dock-quality').textContent = qLabel;
      const immQuality = $('imm-quality');
      if (immQuality) immQuality.textContent = qLabel;

      const spDot = $('dock-signal-dot');
      const showSpDot = Boolean(prefs?.getDevice?.().showSignalPath !== false && track && snap.signalPath?.status && snap.signalPath.status !== 'idle');
      if (spDot) {
        spDot.hidden = !showSpDot;
        spDot.className = `sp-dot${showSpDot ? ` is-${snap.signalPath.status}` : ''}`;
      }

      const qBadge = $('dock-queue-count');
      qBadge.hidden = snap.queue.length === 0;
      qBadge.textContent = String(snap.queue.length);

      // Update active row highlight & live equalizer bars only when track or playing state changes
      const rowSig = `${track?.id || ''}:${snap.playing ? 1 : 0}`;
      if (rowSig !== ui.lastRowPlayingSig) {
        ui.lastRowPlayingSig = rowSig;
        syncTrackRowIndicators(track, snap.playing);
      }

      // Immersive view updates
      $('imm-title').textContent = radio ? radio.name : (track ? track.title : 'Nothing playing');
      $('imm-artist').textContent = radio ? 'Live Internet Radio' : (track ? [track.artist, track.album].filter(Boolean).join(' · ') : '');
      const codec = formatCodecBadge(track, snap.streamSpec);
      const immCodec = $('imm-codec-badge');
      immCodec.hidden = !codec;
      immCodec.textContent = codec ? `${snap.signalPath?.statusLabel ? `${snap.signalPath.statusLabel} · ` : ''}${codec}` : '';

      const immArt = $('imm-art');
      const immBgArt = $('imm-bg-art');
      const bigArtUrl = artId ? client.coverArtUrl(artId, 600) : '';
      if (bigArtUrl && immArt.dataset.artUrl !== bigArtUrl) {
        immArt.dataset.artUrl = bigArtUrl;
        immArt.innerHTML = `<img src="${esc(bigArtUrl)}" alt="" onerror="this.remove()" />`;
        if (immBgArt) immBgArt.style.backgroundImage = `url("${bigArtUrl.replace(/"/g, '%22')}")`;
      } else if (!bigArtUrl && immArt.dataset.artUrl) {
        immArt.dataset.artUrl = '';
        immArt.innerHTML = '<svg class="ic"><use href="#pi-note"/></svg>';
        if (immBgArt) immBgArt.style.backgroundImage = '';
      }

      // Only rebuild immersive heart & star rating DOM when track or rating actually changed
      const ratingSig = track ? `${track.id}:${track.starred ? 1 : 0}:${track.userRating || 0}` : '';
      if (ratingSig !== ui.lastRatingSig) {
        ui.lastRatingSig = ratingSig;
        if (track) {
          const loved = Boolean(track.starred);
          $('imm-heart').setAttribute('aria-pressed', String(loved));
          $('imm-heart').innerHTML = `<svg class="ic"><use href="#${loved ? 'pi-heart-fill' : 'pi-heart'}"/></svg>`;
          $('imm-rating').innerHTML = renderStarButtons(track.id, track.userRating);
        } else {
          $('imm-heart').setAttribute('aria-pressed', 'false');
          $('imm-rating').innerHTML = '';
        }
      }

      // Sync lyrics fetch when track changes
      if (track && track.id !== ui.lyricsSongId) {
        loadLyricsForTrack(track.id);
      } else if (!track && ui.lyricsSongId) {
        ui.lyricsSongId = '';
        ui.lyrics = { synced: false, lines: [] };
        renderLyricsPanel();
      }

      // Rebuild queue lists ONLY when queue structure, history, or current index changes
      const queueSig = `${ui.queueTab}:${snap.index}:${snap.queue.length}:${snap.history?.length || 0}:${snap.queue.map(t => t.id).join(',')}`;
      if (queueSig !== ui.lastQueueSig) {
        ui.lastQueueSig = queueSig;
        if (!$('queue-drawer-backdrop').hidden) renderQueueList($('queue-drawer-list'), snap);
        if (!$('immersive-view').hidden && ui.immTab === 'queue') renderQueueList($('imm-queue-panel'), snap, true);
      }
    }

    async function loadLyricsForTrack(songId) {
      ui.lyricsSongId = songId;
      ui.activeLyricIdx = -1;
      ui.lyrics = { synced: false, lines: [] };
      $('imm-lyrics-panel').innerHTML = '<div class="lyrics-empty">Loading lyrics…</div>';
      const structured = await client.getLyricsBySongId(songId).catch(() => []);
      if (ui.lyricsSongId !== songId) return;
      ui.lyrics = root.OctoPlayerEngine.normalizeStructuredLyrics(structured);
      renderLyricsPanel();
    }

    function renderLyricsPanel() {
      const panel = $('imm-lyrics-panel');
      if (!ui.lyrics.lines.length) {
        panel.innerHTML = '<div class="lyrics-empty">No lyrics available for this track.</div>';
        return;
      }
      panel.innerHTML = ui.lyrics.lines.map((line, i) => {
        const body = Array.isArray(line.words) && line.words.length > 0
          ? line.words.map((w, wi) => `<span class="lyric-word" data-word-idx="${wi}" data-word-time="${w.time}">${esc(w.text)}</span>`).join(' ')
          : esc(line.text || '♪');
        return `<div class="lyric-line${ui.lyrics.synced ? ' is-synced' : ''}" data-lyric-idx="${i}"${line.time !== null ? ` data-lyric-time="${line.time}"` : ''}>${body}</div>`;
      }).join('');
    }

    function highlightActiveLyric(idx) {
      const panel = $('imm-lyrics-panel');
      if (!panel) return;
      panel.querySelectorAll('.lyric-line.is-active').forEach(el => el.classList.remove('is-active'));
      if (idx < 0) return;
      const active = panel.querySelector(`.lyric-line[data-lyric-idx="${idx}"]`);
      if (!active) return;
      active.classList.add('is-active');
      if (prefs?.getUser?.().lyricsAutoScroll === false) return;
      // Scroll ONLY inside .imm-right so mobile's outer .immersive container never pushes #imm-close off-screen.
      if ($('immersive-view').hidden || ui.immTab !== 'lyrics') return;
      const scroller = panel.closest('.imm-right') || panel;
      if (typeof scroller.scrollTo === 'function' && scroller.scrollHeight > scroller.clientHeight + 8) {
        const targetTop = active.offsetTop - (scroller.clientHeight / 2) + (active.clientHeight / 2);
        scroller.scrollTo({ top: Math.max(0, targetTop), behavior: 'smooth' });
      }
    }

    function highlightActiveWords(lineIdx, curSec) {
      if (lineIdx < 0) return;
      const line = ui.lyrics.lines[lineIdx];
      if (!line || !Array.isArray(line.words) || !line.words.length) return;
      const lineEl = $('imm-lyrics-panel')?.querySelector(`.lyric-line[data-lyric-idx="${lineIdx}"]`);
      if (!lineEl) return;
      lineEl.querySelectorAll('.lyric-word').forEach(wEl => {
        const wt = Number(wEl.dataset.wordTime || 0);
        wEl.classList.toggle('is-spoken', wt <= curSec + 0.08);
      });
    }

    function renderQueueList(container, snap, forceUpNext = false) {
      const showHistory = !forceUpNext && ui.queueTab === 'history';
      if (!forceUpNext) {
        const titleEl = $('queue-drawer-title');
        if (titleEl) titleEl.textContent = showHistory ? 'Recently Played' : 'Up Next';
        const saveBtn = $('queue-save-btn');
        if (saveBtn) saveBtn.hidden = showHistory;
        const subText = showHistory
          ? `${(snap.history || []).length} recently played`
          : `${snap.queue.length} ${snap.queue.length === 1 ? 'track' : 'tracks'} in queue`;
        $('queue-drawer-sub').textContent = subText;
        const autoRadioBox = $('queue-autoradio-toggle');
        if (autoRadioBox) autoRadioBox.checked = prefs?.getUser?.().autoRadio !== false;
      }

      if (showHistory) {
        const hist = snap.history || [];
        if (!hist.length) {
          container.innerHTML = '<div class="state-card"><h3>No session history yet</h3><p>Tracks you finish or skip appear here for quick replay.</p></div>';
          return;
        }
        container.innerHTML = hist.map((t, i) => `
          <div class="q-item" data-h-play="${i}" tabindex="0" role="button">
            <div class="track-thumb">${artImgTag(t.coverArt || t.albumId || t.id, 96)}</div>
            <div class="q-item-meta">
              <div class="q-item-title">${esc(t.title)}</div>
              <div class="q-item-sub">${esc([t.artist, t.album].filter(Boolean).join(' · '))}</div>
            </div>
            <span class="time-label">${esc(fmtTime(t.duration))}</span>
          </div>`).join('');
        return;
      }

      if (!snap.queue.length) {
        container.innerHTML = '<div class="state-card"><h3>Queue is empty</h3><p>Start an album, playlist, or press Shuffle library.</p></div>';
        return;
      }
      container.innerHTML = snap.queue.map((t, i) => `
        <div class="q-item${i === snap.index ? ' is-current' : ''}" data-q-jump="${i}" tabindex="0" role="button">
          <div class="track-thumb">${artImgTag(t.coverArt || t.albumId || t.id, 96)}</div>
          <div class="q-item-meta">
            <div class="q-item-title">${esc(t.title)}${t.autoRadio ? '<span class="q-autoradio-tag">Radio</span>' : ''}</div>
            <div class="q-item-sub">${esc([t.artist, t.album].filter(Boolean).join(' · '))}</div>
          </div>
          <span class="time-label">${esc(fmtTime(t.duration))}</span>
          <div class="q-reorder-btns">
            <button type="button" class="icon-btn-sm" data-q-up="${i}" ${i === 0 ? 'disabled' : ''} aria-label="Move up" title="Move up (Alt+Up)">
              <svg class="ic"><use href="#pi-chev-up"/></svg>
            </button>
            <button type="button" class="icon-btn-sm" data-q-down="${i}" ${i === snap.queue.length - 1 ? 'disabled' : ''} aria-label="Move down" title="Move down (Alt+Down)">
              <svg class="ic"><use href="#pi-chev-down"/></svg>
            </button>
          </div>
          <button type="button" class="icon-btn-sm" data-q-remove="${i}" aria-label="Remove from queue" title="Remove">
            <svg class="ic"><use href="#pi-close"/></svg>
          </button>
        </div>`).join('');
    }

    // ── Reusable Renderers ────────────────────────────────────────────
    function albumCardHtml(album) {
      const art = artImgTag(album.coverArt || album.id, 360);
      const sub = [album.artist, album.year ? String(album.year) : ''].filter(Boolean).join(' · ');
      return `
        <article class="album-card" data-open-album="${esc(album.id)}" tabindex="0" role="button">
          <div class="album-art-box">
            ${art}
            <span class="album-art-scrim" aria-hidden="true"></span>
            <button type="button" class="album-card-play" data-play-album="${esc(album.id)}" aria-label="Play ${esc(album.name || album.title)}">
              <svg class="ic"><use href="#pi-play"/></svg>
            </button>
          </div>
          <div class="album-card-title">${esc(album.name || album.title || 'Untitled Album')}</div>
          <div class="album-card-sub">${esc(sub || 'Unknown artist')}</div>
        </article>`;
    }

    function artistCardHtml(artist, { showAlbumCount = true } = {}) {
      const count = Number(artist.albumCount || 0);
      return `
        <article class="artist-card" data-open-artist="${esc(artist.id)}" tabindex="0" role="button">
          <div class="artist-avatar">${artist.coverArt ? artImgTag(artist.coverArt, 240) : esc(initials(artist.name))}</div>
          <div class="album-card-title">${esc(artist.name)}</div>
          ${showAlbumCount && artist.albumCount !== undefined ? `<div class="album-card-sub">${esc(count)} ${count === 1 ? 'album' : 'albums'}</div>` : ''}
        </article>`;
    }

    function trackRowHtml(song, idx, { showThumb = false, showNumber = true, hideAlbum = false, useListIndex = false } = {}) {
      const snap = engine.getSnapshot();
      const playingId = snap.track?.id;
      const isPlaying = playingId === song.id;
      const loved = Boolean(song.starred);
      const sub = hideAlbum
        ? (song.artist || '')
        : [song.artist, song.album].filter(Boolean).join(' · ');
      const rawNum = useListIndex ? String(idx + 1) : String(song.track || (idx + 1));
      const numCell = isPlaying
        ? '<span class="eq-bars" aria-label="Playing"><i></i><i></i><i></i></span>'
        : esc(rawNum);
      return `
        <div class="track-row${isPlaying ? ' is-playing' : ''}${isPlaying && !snap.playing ? ' is-paused' : ''}" data-song-id="${esc(song.id)}" data-song-idx="${idx}" tabindex="0" role="button">
          ${showNumber ? `<span class="track-num" data-track-num="${esc(rawNum)}">${numCell}</span>` : ''}
          ${showThumb ? `<div class="track-thumb">${artImgTag(song.coverArt || song.albumId || song.id, 96)}</div>` : ''}
          <div class="track-main">
            <div class="track-title">${esc(song.title || 'Untitled')}</div>
            ${sub ? `<div class="track-sub">${esc(sub)}</div>` : ''}
          </div>
          <div class="track-tools">
            <div class="star-rating">${renderStarButtons(song.id, song.userRating)}</div>
            <button type="button" class="icon-btn-sm${loved ? ' is-active' : ''}" data-toggle-star="${esc(song.id)}" aria-pressed="${loved}" aria-label="Love track" title="Love">
              <svg class="ic"><use href="#${loved ? 'pi-heart-fill' : 'pi-heart'}"/></svg>
            </button>
            <button type="button" class="icon-btn-sm" data-add-to-pl="${esc(song.id)}" aria-label="Add to playlist" title="Add to playlist">
              <svg class="ic"><use href="#pi-plus"/></svg>
            </button>
            <button type="button" class="icon-btn-sm" data-play-next="${idx}" aria-label="Play next" title="Play next">
              <svg class="ic"><use href="#pi-queue"/></svg>
            </button>
          </div>
          <span class="track-dur">${esc(fmtTime(song.duration))}</span>
        </div>`;
    }

    function setNavActive(viewName) {
      if (viewName === 'search') {
        doc.querySelectorAll('.nav-item, .mobile-tab').forEach(btn => btn.classList.remove('active'));
        return;
      }
      const topLevel = ['home', 'albums', 'artists', 'playlists', 'favorites', 'explore'].includes(viewName)
        ? viewName : ui.view;
      doc.querySelectorAll('.nav-item, .mobile-tab').forEach(btn => {
        btn.classList.toggle('active', btn.dataset.view === topLevel);
      });
    }

    function setLoading(label = 'Loading…') {
      $('main-stage').innerHTML = `<div class="state-card"><h3>${esc(label)}</h3><p>Talking to your Octo library.</p></div>`;
    }

    function setError(message, onRetry = null) {
      $('main-stage').innerHTML = `
        <div class="state-card">
          <h3>Could not load view</h3>
          <p>${esc(message)}</p>
          ${onRetry ? '<button type="button" class="btn btn-primary" id="btn-retry-stage">Try again</button>' : ''}
        </div>`;
      if (onRetry) {
        $('btn-retry-stage')?.addEventListener('click', onRetry);
      }
    }

    // ── Sidebar Playlists Refresh ─────────────────────────────────────
    async function refreshSidebarPlaylists() {
      const list = await client.getPlaylists().catch(() => []);
      ui.playlists = list;
      const box = $('sidebar-playlist-list');
      if (!box) return;
      if (!list.length) {
        box.innerHTML = '<div style="padding:8px 10px;font-size:12px;color:var(--ink-2)">No playlists yet</div>';
        return;
      }
      box.innerHTML = list.map(pl => `
        <button type="button" class="sidebar-pl-btn" data-open-playlist="${esc(pl.id)}">
          <span>${esc(pl.name)}</span>
          <span class="sidebar-pl-count">${esc(pl.songCount || 0)}</span>
        </button>`).join('');
    }

    // ── Views ─────────────────────────────────────────────────────────
    async function showHome({ updateHash = true } = {}) {
      const nonce = ++ui.viewNonce;
      ui.view = 'home';
      if (updateHash) pushHash('#/home');
      setNavActive('home');
      setLoading('Loading your library…');
      try {
        const [newest, recent, frequent] = await Promise.all([
          client.getAlbumList2('newest', 12),
          client.getAlbumList2('recent', 12),
          client.getAlbumList2('frequent', 12),
        ]);
        if (nonce !== ui.viewNonce) return;
        const user = client.getSession()?.username || '';
        const greet = `${greetingForHour(new Date().getHours())}${user ? `, ${user}` : ''}`;

        let html = `
          <header class="page-head">
            <div>
              <h1>${esc(greet)}</h1>
              <p>Your personal music library, served directly by Octo.</p>
            </div>
          </header>`;

        const renderShelf = (title, subtitle, albums, sortKey, barClass = '') => {
          if (!albums.length) return '';
          return `
            <section class="shelf">
              <div class="shelf-head">
                <div class="shelf-head-left">
                  <div class="shelf-title-row">
                    <span class="shelf-bar${barClass ? ` ${barClass}` : ''}" aria-hidden="true"></span>
                    <h2>${esc(title)}</h2>
                  </div>
                  <div class="shelf-sub">${esc(subtitle)}</div>
                </div>
                <button type="button" class="shelf-link" data-open-albums-sort="${esc(sortKey)}">See all</button>
              </div>
              <div class="carousel-wrap">
                <button type="button" class="carousel-arrow prev" data-carousel-dir="-1" aria-label="Scroll left">
                  <svg class="ic"><use href="#pi-chev-left"/></svg>
                </button>
                <div class="carousel-track">${albums.slice(0, 12).map(albumCardHtml).join('')}</div>
                <button type="button" class="carousel-arrow next" data-carousel-dir="1" aria-label="Scroll right">
                  <svg class="ic"><use href="#pi-chev-right"/></svg>
                </button>
              </div>
            </section>`;
        };

        const shelves = [
          renderShelf('Recently added', 'Fresh arrivals in your library', newest, 'newest', ''),
          renderShelf('Jump back in', 'Albums you were listening to', recent, 'recent', 'bar-sky'),
          renderShelf('Most played', 'Your heavy rotation favorites', frequent, 'frequent', 'bar-amber'),
        ].filter(Boolean).join('');

        if (!shelves) {
          html += `
            <div class="state-card">
              <h3>Your library is ready for music</h3>
              <p>Point Octo at your music folder in the Admin Dashboard and run a scan to populate your albums and tracks.</p>
              <a class="btn btn-primary" href="/admin">Open Admin Dashboard</a>
            </div>`;
        } else {
          html += shelves;
        }
        $('main-stage').innerHTML = html;
      } catch (err) {
        if (nonce !== ui.viewNonce) return;
        setError(err.message, () => showHome({ updateHash: false }));
      }
    }

    async function showAlbums(sort = ui.albumSort, { updateHash = true, append = false } = {}) {
      const nonce = append ? ui.viewNonce : ++ui.viewNonce;
      ui.view = 'albums';
      ui.albumSort = sort || 'newest';
      if (!append) {
        ui.albumOffset = 0;
        ui.albumsLoaded = [];
        if (updateHash) pushHash(`#/albums?sort=${encodeURIComponent(ui.albumSort)}`);
        setNavActive('albums');
        setLoading('Loading albums…');
      }
      const sorts = [
        { key: 'newest', label: 'Recently added' },
        { key: 'recent', label: 'Recently played' },
        { key: 'frequent', label: 'Most played' },
        { key: 'alphabeticalByName', label: 'A to Z' },
        { key: 'starred', label: 'Favorites' },
        { key: 'random', label: 'Random' },
      ];
      try {
        const batch = await client.getAlbumList2(ui.albumSort, ALBUMS_PAGE_SIZE, ui.albumOffset);
        if (nonce !== ui.viewNonce) return;
        ui.albumsLoaded = append ? ui.albumsLoaded.concat(batch) : batch;
        ui.albumOffset = ui.albumsLoaded.length;
        const hasMore = batch.length === ALBUMS_PAGE_SIZE && ui.albumSort !== 'random';
        const pills = sorts.map(s => (
          `<button type="button" class="pill${s.key === ui.albumSort ? ' active' : ''}" data-album-sort="${esc(s.key)}">${esc(s.label)}</button>`
        )).join('');
        $('main-stage').innerHTML = `
          <header class="page-head">
            <div><h1>Albums</h1><p>${ui.albumsLoaded.length}${hasMore ? '+' : ''} ${ui.albumsLoaded.length === 1 ? 'album' : 'albums'}</p></div>
          </header>
          <div class="pill-bar">${pills}</div>
          ${ui.albumsLoaded.length
            ? `<div class="album-grid">${ui.albumsLoaded.map(albumCardHtml).join('')}</div>
               ${hasMore ? '<div style="display:flex;justify-content:center;margin-top:26px"><button type="button" class="btn btn-ghost" id="btn-load-more-albums">Load more albums</button></div>' : ''}`
            : '<div class="state-card"><h3>No albums here yet</h3><p>Try another filter or scan your library folder.</p></div>'}`;
      } catch (err) {
        if (nonce !== ui.viewNonce) return;
        setError(err.message, () => showAlbums(ui.albumSort, { updateHash: false }));
      }
    }

    async function showAlbumDetail(albumId, { updateHash = true } = {}) {
      const nonce = ++ui.viewNonce;
      ui.view = 'album';
      if (updateHash) pushHash(`#/album/${encodeURIComponent(albumId)}`);
      setLoading('Loading album…');
      try {
        const album = await client.getAlbum(albumId);
        if (nonce !== ui.viewNonce) return;
        if (!album) { setError('Album not found.'); return; }
        const songs = album.song || [];
        ui.detailSongs = songs;
        const totalDur = songs.reduce((acc, s) => acc + (Number(s.duration) || 0), 0);
        const firstCodec = formatCodecBadge(songs[0]);
        const artId = album.coverArt || album.id;
        applyAmbientFromImage(doc, client.coverArtUrl(artId, 160));

        // Group by disc number if multi-disc
        const discs = new Set(songs.map(s => Number(s.discNumber) || 1));
        const multiDisc = discs.size > 1;
        let lastDisc = null;
        const rows = songs.map((s, idx) => {
          let prefix = '';
          const d = Number(s.discNumber) || 1;
          if (multiDisc && d !== lastDisc) {
            lastDisc = d;
            prefix = `<div class="disc-header">Disc ${d}</div>`;
          }
          return prefix + trackRowHtml(s, idx, { showThumb: false, showNumber: true, hideAlbum: true, useListIndex: false });
        }).join('');

        const heroArtUrl = client.coverArtUrl(artId, 500);
        const heroBg = heroArtUrl ? `<div class="detail-hero-bg" style="background-image:url('${esc(heroArtUrl)}')" aria-hidden="true"></div>` : '';
        $('main-stage').innerHTML = `
          <button type="button" class="back-btn" data-go-back="albums"><svg class="ic"><use href="#pi-back"/></svg>Back</button>
          <section class="detail-hero">
            ${heroBg}
            <div class="detail-art">${artImgTag(artId, 500)}</div>
            <div class="detail-info">
              <div class="detail-eyebrow">Album</div>
              <h1>${esc(album.name || album.title)}</h1>
              <div class="detail-meta">
                ${album.artistId
                  ? `<button type="button" class="shelf-link" style="color:var(--ink);font-weight:650;font-size:15px" data-open-artist="${esc(album.artistId)}">${esc(album.artist)}</button>`
                  : `<strong>${esc(album.artist || 'Unknown artist')}</strong>`}
                ${album.year ? `<span class="meta-chip">${esc(album.year)}</span>` : ''}
                ${album.genre ? `<span class="meta-chip">${esc(album.genre)}</span>` : ''}
                <span class="meta-chip">${songs.length} ${songs.length === 1 ? 'track' : 'tracks'} · ${esc(fmtTotalDuration(totalDur))}</span>
                ${firstCodec ? `<span class="meta-chip badge-format">${esc(firstCodec)}</span>` : ''}
              </div>
              <div class="detail-actions">
                <button type="button" class="btn btn-primary" data-play-detail="0"><svg class="ic"><use href="#pi-play"/></svg>Play</button>
                <button type="button" class="btn btn-ghost" data-shuffle-detail="1"><svg class="ic"><use href="#pi-shuffle"/></svg>Shuffle</button>
                <button type="button" class="btn btn-ghost" data-enqueue-detail="1"><svg class="ic"><use href="#pi-queue"/></svg>Queue</button>
                ${ui.userProfile?.shareRole !== false ? `<button type="button" class="btn btn-ghost" data-share-detail="${esc(album.name || 'Shared Album')}"><svg class="ic"><use href="#pi-share"/></svg>Share</button>` : ''}
              </div>
            </div>
          </section>
          <section class="track-table">${rows || '<div class="state-card"><h3>No tracks</h3></div>'}</section>`;
      } catch (err) {
        if (nonce !== ui.viewNonce) return;
        setError(err.message, () => showAlbumDetail(albumId, { updateHash: false }));
      }
    }

    async function showArtists({ updateHash = true } = {}) {
      const nonce = ++ui.viewNonce;
      ui.view = 'artists';
      if (updateHash) pushHash('#/artists');
      setNavActive('artists');
      setLoading('Loading artists…');
      try {
        const artists = await client.getArtists();
        if (nonce !== ui.viewNonce) return;
        $('main-stage').innerHTML = `
          <header class="page-head">
            <div><h1>Artists</h1><p>${artists.length} ${artists.length === 1 ? 'artist' : 'artists'}</p></div>
          </header>
          ${artists.length
            ? `<div class="artist-grid">${artists.map(a => artistCardHtml(a)).join('')}</div>`
            : '<div class="state-card"><h3>No artists found</h3><p>Scan your library folder in the Admin Dashboard.</p></div>'}`;
      } catch (err) {
        if (nonce !== ui.viewNonce) return;
        setError(err.message, () => showArtists({ updateHash: false }));
      }
    }

    async function showArtistDetail(artistId, { updateHash = true } = {}) {
      const nonce = ++ui.viewNonce;
      ui.view = 'artist';
      if (updateHash) pushHash(`#/artist/${encodeURIComponent(artistId)}`);
      setLoading('Loading artist…');
      try {
        const artist = await client.getArtist(artistId);
        if (nonce !== ui.viewNonce) return;
        if (!artist) { setError('Artist not found.'); return; }
        const albums = artist.album || [];
        const artistArtUrl = artist.coverArt ? client.coverArtUrl(artist.coverArt, 400) : '';
        const artistHeroBg = artistArtUrl ? `<div class="detail-hero-bg" style="background-image:url('${esc(artistArtUrl)}')" aria-hidden="true"></div>` : '';
        $('main-stage').innerHTML = `
          <button type="button" class="back-btn" data-go-back="artists"><svg class="ic"><use href="#pi-back"/></svg>Back</button>
          <section class="detail-hero">
            ${artistHeroBg}
            <div class="detail-art" style="border-radius:50%">${artist.coverArt ? artImgTag(artist.coverArt, 400) : `<span style="font-size:56px;font-weight:800">${esc(initials(artist.name))}</span>`}</div>
            <div class="detail-info">
              <div class="detail-eyebrow">Artist</div>
              <h1>${esc(artist.name)}</h1>
              <div class="detail-meta"><span class="meta-chip">${albums.length} ${albums.length === 1 ? 'album' : 'albums'}</span></div>
            </div>
          </section>
          <section class="shelf">
            <div class="shelf-head"><h2>Discography</h2></div>
            <div class="album-grid">${albums.map(albumCardHtml).join('')}</div>
          </section>`;
      } catch (err) {
        if (nonce !== ui.viewNonce) return;
        setError(err.message, () => showArtistDetail(artistId, { updateHash: false }));
      }
    }

    async function showPlaylists({ updateHash = true } = {}) {
      const nonce = ++ui.viewNonce;
      ui.view = 'playlists';
      if (updateHash) pushHash('#/playlists');
      setNavActive('playlists');
      setLoading('Loading playlists…');
      try {
        await refreshSidebarPlaylists();
        if (nonce !== ui.viewNonce) return;
        const list = ui.playlists;
        $('main-stage').innerHTML = `
          <header class="page-head">
            <div><h1>Playlists</h1><p>Manual and smart playlists synced across all your Subsonic apps.</p></div>
            <button type="button" class="btn btn-primary" id="btn-create-playlist"><svg class="ic"><use href="#pi-plus"/></svg>New playlist</button>
          </header>
          ${list.length
            ? `<div class="album-grid">${list.map(pl => `
                <article class="album-card" data-open-playlist="${esc(pl.id)}" tabindex="0" role="button">
                  <div class="album-art-box">${pl.coverArt ? artImgTag(pl.coverArt, 320) : '<svg class="ic" style="width:42px;height:42px"><use href="#pi-playlist"/></svg>'}</div>
                  <div class="album-card-title">${esc(pl.name)}</div>
                  <div class="album-card-sub">${esc(pl.songCount || 0)} ${(pl.songCount || 0) === 1 ? 'track' : 'tracks'} · ${esc(fmtTotalDuration(pl.duration))}</div>
                </article>`).join('')}</div>`
            : '<div class="state-card"><h3>No playlists yet</h3><p>Create a playlist here or build auto-updating smart playlists in the Admin Dashboard.</p></div>'}`;
      } catch (err) {
        if (nonce !== ui.viewNonce) return;
        setError(err.message, () => showPlaylists({ updateHash: false }));
      }
    }

    async function showPlaylistDetail(playlistId, { updateHash = true } = {}) {
      const nonce = ++ui.viewNonce;
      ui.view = 'playlist';
      if (updateHash) pushHash(`#/playlist/${encodeURIComponent(playlistId)}`);
      setLoading('Loading playlist…');
      try {
        const pl = await client.getPlaylist(playlistId);
        if (nonce !== ui.viewNonce) return;
        if (!pl) { setError('Playlist not found.'); return; }
        const songs = pl.entry || [];
        ui.detailSongs = songs;
        const rows = songs.map((s, idx) => trackRowHtml(s, idx, { showThumb: true, showNumber: true, useListIndex: true })).join('');
        const plArtUrl = pl.coverArt ? client.coverArtUrl(pl.coverArt, 400) : '';
        const plHeroBg = plArtUrl ? `<div class="detail-hero-bg" style="background-image:url('${esc(plArtUrl)}')" aria-hidden="true"></div>` : '';
        $('main-stage').innerHTML = `
          <button type="button" class="back-btn" data-go-back="playlists"><svg class="ic"><use href="#pi-back"/></svg>Back</button>
          <section class="detail-hero">
            ${plHeroBg}
            <div class="detail-art">${pl.coverArt ? artImgTag(pl.coverArt, 400) : '<svg class="ic" style="width:56px;height:56px"><use href="#pi-playlist"/></svg>'}</div>
            <div class="detail-info">
              <div class="detail-eyebrow">Playlist${pl.owner ? ` · ${esc(pl.owner)}` : ''}</div>
              <h1>${esc(pl.name)}</h1>
              ${pl.comment ? `<p style="margin:0;color:var(--ink-1)">${esc(pl.comment)}</p>` : ''}
              <div class="detail-meta">
                <span class="meta-chip">${songs.length} ${songs.length === 1 ? 'track' : 'tracks'}</span>
                <span class="meta-chip">${esc(fmtTotalDuration(pl.duration))}</span>
              </div>
              <div class="detail-actions">
                <button type="button" class="btn btn-primary" data-play-detail="0"><svg class="ic"><use href="#pi-play"/></svg>Play</button>
                <button type="button" class="btn btn-ghost" data-shuffle-detail="1"><svg class="ic"><use href="#pi-shuffle"/></svg>Shuffle</button>
                ${ui.userProfile?.shareRole !== false ? `<button type="button" class="btn btn-ghost" data-share-detail="${esc(pl.name)}"><svg class="ic"><use href="#pi-share"/></svg>Share</button>` : ''}
                <button type="button" class="btn btn-danger" data-delete-playlist="${esc(pl.id)}" data-delete-playlist-name="${esc(pl.name)}">Delete</button>
              </div>
            </div>
          </section>
          <section class="track-table">${rows || '<div class="state-card"><h3>This playlist has no tracks yet</h3></div>'}</section>`;
      } catch (err) {
        if (nonce !== ui.viewNonce) return;
        setError(err.message, () => showPlaylistDetail(playlistId, { updateHash: false }));
      }
    }

    async function showFavorites(tab = ui.favTab, { updateHash = true } = {}) {
      const nonce = ++ui.viewNonce;
      ui.view = 'favorites';
      ui.favTab = tab || 'songs';
      if (updateHash) pushHash(`#/favorites?tab=${encodeURIComponent(ui.favTab)}`);
      setNavActive('favorites');
      setLoading('Loading favorites…');
      try {
        const fav = await client.getStarred2();
        if (nonce !== ui.viewNonce) return;
        ui.detailSongs = fav.songs;
        const pills = [
          { key: 'songs', label: `Tracks (${fav.songs.length})` },
          { key: 'albums', label: `Albums (${fav.albums.length})` },
          { key: 'artists', label: `Artists (${fav.artists.length})` },
        ].map(t => `<button type="button" class="pill${t.key === ui.favTab ? ' active' : ''}" data-fav-tab="${t.key}">${esc(t.label)}</button>`).join('');

        let content = '';
        if (ui.favTab === 'songs') {
          content = fav.songs.length
            ? `<section class="track-table">${fav.songs.map((s, i) => trackRowHtml(s, i, { showThumb: true, showNumber: true, useListIndex: true })).join('')}</section>`
            : '<div class="state-card"><h3>No loved tracks yet</h3><p>Tap the heart icon on any track while listening to save it here.</p></div>';
        } else if (ui.favTab === 'albums') {
          content = fav.albums.length
            ? `<div class="album-grid">${fav.albums.map(albumCardHtml).join('')}</div>`
            : '<div class="state-card"><h3>No loved albums yet</h3></div>';
        } else {
          content = fav.artists.length
            ? `<div class="artist-grid">${fav.artists.map(a => artistCardHtml(a, { showAlbumCount: false })).join('')}</div>`
            : '<div class="state-card"><h3>No loved artists yet</h3></div>';
        }

        $('main-stage').innerHTML = `
          <header class="page-head">
            <div><h1>Favorites</h1><p>Music you have hearted across Octo and your Subsonic apps.</p></div>
            ${ui.favTab === 'songs' && fav.songs.length ? '<button type="button" class="btn btn-primary" data-play-detail="0"><svg class="ic"><use href="#pi-play"/></svg>Play all</button>' : ''}
          </header>
          <div class="pill-bar">${pills}</div>
          ${content}`;
      } catch (err) {
        if (nonce !== ui.viewNonce) return;
        setError(err.message, () => showFavorites(ui.favTab, { updateHash: false }));
      }
    }

    async function showExplore({ updateHash = true } = {}) {
      const nonce = ++ui.viewNonce;
      ui.view = 'explore';
      if (updateHash) pushHash('#/explore');
      setNavActive('explore');
      setLoading('Loading genres and radio…');
      try {
        const [genres, stations] = await Promise.all([
          client.getGenres().catch(() => []),
          client.getInternetRadioStations().catch(() => []),
        ]);
        if (nonce !== ui.viewNonce) return;
        const liveUrl = engine.getSnapshot().activeRadio?.streamUrl;
        ui.radioStations.clear();
        stations.forEach((st, idx) => {
          const key = String(st.id || `radio-${idx}`);
          ui.radioStations.set(key, st);
        });
        $('main-stage').innerHTML = `
          <header class="page-head">
            <div><h1>Genres &amp; Radio</h1><p>Explore your library by genre or tune in to saved internet radio streams.</p></div>
          </header>
          <section class="shelf">
            <div class="shelf-head"><h2>Internet Radio</h2></div>
            ${stations.length
              ? `<div class="radio-grid">${stations.map((st, idx) => {
                  const key = String(st.id || `radio-${idx}`);
                  return `
                  <div class="radio-card${liveUrl === st.streamUrl ? ' is-live' : ''}">
                    <div class="radio-info">
                      <div class="radio-name">${esc(st.name)}</div>
                      <div class="radio-sub">${esc(st.homePageUrl || st.streamUrl)}</div>
                    </div>
                    <button type="button" class="btn btn-primary btn-sm" data-play-radio-id="${esc(key)}">Listen</button>
                  </div>`;
                }).join('')}</div>`
              : '<div class="state-card"><h3>No radio stations saved</h3><p>Add internet radio streams from any OpenSubsonic app to listen here.</p></div>'}
          </section>
          <section class="shelf">
            <div class="shelf-head"><h2>Genres</h2></div>
            ${genres.length
              ? `<div class="genre-cloud">${genres.map(g => `
                  <button type="button" class="genre-chip" data-open-genre="${esc(g.value)}">
                    <span>${esc(g.value)}</span>
                    <span class="genre-count">${esc(g.songCount || 0)}</span>
                  </button>`).join('')}</div>`
              : '<div class="state-card"><h3>No genres indexed yet</h3></div>'}
          </section>`;
      } catch (err) {
        if (nonce !== ui.viewNonce) return;
        setError(err.message, () => showExplore({ updateHash: false }));
      }
    }

    async function showGenreDetail(genre, { updateHash = true } = {}) {
      const nonce = ++ui.viewNonce;
      ui.view = 'genre';
      if (updateHash) pushHash(`#/genre/${encodeURIComponent(genre)}`);
      setLoading(`Loading ${genre}…`);
      try {
        const songs = await client.getSongsByGenre(genre, 100);
        if (nonce !== ui.viewNonce) return;
        ui.detailSongs = songs;
        $('main-stage').innerHTML = `
          <button type="button" class="back-btn" data-go-back="explore"><svg class="ic"><use href="#pi-back"/></svg>Back</button>
          <header class="page-head">
            <div><h1>${esc(genre)}</h1><p>${songs.length} ${songs.length === 1 ? 'track' : 'tracks'}</p></div>
            ${songs.length ? '<button type="button" class="btn btn-primary" data-play-detail="0"><svg class="ic"><use href="#pi-play"/></svg>Play genre</button>' : ''}
          </header>
          <section class="track-table">${songs.map((s, i) => trackRowHtml(s, i, { showThumb: true, showNumber: true, useListIndex: true })).join('') || '<div class="state-card"><h3>No tracks in this genre</h3></div>'}</section>`;
      } catch (err) {
        if (nonce !== ui.viewNonce) return;
        setError(err.message, () => showGenreDetail(genre, { updateHash: false }));
      }
    }

    async function showSearch(query, { updateHash = true } = {}) {
      const nonce = ++ui.viewNonce;
      ui.view = 'search';
      ui.searchQuery = query;
      if (updateHash) pushHash(`#/search?q=${encodeURIComponent(query)}`);
      setNavActive('search');
      setLoading(`Searching for "${query}"…`);
      try {
        const res = await client.search3(query);
        if (nonce !== ui.viewNonce) return;
        ui.detailSongs = res.songs;
        const empty = !res.artists.length && !res.albums.length && !res.songs.length;
        $('main-stage').innerHTML = `
          <header class="page-head">
            <div><h1>Search</h1><p>Results for "${esc(query)}"</p></div>
          </header>
          ${empty ? '<div class="state-card"><h3>No matches found</h3><p>Try a different artist, album, or track title.</p></div>' : ''}
          ${res.albums.length ? `<section class="shelf"><div class="shelf-head"><h2>Albums</h2></div><div class="album-grid">${res.albums.map(albumCardHtml).join('')}</div></section>` : ''}
          ${res.artists.length ? `<section class="shelf"><div class="shelf-head"><h2>Artists</h2></div><div class="artist-grid">${res.artists.map(a => artistCardHtml(a, { showAlbumCount: false })).join('')}</div></section>` : ''}
          ${res.songs.length ? `<section class="shelf"><div class="shelf-head"><h2>Tracks</h2></div><section class="track-table">${res.songs.map((s, i) => trackRowHtml(s, i, { showThumb: true, showNumber: false })).join('')}</section></section>` : ''}`;
      } catch (err) {
        if (nonce !== ui.viewNonce) return;
        setError(err.message, () => showSearch(query, { updateHash: false }));
      }
    }

    // ── Modals: Create Playlist, Add to Playlist, Delete Confirm, Share, Quality, Mobile More ─
    function openCreatePlaylistModal(initialSongIds = []) {
      openModal('New playlist', `
        <form id="modal-pl-form" style="display:flex;flex-direction:column;gap:14px">
          <label class="field">
            <span>Playlist name</span>
            <input type="text" id="modal-pl-name" placeholder="e.g. Weekend Drive" required />
          </label>
          <div style="display:flex;justify-content:flex-end;gap:8px">
            <button type="button" class="btn btn-ghost" data-close-modal="1">Cancel</button>
            <button type="submit" class="btn btn-primary">Create</button>
          </div>
        </form>`, body => {
        const input = body.querySelector('#modal-pl-name');
        input?.focus();
        body.querySelector('#modal-pl-form')?.addEventListener('submit', async ev => {
          ev.preventDefault();
          const name = (input?.value || '').trim();
          if (!name) return;
          try {
            await client.createPlaylist(name, initialSongIds);
            closeModal();
            toast(`Created "${name}".`);
            await refreshSidebarPlaylists();
            if (ui.view === 'playlists') showPlaylists({ updateHash: false });
          } catch (err) {
            toast(err.message, 'error');
          }
        });
      });
    }

    function openDeletePlaylistModal(playlistId, playlistName) {
      openModal('Delete playlist?', `
        <p style="margin:0;color:var(--ink-1);line-height:1.5">
          Remove <strong>${esc(playlistName || 'this playlist')}</strong>? Your music files on disk will not be affected.
        </p>
        <div style="display:flex;justify-content:flex-end;gap:8px;margin-top:6px">
          <button type="button" class="btn btn-ghost" data-close-modal="1">Cancel</button>
          <button type="button" class="btn btn-danger" id="confirm-del-pl">Delete playlist</button>
        </div>`, body => {
        body.querySelector('#confirm-del-pl')?.addEventListener('click', async () => {
          try {
            await client.deletePlaylist(playlistId);
            closeModal();
            toast('Playlist deleted.');
            await refreshSidebarPlaylists();
            showPlaylists();
          } catch (err) {
            toast(err.message, 'error');
          }
        });
      });
    }

    function openAddToPlaylistModal(songId) {
      const opts = ui.playlists.map(pl => `
        <button type="button" class="modal-option" data-pick-pl="${esc(pl.id)}">
          <span>${esc(pl.name)}</span>
          <span style="font-size:12px;color:var(--ink-2)">${esc(pl.songCount || 0)} tracks</span>
        </button>`).join('');
      openModal('Add to playlist', `
        <div class="modal-list">
          ${opts || '<p style="margin:0;color:var(--ink-2)">No playlists yet. Create one below.</p>'}
        </div>
        <button type="button" class="btn btn-primary" id="modal-new-pl-with-song">+ Create new playlist</button>`, body => {
        body.addEventListener('click', async ev => {
          const btn = ev.target.closest('[data-pick-pl]');
          if (btn) {
            try {
              await client.updatePlaylist(btn.dataset.pickPl, { songIdToAdd: songId });
              closeModal();
              toast('Added to playlist.');
              refreshSidebarPlaylists();
            } catch (err) {
              toast(err.message, 'error');
            }
          }
          if (ev.target.closest('#modal-new-pl-with-song')) {
            openCreatePlaylistModal([songId]);
          }
        });
      });
    }

    async function openShareModal(songIds, defaultDesc) {
      if (!songIds.length) return;
      if (ui.userProfile?.shareRole === false) {
        toast('Your account does not have permission to create shares.', 'error');
        return;
      }
      const canDownload = ui.userProfile?.downloadRole !== false;
      openModal('Share music', `
        <form id="modal-share-form" style="display:flex;flex-direction:column;gap:14px">
          <p style="margin:0;color:var(--ink-2)">Create a public listening link for ${songIds.length} ${songIds.length === 1 ? 'track' : 'tracks'} with no account required.</p>
          <label class="field">
            <span>Description</span>
            <input type="text" id="share-desc-input" value="${esc(defaultDesc || '')}" placeholder="e.g. Weekend album recommendation" />
          </label>
          <div class="settings-card">
            <div class="settings-row">
              <div class="settings-label-wrap">
                <div class="settings-label">Link expires</div>
                <div class="settings-note">Automatically stop working after this window</div>
              </div>
              <select class="settings-select" id="share-expiry-select">
                <option value="24h">24 hours</option>
                <option value="7d" selected>7 days</option>
                <option value="30d">30 days</option>
                <option value="never">Never</option>
              </select>
            </div>
            <div class="settings-row">
              <div class="settings-label-wrap">
                <div class="settings-label">Allow downloads</div>
                <div class="settings-note">${canDownload ? 'Let recipients download original audio files' : 'Download role is disabled on your account'}</div>
              </div>
              <label class="switch">
                <input type="checkbox" id="share-download-toggle" ${canDownload ? '' : 'disabled'} />
                <span class="switch-track"></span>
              </label>
            </div>
          </div>
          <div style="display:flex;justify-content:flex-end;gap:8px">
            <button type="button" class="btn btn-ghost" data-close-modal="1">Cancel</button>
            <button type="submit" class="btn btn-primary" id="share-create-btn">Create share link</button>
          </div>
        </form>`, body => {
        body.querySelector('#share-desc-input')?.focus();
        body.querySelector('#modal-share-form')?.addEventListener('submit', async ev => {
          ev.preventDefault();
          const btn = body.querySelector('#share-create-btn');
          if (btn) { btn.disabled = true; btn.textContent = 'Creating…'; }
          const desc = (body.querySelector('#share-desc-input')?.value || '').trim() || defaultDesc || '';
          const expKey = body.querySelector('#share-expiry-select')?.value || '7d';
          const downloadable = Boolean(canDownload && body.querySelector('#share-download-toggle')?.checked);
          const nowMs = Date.now();
          let expiresMs = null;
          if (expKey === '24h') expiresMs = nowMs + (24 * 3600 * 1000);
          else if (expKey === '7d') expiresMs = nowMs + (7 * 24 * 3600 * 1000);
          else if (expKey === '30d') expiresMs = nowMs + (30 * 24 * 3600 * 1000);
          try {
            const share = await client.createShare(songIds, desc, expiresMs, downloadable);
            const sharePath = share?.url || (share?.id ? `/share/${share.id}` : '');
            const fullUrl = sharePath.startsWith('http') ? sharePath : `${window.location.origin}${sharePath}`;
            openModal('Share link ready', `
              <p style="margin:0;color:var(--ink-1)">Anyone with this link can listen in their browser with no account required.</p>
              <div class="share-url-box">
                <input type="text" id="share-url-input" readonly value="${esc(fullUrl)}" />
                <button type="button" class="btn btn-primary btn-sm" id="share-copy-btn">Copy</button>
              </div>`, readyBody => {
              readyBody.querySelector('#share-copy-btn')?.addEventListener('click', async () => {
                try {
                  await navigator.clipboard.writeText(fullUrl);
                  toast('Share link copied.');
                } catch {
                  readyBody.querySelector('#share-url-input')?.select();
                  toast('Select and copy the link.');
                }
              });
            });
          } catch (err) {
            openModal('Could not create share', `<p style="margin:0;color:#fecaca">${esc(err.message)}</p>`);
          }
        });
      });
    }

    function openSignalPathModal() {
      const snap = engine.getSnapshot();
      const sp = snap.signalPath || engine.getSignalPath();
      const u = prefs?.getUser?.() || {};
      const currentQ = client.getQuality().key;
      const capKbps = Number(ui.userProfile?.maxBitRate || 0);

      const statusHtml = sp && sp.status !== 'idle'
        ? `
          <div class="signal-path-head">
            <div class="signal-path-status">
              <span class="sp-dot is-${esc(sp.status)}"></span>
              <span>${esc(sp.statusLabel)} Signal Path</span>
            </div>
            <span class="meta-chip">${esc(snap.quality?.shortLabel || 'Original')}</span>
          </div>
          <div class="signal-nodes">
            ${sp.nodes.map(n => `
              <div class="signal-node">
                <div class="signal-node-stage">${esc(n.stage)}</div>
                <div class="signal-node-title">${esc(n.title)}</div>
                <div class="signal-node-detail">${esc(n.detail)}</div>
              </div>`).join('')}
          </div>`
        : '<div class="state-card" style="padding:26px 18px"><h3>Nothing playing yet</h3><p>Start a track to inspect its live source, transport, DSP, and output pipeline.</p></div>';

      const capHtml = capKbps > 0
        ? `<div class="settings-note" style="padding:8px 12px;border-radius:10px;background:var(--card-bg);border:1px solid var(--rim)">Your account has a server bitrate cap of <strong>${esc(capKbps)} kbps</strong>.</div>`
        : '';

      const presetPills = root.OctoSubsonic.QUALITY_PRESETS.map(q => `
        <button type="button" class="pill${q.key === currentQ ? ' active' : ''}" data-sp-quality="${esc(q.key)}">${esc(q.shortLabel)}</button>
      `).join('');

      openModal('Audio Signal Path', `
        ${statusHtml}
        ${capHtml}
        <div class="settings-group">
          <div class="settings-group-title">Streaming Quality</div>
          <div class="pill-bar" style="margin:0">${presetPills}</div>
        </div>
        <div class="settings-group">
          <div class="settings-group-title">Quick Sound Controls</div>
          <div class="signal-actions">
            <div class="signal-actions-row">
              <button type="button" class="btn btn-ghost btn-sm" id="sp-toggle-rg">
                ReplayGain: ${esc(u.replayGainMode && u.replayGainMode !== 'off' ? u.replayGainMode.toUpperCase() : 'Off')}
              </button>
              <button type="button" class="btn btn-ghost btn-sm" id="sp-toggle-eq">
                10-Band EQ: ${u.eqEnabled ? esc(u.eqPreset || 'On') : 'Off'}
              </button>
            </div>
            <button type="button" class="btn btn-primary btn-sm signal-actions-cta" id="sp-open-settings">All Audio Settings</button>
          </div>
        </div>`, body => {
        body.addEventListener('click', ev => {
          const qBtn = ev.target.closest('[data-sp-quality]');
          if (qBtn) {
            engine.setQuality(qBtn.dataset.spQuality);
            toast(`Quality set to ${client.getQuality().shortLabel}.`);
            openSignalPathModal();
            return;
          }
          if (ev.target.closest('#sp-toggle-rg') && prefs) {
            const cur = prefs.getUser().replayGainMode;
            const nextMode = cur === 'off' ? 'smart' : 'off';
            prefs.setUser({ replayGainMode: nextMode });
            toast(`ReplayGain ${nextMode === 'off' ? 'turned off' : 'set to Smart'}.`);
            openSignalPathModal();
            return;
          }
          if (ev.target.closest('#sp-toggle-eq') && prefs) {
            const nextEq = !prefs.getUser().eqEnabled;
            prefs.setUser({ eqEnabled: nextEq });
            toast(`Equalizer ${nextEq ? 'enabled' : 'disabled'}.`);
            openSignalPathModal();
            return;
          }
          if (ev.target.closest('#sp-open-settings')) {
            openSettingsModal('playback');
          }
        });
      });
    }

    function openShortcutsModal() {
      const shortcuts = [
        ['Space / K', 'Play or pause'],
        ['Left / Right', 'Seek backward / forward 10s'],
        ['Shift + Left / Right', 'Previous / next track'],
        ['N / P', 'Next / previous track'],
        ['S', 'Toggle shuffle'],
        ['R', 'Cycle repeat mode'],
        ['M', 'Mute or unmute'],
        ['L', 'Love current track'],
        ['Q', 'Open or close queue'],
        ['F', 'Full-screen Now Playing'],
        ['I', 'Inspect Signal Path'],
        ['/', 'Focus search'],
        [',', 'Open Settings'],
        ['?', 'Show keyboard shortcuts'],
        ['Alt + Up / Down', 'Reorder focused queue track'],
        ['Ctrl / Cmd + Z', 'Undo queue change or reset'],
      ];
      const enabled = prefs?.getDevice?.().singleKeyShortcuts !== false;
      openModal('Keyboard Shortcuts', `
        <p style="margin:0;color:var(--ink-2)">Single-key shortcuts are currently <strong>${enabled ? 'enabled' : 'disabled'}</strong>. You can toggle them in Settings &rarr; Shortcuts &amp; Account.</p>
        <div class="shortcut-grid">
          ${shortcuts.map(([k, desc]) => `
            <div class="shortcut-row">
              <span>${esc(desc)}</span>
              <span class="kbd-chip">${esc(k)}</span>
            </div>`).join('')}
        </div>`, null, { wide: true });
    }

    function openSettingsModal(initialTab = 'playback') {
      if (!prefs) {
        openSignalPathModal();
        return;
      }
      let activeTab = initialTab;
      const tabs = [
        { key: 'playback', label: 'Playback & Audio', icon: 'pi-volume' },
        { key: 'eq', label: 'Equalizer & Sound', icon: 'pi-sliders' },
        { key: 'appearance', label: 'Appearance', icon: 'pi-moon' },
        { key: 'lyrics', label: 'Lyrics & Stage', icon: 'pi-lyrics' },
        { key: 'shortcuts', label: 'Shortcuts & Account', icon: 'pi-keyboard' },
      ];

      function renderTabContent(tabKey) {
        const u = prefs.getUser();
        const d = prefs.getDevice();
        const snap = engine.getSnapshot();
        const curQ = client.getQuality().key;
        const canSink = Boolean($('audio-el') && typeof $('audio-el').setSinkId === 'function' && navigator.mediaDevices?.enumerateDevices);

        if (tabKey === 'playback') {
          const capKbps = Number(ui.userProfile?.maxBitRate || 0);
          return `
            <div class="settings-group">
              <div class="settings-group-title">Streaming &amp; Queue</div>
              <div class="settings-card">
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Streaming quality</div>
                    <div class="settings-note">${capKbps > 0 ? `Server account cap: ${esc(capKbps)} kbps` : 'Original streams unmodified files when your browser supports them'}</div>
                  </div>
                  <select class="settings-select" data-set-quality="1">
                    ${root.OctoSubsonic.QUALITY_PRESETS.map(q => `<option value="${esc(q.key)}"${q.key === curQ ? ' selected' : ''}>${esc(q.label)}</option>`).join('')}
                  </select>
                </div>
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">When clicking a track</div>
                    <div class="settings-note">Choose how clicking a row in an album or playlist updates your queue</div>
                  </div>
                  <select class="settings-select" data-user-select="defaultTrackClick">
                    <option value="playQueue"${u.defaultTrackClick === 'playQueue' ? ' selected' : ''}>Play &amp; queue list</option>
                    <option value="playKeep"${u.defaultTrackClick === 'playKeep' ? ' selected' : ''}>Play now, keep queue</option>
                    <option value="playNext"${u.defaultTrackClick === 'playNext' ? ' selected' : ''}>Play next</option>
                    <option value="enqueue"${u.defaultTrackClick === 'enqueue' ? ' selected' : ''}>Add to end</option>
                  </select>
                </div>
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Endless Auto-Radio</div>
                    <div class="settings-note">Automatically queue similar library tracks when you reach the end</div>
                  </div>
                  <label class="switch"><input type="checkbox" data-user-toggle="autoRadio"${u.autoRadio ? ' checked' : ''} /><span class="switch-track"></span></label>
                </div>
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Resume queue on reload</div>
                    <div class="settings-note">Restore your last synced OpenSubsonic queue and position on startup</div>
                  </div>
                  <label class="switch"><input type="checkbox" data-user-toggle="resumeOnReload"${u.resumeOnReload ? ' checked' : ''} /><span class="switch-track"></span></label>
                </div>
              </div>
            </div>

            <div class="settings-group">
              <div class="settings-group-title">Transitions &amp; Loudness</div>
              <div class="settings-card">
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Gapless playback</div>
                    <div class="settings-note">Pre-buffer the next track on a second deck for seamless transitions</div>
                  </div>
                  <label class="switch"><input type="checkbox" data-user-toggle="gapless"${u.gapless ? ' checked' : ''} /><span class="switch-track"></span></label>
                </div>
                <div class="settings-row settings-row-stack">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Equal-power crossfade</div>
                    <div class="settings-note">Smoothly blend between tracks using a constant-power cosine/sine curve</div>
                  </div>
                  <div class="settings-slider-row">
                    <input type="range" class="range-bar" min="0" max="12" step="1" value="${esc(u.crossfadeSec)}" data-user-range="crossfadeSec" style="--range-pct:${(u.crossfadeSec / 12) * 100}%" />
                    <span class="settings-slider-val" data-val-for="crossfadeSec">${u.crossfadeSec > 0 ? `${u.crossfadeSec}s` : 'Off'}</span>
                  </div>
                </div>
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Smart Album Gapless</div>
                    <div class="settings-note">Automatically bypass crossfade between consecutive tracks of the same album</div>
                  </div>
                  <label class="switch"><input type="checkbox" data-user-toggle="albumGapless"${u.albumGapless ? ' checked' : ''} /><span class="switch-track"></span></label>
                </div>
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">ReplayGain loudness normalization</div>
                    <div class="settings-note">Smart uses Album Gain for consecutive album tracks and Track Gain for playlists</div>
                  </div>
                  <select class="settings-select" data-user-select="replayGainMode">
                    <option value="off"${u.replayGainMode === 'off' ? ' selected' : ''}>Off (Bit-Perfect)</option>
                    <option value="smart"${u.replayGainMode === 'smart' ? ' selected' : ''}>Smart (Auto)</option>
                    <option value="track"${u.replayGainMode === 'track' ? ' selected' : ''}>Track</option>
                    <option value="album"${u.replayGainMode === 'album' ? ' selected' : ''}>Album</option>
                  </select>
                </div>
              </div>
            </div>

            <div class="settings-group">
              <div class="settings-group-title">Sleep Timer, Speed &amp; Scrobbling</div>
              <div class="settings-card">
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Sleep timer</div>
                    <div class="settings-note">Gently fades audio out over 10 seconds before pausing</div>
                  </div>
                  <select class="settings-select" data-sleep-select="1">
                    <option value="off"${snap.sleepMode === 'off' ? ' selected' : ''}>Off</option>
                    <option value="15m"${snap.sleepMode === '15m' ? ' selected' : ''}>15 minutes</option>
                    <option value="30m"${snap.sleepMode === '30m' ? ' selected' : ''}>30 minutes</option>
                    <option value="45m"${snap.sleepMode === '45m' ? ' selected' : ''}>45 minutes</option>
                    <option value="60m"${snap.sleepMode === '60m' ? ' selected' : ''}>60 minutes</option>
                    <option value="endOfTrack"${snap.sleepMode === 'endOfTrack' ? ' selected' : ''}>End of track</option>
                    <option value="endOfAlbum"${snap.sleepMode === 'endOfAlbum' ? ' selected' : ''}>End of album</option>
                  </select>
                </div>
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Playback speed</div>
                    <div class="settings-note">Preserves musical pitch across all speeds</div>
                  </div>
                  <select class="settings-select" data-rate-select="1">
                    ${[0.75, 1, 1.25, 1.5, 1.75, 2].map(r => `<option value="${r}"${Math.abs((u.playbackRate || 1) - r) < 0.01 ? ' selected' : ''}>${r}x</option>`).join('')}
                  </select>
                </div>
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Scrobble plays</div>
                    <div class="settings-note">Report Now Playing and completed listens (after 50% or 4 min) to your server</div>
                  </div>
                  <label class="switch"><input type="checkbox" data-user-toggle="scrobbleEnabled"${u.scrobbleEnabled ? ' checked' : ''} /><span class="switch-track"></span></label>
                </div>
              </div>
            </div>

            <details class="settings-disclosure">
              <summary>Advanced ReplayGain &amp; Output Device</summary>
              <div class="settings-row settings-row-stack">
                <div class="settings-label-wrap">
                  <div class="settings-label">ReplayGain preamp (tagged tracks)</div>
                  <div class="settings-note">Extra gain offset applied to tracks with ReplayGain tags</div>
                </div>
                <div class="settings-slider-row">
                  <input type="range" class="range-bar" min="-6" max="6" step="0.5" value="${esc(u.rgTaggedPreampDb)}" data-user-range="rgTaggedPreampDb" style="--range-pct:${((u.rgTaggedPreampDb + 6) / 12) * 100}%" />
                  <span class="settings-slider-val" data-val-for="rgTaggedPreampDb">${u.rgTaggedPreampDb > 0 ? '+' : ''}${u.rgTaggedPreampDb} dB</span>
                </div>
              </div>
              <div class="settings-row settings-row-stack">
                <div class="settings-label-wrap">
                  <div class="settings-label">Fallback gain (untagged tracks)</div>
                  <div class="settings-note">Keeps loud untagged files from jumping above ReplayGain tracks</div>
                </div>
                <div class="settings-slider-row">
                  <input type="range" class="range-bar" min="-12" max="0" step="0.5" value="${esc(u.rgUntaggedPreampDb)}" data-user-range="rgUntaggedPreampDb" style="--range-pct:${((u.rgUntaggedPreampDb + 12) / 12) * 100}%" />
                  <span class="settings-slider-val" data-val-for="rgUntaggedPreampDb">${u.rgUntaggedPreampDb} dB</span>
                </div>
              </div>
              <div class="settings-row">
                <div class="settings-label-wrap">
                  <div class="settings-label">Prevent peak clipping</div>
                  <div class="settings-note">Cap positive ReplayGain boosts using each track's peak tag</div>
                </div>
                <label class="switch"><input type="checkbox" data-user-toggle="rgPreventClipping"${u.rgPreventClipping ? ' checked' : ''} /><span class="switch-track"></span></label>
              </div>
              ${canSink ? `
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Audio output device</div>
                    <div class="settings-note">Route Afterglow playback to a specific speaker or DAC</div>
                  </div>
                  <select class="settings-select" id="settings-sink-select">
                    <option value="default">System Default</option>
                  </select>
                </div>` : ''}
            </details>`;
        }

        if (tabKey === 'eq') {
          const bands = root.OctoPlayerDsp?.EQ_BANDS || [];
          const presetNames = Object.keys(root.OctoPlayerDsp?.EQ_PRESETS || { Flat: [] });
          const bal = Number(u.balance) || 0;
          const balLabel = Math.abs(bal) < 0.02 ? 'Center' : `${bal > 0 ? 'R' : 'L'} ${Math.round(Math.abs(bal) * 100)}%`;
          return `
            <div class="settings-group">
              <div class="settings-group-title">10-Band ISO Equalizer</div>
              <div class="settings-card">
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Enable Equalizer</div>
                    <div class="settings-note">Applies automatic headroom compensation and a -0.5 dBFS peak limiter</div>
                  </div>
                  <label class="switch"><input type="checkbox" data-user-toggle="eqEnabled"${u.eqEnabled ? ' checked' : ''} /><span class="switch-track"></span></label>
                </div>
                <div class="eq-presets">
                  ${presetNames.map(name => `<button type="button" class="pill${u.eqPreset === name ? ' active' : ''}" data-eq-preset="${esc(name)}">${esc(name)}</button>`).join('')}
                  <button type="button" class="btn btn-ghost btn-sm eq-reset-btn" data-eq-reset="1">Reset Flat</button>
                </div>
                <div class="eq-grid${u.eqEnabled ? '' : ' is-disabled'}" id="settings-eq-grid">
                  ${bands.map((b, i) => {
                    const val = Number(u.eqBands?.[i]) || 0;
                    return `
                      <div class="eq-col">
                        <span class="eq-val" data-eq-val="${i}">${val > 0 ? `+${val}` : val}</span>
                        <div class="eq-slider-slot">
                          <input type="range" class="eq-slider" min="-12" max="12" step="0.5" value="${val}" data-eq-band="${i}" aria-label="${esc(b.label)} Hz band" />
                        </div>
                        <span class="eq-freq">${esc(b.label)}</span>
                      </div>`;
                  }).join('')}
                </div>
              </div>
            </div>

            <div class="settings-group">
              <div class="settings-group-title">Channel Routing</div>
              <div class="settings-card">
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Mono downmix</div>
                    <div class="settings-note">Combine left and right channels for single-earbud listening</div>
                  </div>
                  <label class="switch"><input type="checkbox" data-user-toggle="mono"${u.mono ? ' checked' : ''} /><span class="switch-track"></span></label>
                </div>
                <div class="settings-row settings-row-stack">
                  <div style="display:flex;align-items:center;justify-content:space-between;gap:8px">
                    <div class="settings-label">Stereo balance</div>
                    <button type="button" class="shelf-link" data-reset-balance="1"${Math.abs(bal) < 0.02 ? ' disabled' : ''}>Reset</button>
                  </div>
                  <div class="settings-slider-row">
                    <input type="range" class="range-bar" min="-1" max="1" step="0.05" value="${bal}" data-user-range="balance" style="--range-pct:${((bal + 1) / 2) * 100}%" />
                    <span class="settings-slider-val" data-val-for="balance">${esc(balLabel)}</span>
                  </div>
                </div>
              </div>
            </div>`;
        }

        if (tabKey === 'appearance') {
          const themes = [
            { key: 'dark', label: 'Obsidian', sw: 'sw-dark' },
            { key: 'oled', label: 'OLED Black', sw: 'sw-oled' },
            { key: 'daylight', label: 'Daylight', sw: 'sw-daylight' },
            { key: 'system', label: 'System', sw: 'sw-system' },
          ];
          return `
            <div class="settings-group">
              <div class="settings-group-title">Theme</div>
              <div class="settings-card">
                <div class="theme-grid">
                  ${themes.map(t => `
                    <button type="button" class="theme-tile${d.theme === t.key ? ' active' : ''}" data-device-theme="${esc(t.key)}">
                      <span class="theme-swatch ${t.sw}" aria-hidden="true"></span>
                      <span>${esc(t.label)}</span>
                    </button>`).join('')}
                </div>
              </div>
            </div>

            <div class="settings-group">
              <div class="settings-group-title">Surface &amp; Density</div>
              <div class="settings-card">
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Dynamic artwork glow</div>
                    <div class="settings-note">Blend subtle ambient colors from the active album cover behind the stage</div>
                  </div>
                  <label class="switch"><input type="checkbox" data-device-toggle="dynamicGlow"${d.dynamicGlow ? ' checked' : ''} /><span class="switch-track"></span></label>
                </div>
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Layout density</div>
                    <div class="settings-note">Compact fits more albums and tracks on screen at once</div>
                  </div>
                  <select class="settings-select" data-device-select="density">
                    <option value="comfortable"${d.density === 'comfortable' ? ' selected' : ''}>Comfortable</option>
                    <option value="compact"${d.density === 'compact' ? ' selected' : ''}>Compact</option>
                  </select>
                </div>
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Show audio format badges</div>
                    <div class="settings-note">Display codec, bit depth, and sample rate chips on album headers</div>
                  </div>
                  <label class="switch"><input type="checkbox" data-device-toggle="showFormatBadges"${d.showFormatBadges ? ' checked' : ''} /><span class="switch-track"></span></label>
                </div>
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Motion &amp; transitions</div>
                    <div class="settings-note">Respect your OS preference or disable animations explicitly</div>
                  </div>
                  <select class="settings-select" data-device-select="motionMode">
                    <option value="system"${d.motionMode === 'system' ? ' selected' : ''}>Follow OS</option>
                    <option value="reduced"${d.motionMode === 'reduced' ? ' selected' : ''}>Reduced</option>
                    <option value="full"${d.motionMode === 'full' ? ' selected' : ''}>Full</option>
                  </select>
                </div>
              </div>
            </div>`;
        }

        if (tabKey === 'lyrics') {
          return `
            <div class="settings-group">
              <div class="settings-group-title">Full-Screen Stage &amp; Lyrics</div>
              <div class="settings-card">
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Auto-scroll synced lyrics</div>
                    <div class="settings-note">Keep the current lyric line centered as the track progresses</div>
                  </div>
                  <label class="switch"><input type="checkbox" data-user-toggle="lyricsAutoScroll"${u.lyricsAutoScroll ? ' checked' : ''} /><span class="switch-track"></span></label>
                </div>
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Click lyric line to seek</div>
                    <div class="settings-note">Jump playback directly to any timestamped lyric line</div>
                  </div>
                  <label class="switch"><input type="checkbox" data-user-toggle="lyricsClickToSeek"${u.lyricsClickToSeek ? ' checked' : ''} /><span class="switch-track"></span></label>
                </div>
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Lyrics text size</div>
                    <div class="settings-note">Adjust readability for desktop or couch viewing</div>
                  </div>
                  <select class="settings-select" data-device-select="lyricsSize">
                    <option value="s"${d.lyricsSize === 's' ? ' selected' : ''}>Small</option>
                    <option value="m"${d.lyricsSize === 'm' ? ' selected' : ''}>Medium</option>
                    <option value="l"${d.lyricsSize === 'l' ? ' selected' : ''}>Large</option>
                  </select>
                </div>
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Signal Path indicator dot</div>
                    <div class="settings-note">Show live Lossless, Enhanced, or Transcode status beside the quality pill</div>
                  </div>
                  <label class="switch"><input type="checkbox" data-device-toggle="showSignalPath"${d.showSignalPath ? ' checked' : ''} /><span class="switch-track"></span></label>
                </div>
              </div>
            </div>`;
        }

        // shortcuts & account
        const userName = client.getSession()?.username || 'Listener';
        const prof = ui.userProfile;
        const chips = [];
        if (prof) {
          chips.push(`<span class="role-chip${prof.adminRole ? '' : ' muted'}">${prof.adminRole ? 'Admin' : 'Listener'}</span>`);
          chips.push(`<span class="role-chip${prof.shareRole !== false ? '' : ' muted'}">${prof.shareRole !== false ? 'Can Share' : 'No Shares'}</span>`);
          chips.push(`<span class="role-chip${prof.downloadRole !== false ? '' : ' muted'}">${prof.downloadRole !== false ? 'Can Download' : 'Stream Only'}</span>`);
          if (Number(prof.maxBitRate) > 0) {
            chips.push(`<span class="role-chip muted">Cap ${esc(prof.maxBitRate)} kbps</span>`);
          }
        }
        return `
          <div class="settings-group">
            <div class="settings-group-title">Input &amp; Hardware Controls</div>
            <div class="settings-card">
              <div class="settings-row">
                <div class="settings-label-wrap">
                  <div class="settings-label">Single-key keyboard shortcuts</div>
                  <div class="settings-note">Disable if you use voice dictation or screen-reader navigation</div>
                </div>
                <label class="switch"><input type="checkbox" data-device-toggle="singleKeyShortcuts"${d.singleKeyShortcuts ? ' checked' : ''} /><span class="switch-track"></span></label>
              </div>
              <div class="settings-row">
                <div class="settings-label-wrap">
                  <div class="settings-label">OS media keys &amp; lock-screen controls</div>
                  <div class="settings-note">Publish track title, cover art, and transport actions to your device</div>
                </div>
                <label class="switch"><input type="checkbox" data-device-toggle="mediaSessionEnabled"${d.mediaSessionEnabled ? ' checked' : ''} /><span class="switch-track"></span></label>
              </div>
              <div class="settings-row">
                <div class="settings-label-wrap">
                  <div class="settings-label">Keyboard cheat sheet</div>
                  <div class="settings-note">View every playback, queue, and navigation shortcut</div>
                </div>
                <button type="button" class="btn btn-ghost btn-sm" id="settings-open-shortcuts">View shortcuts (?)</button>
              </div>
            </div>
          </div>

          <div class="settings-group">
            <div class="settings-group-title">Signed-in Account</div>
            <div class="settings-card">
              <div class="settings-row">
                <div class="settings-label-wrap">
                  <div class="settings-label">${esc(userName)}</div>
                  <div class="settings-note">Listening preferences are stored per account; theme and output stay per device.</div>
                  ${chips.length ? `<div class="role-chips">${chips.join('')}</div>` : ''}
                </div>
                <button type="button" class="btn btn-ghost btn-sm" id="settings-reset-device">Reset device</button>
              </div>
            </div>
          </div>`;
      }

      async function hydrateOutputDevices(paneEl) {
        const sel = paneEl?.querySelector('#settings-sink-select');
        if (!sel || !navigator.mediaDevices?.enumerateDevices) return;
        try {
          const devices = await navigator.mediaDevices.enumerateDevices();
          const outputs = devices.filter(dev => dev.kind === 'audiooutput');
          const curSink = prefs.getDevice().sinkId || 'default';
          if (!outputs.length) return;
          sel.innerHTML = outputs.map((dev, idx) => {
            const id = dev.deviceId || 'default';
            const label = dev.label || (id === 'default' ? 'System Default' : `Audio Output ${idx + 1}`);
            return `<option value="${esc(id)}"${id === curSink ? ' selected' : ''}>${esc(label)}</option>`;
          }).join('');
        } catch { /* permission or unsupported */ }
      }

      function mountSettings() {
        const html = `
          <div class="settings-shell">
            <nav class="settings-rail" role="tablist" aria-label="Settings categories">
              ${tabs.map(t => `<button type="button" class="settings-tab${t.key === activeTab ? ' active' : ''}" data-settings-tab="${t.key}" role="tab" aria-selected="${t.key === activeTab}"><svg class="ic" aria-hidden="true"><use href="#${t.icon}"/></svg><span>${esc(t.label)}</span></button>`).join('')}
            </nav>
            <div class="settings-pane" id="settings-pane">${renderTabContent(activeTab)}</div>
          </div>`;
        openModal('Settings', html, body => {
          const pane = body.querySelector('#settings-pane');
          if (activeTab === 'playback') hydrateOutputDevices(pane);

          body.addEventListener('click', ev => {
            const tabBtn = ev.target.closest('[data-settings-tab]');
            if (tabBtn) {
              activeTab = tabBtn.dataset.settingsTab;
              body.querySelectorAll('[data-settings-tab]').forEach(b => {
                const on = b === tabBtn;
                b.classList.toggle('active', on);
                b.setAttribute('aria-selected', String(on));
              });
              pane.innerHTML = renderTabContent(activeTab);
              if (activeTab === 'playback') hydrateOutputDevices(pane);
              return;
            }
            const themeBtn = ev.target.closest('[data-device-theme]');
            if (themeBtn) {
              prefs.setDevice({ theme: themeBtn.dataset.deviceTheme });
              body.querySelectorAll('[data-device-theme]').forEach(b => b.classList.toggle('active', b === themeBtn));
              return;
            }
            const presetBtn = ev.target.closest('[data-eq-preset]');
            if (presetBtn && root.OctoPlayerDsp) {
              const name = presetBtn.dataset.eqPreset;
              const bands = root.OctoPlayerDsp.EQ_PRESETS[name];
              if (bands) {
                prefs.setUser({ eqEnabled: true, eqPreset: name, eqBands: bands.slice() });
                pane.innerHTML = renderTabContent('eq');
              }
              return;
            }
            if (ev.target.closest('[data-eq-reset]') && root.OctoPlayerDsp) {
              prefs.setUser({ eqPreset: 'Flat', eqBands: root.OctoPlayerDsp.EQ_PRESETS.Flat.slice() });
              pane.innerHTML = renderTabContent('eq');
              return;
            }
            if (ev.target.closest('[data-reset-balance]')) {
              prefs.setUser({ balance: 0 });
              pane.innerHTML = renderTabContent('eq');
              return;
            }
            if (ev.target.closest('#settings-open-shortcuts')) {
              openShortcutsModal();
              return;
            }
            if (ev.target.closest('#settings-reset-device')) {
              const prev = prefs.resetDevice();
              recordUndo('device settings', () => prefs.restoreDevice(prev));
              toast('Device settings reset to defaults.', 'info', {
                actionLabel: 'Undo',
                onAction: () => runUndo(),
              });
              pane.innerHTML = renderTabContent(activeTab);
            }
          });

          body.addEventListener('change', ev => {
            const el = ev.target;
            if (el.matches('[data-set-quality]')) {
              engine.setQuality(el.value);
              toast(`Quality set to ${client.getQuality().shortLabel}.`);
            } else if (el.matches('[data-sleep-select]')) {
              engine.setSleepTimer(el.value);
              const label = el.options[el.selectedIndex]?.text || el.value;
              toast(el.value === 'off' ? 'Sleep timer cancelled.' : `Sleep timer set: ${label}.`);
              announce(el.value === 'off' ? 'Sleep timer off' : `Sleep timer set to ${label}`);
            } else if (el.matches('[data-rate-select]')) {
              engine.setPlaybackRate(Number(el.value));
            } else if (el.matches('[data-user-toggle]')) {
              const key = el.dataset.userToggle;
              prefs.setUser({ [key]: el.checked });
              if (key === 'eqEnabled') {
                body.querySelector('#settings-eq-grid')?.classList.toggle('is-disabled', !el.checked);
              }
            } else if (el.matches('[data-user-select]')) {
              prefs.setUser({ [el.dataset.userSelect]: el.value });
            } else if (el.matches('[data-device-toggle]')) {
              prefs.setDevice({ [el.dataset.deviceToggle]: el.checked });
            } else if (el.matches('[data-device-select]')) {
              prefs.setDevice({ [el.dataset.deviceSelect]: el.value });
            } else if (el.id === 'settings-sink-select') {
              const label = el.options[el.selectedIndex]?.text || 'System Default';
              engine.setOutputDevice(el.value, label);
              toast(`Audio output switched to ${label}.`);
            }
          });

          body.addEventListener('input', ev => {
            const el = ev.target;
            if (el.matches('[data-user-range]')) {
              const key = el.dataset.userRange;
              const val = Number(el.value);
              const min = Number(el.min);
              const max = Number(el.max);
              el.style.setProperty('--range-pct', `${((val - min) / (max - min)) * 100}%`);
              prefs.setUser({ [key]: val });
              const out = body.querySelector(`[data-val-for="${key}"]`);
              if (out) {
                if (key === 'crossfadeSec') out.textContent = val > 0 ? `${val}s` : 'Off';
                else if (key === 'balance') {
                  out.textContent = Math.abs(val) < 0.02 ? 'Center' : `${val > 0 ? 'R' : 'L'} ${Math.round(Math.abs(val) * 100)}%`;
                  const resetBtn = body.querySelector('[data-reset-balance]');
                  if (resetBtn) resetBtn.disabled = Math.abs(val) < 0.02;
                }
                else out.textContent = `${val > 0 ? '+' : ''}${val} dB`;
              }
            } else if (el.matches('[data-eq-band]')) {
              const idx = Number(el.dataset.eqBand);
              const val = Number(el.value);
              const bands = prefs.getUser().eqBands.slice();
              bands[idx] = val;
              prefs.setUser({ eqEnabled: true, eqPreset: 'Custom', eqBands: bands });
              const out = body.querySelector(`[data-eq-val="${idx}"]`);
              if (out) out.textContent = val > 0 ? `+${val}` : String(val);
              body.querySelector('#settings-eq-grid')?.classList.remove('is-disabled');
              const eqToggle = body.querySelector('[data-user-toggle="eqEnabled"]');
              if (eqToggle) eqToggle.checked = true;
              body.querySelectorAll('[data-eq-preset]').forEach(b => b.classList.remove('active'));
            }
          });
        }, { wide: true });
      }

      mountSettings();
    }

    function openMobileMoreModal() {
      const user = client.getSession()?.username || 'Listener';
      const qLabel = client.getQuality().shortLabel;
      const qCount = engine.getSnapshot().queue.length;
      const isAdmin = ui.userProfile?.adminRole !== false;
      openModal(user, `
        <div class="modal-list">
          <button type="button" class="modal-option" data-mob-action="artists"><span>Artists</span><span>Browse</span></button>
          <button type="button" class="modal-option" data-mob-action="queue"><span>Up next queue</span><span>${qCount}</span></button>
          <button type="button" class="modal-option" data-mob-action="signal"><span>Signal Path &amp; Quality</span><span>${esc(qLabel)}</span></button>
          <button type="button" class="modal-option" data-mob-action="settings"><span>Settings &amp; Equalizer</span><span>Audio &amp; Theme</span></button>
          <button type="button" class="modal-option" data-mob-action="shuffle"><span>Shuffle library</span><span>50 tracks</span></button>
          ${isAdmin ? '<a class="modal-option" href="/admin" style="text-decoration:none"><span>Admin Dashboard</span><span>Server</span></a>' : ''}
          <button type="button" class="modal-option" data-mob-action="signout" style="color:#fecaca"><span>Sign out</span><span>Account</span></button>
        </div>`, body => {
        body.addEventListener('click', ev => {
          const btn = ev.target.closest('[data-mob-action]');
          if (!btn) return;
          const act = btn.dataset.mobAction;
          closeModal();
          if (act === 'artists') showArtists();
          else if (act === 'queue') toggleQueueDrawer(true);
          else if (act === 'signal') openSignalPathModal();
          else if (act === 'settings') openSettingsModal('playback');
          else if (act === 'shuffle') triggerQuickShuffle();
          else if (act === 'signout') signOutUser();
        });
      });
    }

    // ── Star & Rating Mutations ───────────────────────────────────────
    async function toggleStarSong(songId, currentlyStarred) {
      try {
        if (currentlyStarred) await client.unstar({ id: songId });
        else await client.star({ id: songId });
        const nextVal = !currentlyStarred;
        engine.updateTrackMetadata(songId, { starred: nextVal ? new Date().toISOString() : undefined });
        for (const s of ui.detailSongs) {
          if (s.id === songId) s.starred = nextVal ? new Date().toISOString() : undefined;
        }
        doc.querySelectorAll(`[data-toggle-star="${CSS.escape(songId)}"]`).forEach(btn => {
          btn.setAttribute('aria-pressed', String(nextVal));
          btn.classList.toggle('is-active', nextVal);
          btn.innerHTML = `<svg class="ic"><use href="#${nextVal ? 'pi-heart-fill' : 'pi-heart'}"/></svg>`;
        });
      } catch (err) {
        toast(err.message, 'error');
      }
    }

    async function rateSong(songId, rating) {
      try {
        const current = ui.detailSongs.find(s => s.id === songId)?.userRating
          || (engine.getSnapshot().track?.id === songId ? engine.getSnapshot().track.userRating : 0);
        const next = Number(current) === rating ? 0 : rating;
        await client.setRating(songId, next);
        engine.updateTrackMetadata(songId, { userRating: next });
        for (const s of ui.detailSongs) {
          if (s.id === songId) s.userRating = next;
        }
        doc.querySelectorAll(`.track-row[data-song-id="${CSS.escape(songId)}"] .star-rating`).forEach(box => {
          box.innerHTML = renderStarButtons(songId, next);
        });
      } catch (err) {
        toast(err.message, 'error');
      }
    }

    async function triggerQuickShuffle() {
      try {
        const songs = await client.getRandomSongs(50);
        if (!songs.length) { toast('No songs in your library yet.'); return; }
        const msg = `Shuffling ${songs.length} tracks.`;
        const toasted = playTracksWithUndo(songs, 0, { toastMessage: msg });
        if (!toasted) toast(msg, 'info', { track: songs[0] });
      } catch (err) {
        toast(err.message, 'error');
      }
    }

    function signOutUser() {
      engine.clearQueue();
      client.signOut();
      showAuthScreen();
    }

    // ── Auth & Session Lifecycle ──────────────────────────────────────
    function showAuthScreen(errorMsg = '') {
      $('app-shell').hidden = true;
      $('player-dock').hidden = true;
      $('mobile-tabs').hidden = true;
      $('auth-screen').hidden = false;
      const err = $('auth-error');
      err.hidden = !errorMsg;
      err.textContent = errorMsg;
      $('auth-user')?.focus();
    }

    function showShell() {
      $('auth-screen').hidden = true;
      $('app-shell').hidden = false;
      $('player-dock').hidden = false;
      $('mobile-tabs').hidden = false;
      const username = (client.getSession()?.username || 'Listener').trim() || 'Listener';
      const userEl = $('sidebar-user');
      if (userEl) userEl.textContent = username;
      const avatarEl = $('sidebar-avatar');
      if (avatarEl) avatarEl.textContent = username.charAt(0).toUpperCase();
      const roleEl = $('sidebar-role');
      if (roleEl) roleEl.textContent = 'Listener';
      renderPlayerChrome(engine.getSnapshot());
    }

    async function hydrateUserProfile() {
      const username = client.getSession()?.username || '';
      if (username && prefs) prefs.setActiveUser(username);
      if (typeof client.getUser !== 'function' || !username) return;
      const prof = await client.getUser(username).catch(() => null);
      if (!prof) return;
      ui.userProfile = prof;
      const adminLink = $('sidebar-admin-link');
      if (adminLink) adminLink.hidden = prof.adminRole === false;
      const roleEl = $('sidebar-role');
      if (roleEl) roleEl.textContent = prof.adminRole === false ? 'Listener' : 'Owner';
      const immShare = $('imm-share');
      if (immShare) immShare.hidden = prof.shareRole === false;
    }

    async function enterApp() {
      showShell();
      await hydrateUserProfile();
      const initialRoute = parseRouteHash(window.location.hash);
      await Promise.all([
        refreshSidebarPlaylists(),
        engine.restoreSavedQueue(),
        openRoute(initialRoute, { updateHash: !window.location.hash }),
      ]);
    }

    // ── Event Wiring ──────────────────────────────────────────────────
    window.addEventListener('hashchange', () => {
      if (ui.suppressHashChange || !client.isSignedIn()) return;
      openRoute(parseRouteHash(window.location.hash), { updateHash: false });
    });

    $('auth-mode-pass')?.addEventListener('click', () => {
      ui.authMode = 'password';
      $('auth-mode-pass').classList.add('active');
      $('auth-mode-pass').setAttribute('aria-selected', 'true');
      $('auth-mode-key').classList.remove('active');
      $('auth-mode-key').setAttribute('aria-selected', 'false');
      $('auth-pass-fields').hidden = false;
      $('auth-key-fields').hidden = true;
      $('auth-user')?.focus();
    });
    $('auth-mode-key')?.addEventListener('click', () => {
      ui.authMode = 'apiKey';
      $('auth-mode-key').classList.add('active');
      $('auth-mode-key').setAttribute('aria-selected', 'true');
      $('auth-mode-pass').classList.remove('active');
      $('auth-mode-pass').setAttribute('aria-selected', 'false');
      $('auth-pass-fields').hidden = true;
      $('auth-key-fields').hidden = false;
      $('auth-apikey')?.focus();
    });

    $('auth-form')?.addEventListener('submit', async ev => {
      ev.preventDefault();
      const err = $('auth-error');
      const btn = $('auth-submit');
      err.hidden = true;
      btn.disabled = true;
      btn.textContent = 'Signing in…';
      try {
        await client.signIn(ui.authMode === 'apiKey'
          ? { mode: 'apiKey', apiKey: $('auth-apikey').value }
          : { mode: 'token', username: $('auth-user').value, password: $('auth-pass').value });
        $('auth-pass').value = '';
        $('auth-apikey').value = '';
        await enterApp();
      } catch (e) {
        err.textContent = e.message || 'Sign in failed.';
        err.hidden = false;
      } finally {
        btn.disabled = false;
        btn.textContent = 'Sign in';
      }
    });

    $('btn-open-settings')?.addEventListener('click', () => openSettingsModal('playback'));
    $('btn-sign-out')?.addEventListener('click', signOutUser);
    $('btn-mobile-more')?.addEventListener('click', openMobileMoreModal);

    // Sidebar & mobile nav
    doc.querySelectorAll('.nav-item, .mobile-tab').forEach(btn => {
      btn.addEventListener('click', () => {
        const v = btn.dataset.view;
        if (v === 'home') showHome();
        else if (v === 'albums') showAlbums();
        else if (v === 'artists') showArtists();
        else if (v === 'playlists') showPlaylists();
        else if (v === 'favorites') showFavorites();
        else if (v === 'explore') showExplore();
      });
    });

    $('sidebar-new-playlist')?.addEventListener('click', () => openCreatePlaylistModal());
    $('sidebar-playlist-list')?.addEventListener('click', ev => {
      const btn = ev.target.closest('[data-open-playlist]');
      if (btn) showPlaylistDetail(btn.dataset.openPlaylist);
    });

    // Global search
    $('global-search')?.addEventListener('input', ev => {
      const q = ev.target.value.trim();
      $('search-clear').hidden = !q;
      if (ui.searchTimer) clearTimeout(ui.searchTimer);
      if (!q) {
        if (ui.view === 'search') showHome();
        return;
      }
      ui.searchTimer = setTimeout(() => showSearch(q), 220);
    });
    $('search-clear')?.addEventListener('click', () => {
      $('global-search').value = '';
      $('search-clear').hidden = true;
      if (ui.view === 'search') showHome();
    });

    // Quick shuffle library
    $('btn-quick-shuffle')?.addEventListener('click', triggerQuickShuffle);

    // Stage click delegation
    $('main-stage')?.addEventListener('click', async ev => {
      const carBtn = ev.target.closest('[data-carousel-dir]');
      if (carBtn) {
        const track = carBtn.closest('.carousel-wrap')?.querySelector('.carousel-track');
        if (track) {
          const dir = Number(carBtn.dataset.carouselDir) || 1;
          track.scrollBy({ left: dir * 540, behavior: 'smooth' });
        }
        return;
      }

      if (ev.target.closest('#btn-load-more-albums')) {
        showAlbums(ui.albumSort, { updateHash: false, append: true });
        return;
      }

      const playAlbum = ev.target.closest('[data-play-album]');
      if (playAlbum) {
        ev.stopPropagation();
        try {
          const album = await client.getAlbum(playAlbum.dataset.playAlbum);
          if (album?.song?.length) playTracksWithUndo(album.song, 0);
        } catch (err) { toast(err.message, 'error'); }
        return;
      }
      const openAlbum = ev.target.closest('[data-open-album]');
      if (openAlbum) { showAlbumDetail(openAlbum.dataset.openAlbum); return; }

      const openArtist = ev.target.closest('[data-open-artist]');
      if (openArtist) { showArtistDetail(openArtist.dataset.openArtist); return; }

      const openPl = ev.target.closest('[data-open-playlist]');
      if (openPl) { showPlaylistDetail(openPl.dataset.openPlaylist); return; }

      const openGenre = ev.target.closest('[data-open-genre]');
      if (openGenre) { showGenreDetail(openGenre.dataset.openGenre); return; }

      const openAlbumsSort = ev.target.closest('[data-open-albums-sort]');
      if (openAlbumsSort) { showAlbums(openAlbumsSort.dataset.openAlbumsSort); return; }

      const albumSort = ev.target.closest('[data-album-sort]');
      if (albumSort) { showAlbums(albumSort.dataset.albumSort); return; }

      const favTab = ev.target.closest('[data-fav-tab]');
      if (favTab) { showFavorites(favTab.dataset.favTab); return; }

      const goBack = ev.target.closest('[data-go-back]');
      if (goBack) {
        navigateBack(goBack.dataset.goBack);
        return;
      }

      if (ev.target.closest('#btn-create-playlist')) { openCreatePlaylistModal(); return; }

      const playDetail = ev.target.closest('[data-play-detail]');
      if (playDetail && ui.detailSongs.length) {
        playTracksWithUndo(ui.detailSongs, Number(playDetail.dataset.playDetail) || 0);
        return;
      }
      if (ev.target.closest('[data-shuffle-detail]') && ui.detailSongs.length) {
        const order = root.OctoPlayerEngine.shuffledOrder(ui.detailSongs.length, -1);
        playTracksWithUndo(order.map(i => ui.detailSongs[i]), 0);
        return;
      }
      if (ev.target.closest('[data-enqueue-detail]') && ui.detailSongs.length) {
        engine.enqueue(ui.detailSongs);
        toast(`Added ${ui.detailSongs.length} tracks to queue.`);
        return;
      }
      const shareDetail = ev.target.closest('[data-share-detail]');
      if (shareDetail && ui.detailSongs.length) {
        openShareModal(ui.detailSongs.map(s => s.id), shareDetail.dataset.shareDetail);
        return;
      }
      const delPl = ev.target.closest('[data-delete-playlist]');
      if (delPl) {
        openDeletePlaylistModal(delPl.dataset.deletePlaylist, delPl.dataset.deletePlaylistName || '');
        return;
      }

      const playRadio = ev.target.closest('[data-play-radio-id]');
      if (playRadio) {
        const station = ui.radioStations.get(playRadio.dataset.playRadioId);
        if (station) engine.playRadio(station);
        return;
      }

      const starBtn = ev.target.closest('[data-toggle-star]');
      if (starBtn) {
        ev.stopPropagation();
        toggleStarSong(starBtn.dataset.toggleStar, starBtn.getAttribute('aria-pressed') === 'true');
        return;
      }
      const rateBtn = ev.target.closest('[data-rate-song]');
      if (rateBtn) {
        ev.stopPropagation();
        rateSong(rateBtn.dataset.rateSong, Number(rateBtn.dataset.rateVal));
        return;
      }
      const addPlBtn = ev.target.closest('[data-add-to-pl]');
      if (addPlBtn) {
        ev.stopPropagation();
        openAddToPlaylistModal(addPlBtn.dataset.addToPl);
        return;
      }
      const nextBtn = ev.target.closest('[data-play-next]');
      if (nextBtn) {
        ev.stopPropagation();
        const song = ui.detailSongs[Number(nextBtn.dataset.playNext)];
        if (song) { engine.playNext(song); toast(`Playing "${song.title}" next.`, 'info', { track: song }); }
        return;
      }

      const row = ev.target.closest('.track-row[data-song-idx]');
      if (row && ui.detailSongs.length) {
        const idx = Number(row.dataset.songIdx) || 0;
        const song = ui.detailSongs[idx];
        const clickMode = prefs?.getUser?.().defaultTrackClick || 'playQueue';
        if (clickMode === 'playNext' && song) {
          engine.playNext(song);
          toast(`Playing "${song.title}" next.`, 'info', { track: song });
        } else if (clickMode === 'enqueue' && song) {
          engine.enqueue([song]);
          toast(`Added "${song.title}" to queue.`, 'info', { track: song });
        } else if (clickMode === 'playKeep' && song) {
          const snap = engine.getSnapshot();
          if (!snap.queue.length) engine.playTracks([song], 0);
          else {
            engine.playNext(song);
            engine.next(false);
          }
        } else {
          playTracksWithUndo(ui.detailSongs, idx);
        }
      }
    });

    // Keyboard activation for focusable cards and rows
    $('main-stage')?.addEventListener('keydown', ev => {
      if (ev.key !== 'Enter' && ev.key !== ' ') return;
      if (ev.target.closest('button, a, input')) return;
      const target = ev.target.closest('.album-card, .artist-card, .track-row');
      if (target) {
        ev.preventDefault();
        target.click();
      }
    });

    // Seek helper: preview smoothly during drag (`input`), commit once on `change`
    function bindSeekSlider(sliderEl, elapsedEl, flagKey) {
      if (!sliderEl) return;
      sliderEl.addEventListener('input', () => {
        ui[flagKey] = true;
        const pct = Math.max(0, Math.min(100, Number(sliderEl.value) || 0));
        sliderEl.style.setProperty('--range-pct', `${pct.toFixed(2)}%`);
        const dur = engine.getSnapshot().duration;
        if (dur > 0 && elapsedEl) {
          elapsedEl.textContent = fmtTime((pct / 100) * dur);
        }
      });
      sliderEl.addEventListener('change', () => {
        ui[flagKey] = false;
        const dur = engine.getSnapshot().duration;
        if (dur > 0) engine.seek((Number(sliderEl.value) / 100) * dur);
      });
      sliderEl.addEventListener('blur', () => { ui[flagKey] = false; });
    }

    // Dock controls
    $('dock-play')?.addEventListener('click', () => engine.togglePlay());
    $('dock-prev')?.addEventListener('click', () => engine.prev());
    $('dock-next')?.addEventListener('click', () => engine.next());
    $('dock-shuffle')?.addEventListener('click', () => engine.toggleShuffle());
    $('dock-repeat')?.addEventListener('click', () => engine.cycleRepeat());
    $('dock-mute')?.addEventListener('click', () => engine.toggleMute());
    $('dock-volume')?.addEventListener('input', ev => engine.setVolume(ev.target.value));
    bindSeekSlider($('dock-seek'), $('dock-elapsed'), 'isSeekingDock');
    $('dock-heart')?.addEventListener('click', ev => {
      ev.stopPropagation();
      const t = engine.getSnapshot().track;
      if (t) toggleStarSong(t.id, Boolean(t.starred));
    });
    $('dock-quality')?.addEventListener('click', () => openSignalPathModal());
    $('dock-sleep-pill')?.addEventListener('click', () => openSettingsModal('playback'));
    $('dock-speed-pill')?.addEventListener('click', () => openSettingsModal('playback'));

    // Queue drawer
    function toggleQueueDrawer(forceState) {
      const bd = $('queue-drawer-backdrop');
      const open = forceState !== undefined ? forceState : bd.hidden;
      bd.hidden = !open;
      doc.body.classList.toggle('queue-open', open);
      syncOverlayScrollLock();
      if (open) renderQueueList($('queue-drawer-list'), engine.getSnapshot());
    }
    $('dock-queue-btn')?.addEventListener('click', () => toggleQueueDrawer());
    $('queue-close-btn')?.addEventListener('click', () => toggleQueueDrawer(false));
    $('queue-clear-btn')?.addEventListener('click', clearQueueWithUndo);
    $('queue-save-btn')?.addEventListener('click', () => {
      const ids = engine.getSnapshot().queue.map(t => t.id).filter(Boolean);
      if (!ids.length) { toast('Queue is empty.'); return; }
      openCreatePlaylistModal(ids);
    });
    $('queue-autoradio-toggle')?.addEventListener('change', ev => {
      prefs?.setUser?.({ autoRadio: ev.target.checked });
      toast(`Endless Auto-Radio ${ev.target.checked ? 'enabled' : 'paused'}.`);
    });
    doc.querySelectorAll('.queue-tab').forEach(tabBtn => {
      tabBtn.addEventListener('click', () => {
        ui.queueTab = tabBtn.dataset.queueTab || 'upnext';
        doc.querySelectorAll('.queue-tab').forEach(b => {
          const active = b === tabBtn;
          b.classList.toggle('active', active);
          b.setAttribute('aria-selected', String(active));
        });
        renderQueueList($('queue-drawer-list'), engine.getSnapshot());
      });
    });
    $('queue-drawer-backdrop')?.addEventListener('click', ev => {
      if (ev.target === $('queue-drawer-backdrop')) toggleQueueDrawer(false);
    });

    function bindQueueListClicks(el) {
      el?.addEventListener('click', ev => {
        const up = ev.target.closest('[data-q-up]');
        if (up) {
          ev.stopPropagation();
          const idx = Number(up.dataset.qUp);
          engine.moveTrack(idx, idx - 1);
          return;
        }
        const down = ev.target.closest('[data-q-down]');
        if (down) {
          ev.stopPropagation();
          const idx = Number(down.dataset.qDown);
          engine.moveTrack(idx, idx + 1);
          return;
        }
        const rm = ev.target.closest('[data-q-remove]');
        if (rm) { ev.stopPropagation(); engine.removeAt(Number(rm.dataset.qRemove)); return; }
        const hPlay = ev.target.closest('[data-h-play]');
        if (hPlay) {
          const track = engine.getSnapshot().history?.[Number(hPlay.dataset.hPlay)];
          if (track) engine.playTracks([track], 0);
          return;
        }
        const jump = ev.target.closest('[data-q-jump]');
        if (jump) engine.jumpTo(Number(jump.dataset.qJump));
      });
      el?.addEventListener('keydown', ev => {
        const jump = ev.target.closest('[data-q-jump]');
        if (jump && ev.altKey && (ev.key === 'ArrowUp' || ev.key === 'ArrowDown')) {
          ev.preventDefault();
          const idx = Number(jump.dataset.qJump);
          const nextIdx = ev.key === 'ArrowUp' ? idx - 1 : idx + 1;
          engine.moveTrack(idx, nextIdx);
          return;
        }
        if ((ev.key !== 'Enter' && ev.key !== ' ') || ev.target.closest('button')) return;
        const hPlay = ev.target.closest('[data-h-play]');
        if (hPlay) {
          ev.preventDefault();
          const track = engine.getSnapshot().history?.[Number(hPlay.dataset.hPlay)];
          if (track) engine.playTracks([track], 0);
          return;
        }
        if (jump) { ev.preventDefault(); engine.jumpTo(Number(jump.dataset.qJump)); }
      });
    }
    bindQueueListClicks($('queue-drawer-list'));
    bindQueueListClicks($('imm-queue-panel'));

    // Immersive Now Playing
    function setImmersiveOpen(open) {
      $('immersive-view').hidden = !open;
      syncOverlayScrollLock();
      if (open) {
        ui.lastQueueSig = '';
        renderPlayerChrome(engine.getSnapshot());
        if (ui.immTab === 'queue') renderQueueList($('imm-queue-panel'), engine.getSnapshot());
      }
    }
    $('dock-open-now')?.addEventListener('click', () => {
      if (engine.getSnapshot().track || engine.getSnapshot().activeRadio) setImmersiveOpen(true);
    });
    $('dock-lyrics-btn')?.addEventListener('click', () => setImmersiveOpen(true));
    $('dock-expand')?.addEventListener('click', () => setImmersiveOpen(true));
    $('imm-close')?.addEventListener('click', () => setImmersiveOpen(false));
    $('imm-play')?.addEventListener('click', () => engine.togglePlay());
    $('imm-prev')?.addEventListener('click', () => engine.prev());
    $('imm-next')?.addEventListener('click', () => engine.next());
    $('imm-shuffle')?.addEventListener('click', () => engine.toggleShuffle());
    $('imm-repeat')?.addEventListener('click', () => engine.cycleRepeat());
    $('imm-quality')?.addEventListener('click', () => openSignalPathModal());
    $('imm-codec-badge')?.addEventListener('click', () => openSignalPathModal());
    bindSeekSlider($('imm-seek'), $('imm-elapsed'), 'isSeekingImm');
    $('imm-heart')?.addEventListener('click', () => {
      const t = engine.getSnapshot().track;
      if (t) toggleStarSong(t.id, Boolean(t.starred));
    });
    $('imm-rating')?.addEventListener('click', ev => {
      const btn = ev.target.closest('[data-rate-song]');
      if (btn) rateSong(btn.dataset.rateSong, Number(btn.dataset.rateVal));
    });
    $('imm-share')?.addEventListener('click', () => {
      const t = engine.getSnapshot().track;
      if (t) openShareModal([t.id], `${t.title}${t.artist ? ` - ${t.artist}` : ''}`);
    });
    $('imm-add-pl')?.addEventListener('click', () => {
      const t = engine.getSnapshot().track;
      if (t) openAddToPlaylistModal(t.id);
    });
    $('imm-lyrics-panel')?.addEventListener('click', ev => {
      if (prefs?.getUser?.().lyricsClickToSeek === false) return;
      const line = ev.target.closest('.lyric-line[data-lyric-time]');
      if (line) engine.seek(Number(line.dataset.lyricTime));
    });
    doc.querySelectorAll('.imm-tab').forEach(tabBtn => {
      tabBtn.addEventListener('click', () => {
        ui.immTab = tabBtn.dataset.immTab;
        doc.querySelectorAll('.imm-tab').forEach(b => {
          const active = b === tabBtn;
          b.classList.toggle('active', active);
          b.setAttribute('aria-selected', String(active));
        });
        $('imm-lyrics-panel').hidden = ui.immTab !== 'lyrics';
        $('imm-queue-panel').hidden = ui.immTab !== 'queue';
        if (ui.immTab === 'queue') renderQueueList($('imm-queue-panel'), engine.getSnapshot());
      });
    });

    // Modal close handlers
    $('modal-close')?.addEventListener('click', () => closeModal());
    $('modal-backdrop')?.addEventListener('click', ev => {
      if (ev.target === $('modal-backdrop') || ev.target.closest('[data-close-modal]')) closeModal();
    });

    // Global keyboard shortcuts (with modal focus trap, modifier guards, and Undo)
    doc.addEventListener('keydown', ev => {
      const tag = (ev.target?.tagName || '').toLowerCase();
      const typing = tag === 'input' || tag === 'textarea' || tag === 'select' || Boolean(ev.target?.isContentEditable);

      if (ev.key === 'Tab' && !$('modal-backdrop').hidden) {
        const focusables = getFocusable($('modal-backdrop'));
        if (focusables.length > 0) {
          const first = focusables[0];
          const last = focusables[focusables.length - 1];
          if (ev.shiftKey && doc.activeElement === first) {
            ev.preventDefault();
            last.focus();
          } else if (!ev.shiftKey && doc.activeElement === last) {
            ev.preventDefault();
            first.focus();
          }
        }
        return;
      }

      if (ev.key === 'Escape') {
        if (!$('modal-backdrop').hidden) closeModal();
        else if (!$('immersive-view').hidden) setImmersiveOpen(false);
        else if (!$('queue-drawer-backdrop').hidden) toggleQueueDrawer(false);
        return;
      }

      if (typing) return;

      // Cmd/Ctrl+Z triggers queue Undo when available
      if ((ev.ctrlKey || ev.metaKey) && !ev.altKey && (ev.key === 'z' || ev.key === 'Z')) {
        if (runUndo()) ev.preventDefault();
        return;
      }

      if (ev.ctrlKey || ev.metaKey || ev.altKey) return;

      // WCAG 2.1.4: allow listeners to disable single-key shortcuts cleanly
      if (prefs?.getDevice?.().singleKeyShortcuts === false) return;

      if (ev.key === ' ') {
        if (ev.target?.closest?.('button, a, [role="button"]')) return;
        ev.preventDefault();
        engine.togglePlay();
      } else if (ev.key === 'k' || ev.key === 'K') {
        engine.togglePlay();
      } else if (ev.key === '/') {
        ev.preventDefault();
        $('global-search')?.focus();
      } else if (ev.key === '?') {
        ev.preventDefault();
        openShortcutsModal();
      } else if (ev.key === ',') {
        ev.preventDefault();
        openSettingsModal('playback');
      } else if (ev.key === 'i' || ev.key === 'I') {
        openSignalPathModal();
      } else if (ev.key === 'q' || ev.key === 'Q') {
        toggleQueueDrawer();
      } else if (ev.key === 'f' || ev.key === 'F') {
        setImmersiveOpen($('immersive-view').hidden);
      } else if (ev.key === 'm' || ev.key === 'M') {
        engine.toggleMute();
      } else if (ev.key === 's' || ev.key === 'S') {
        engine.toggleShuffle();
      } else if (ev.key === 'r' || ev.key === 'R') {
        engine.cycleRepeat();
      } else if (ev.key === 'n' || ev.key === 'N') {
        engine.next();
      } else if (ev.key === 'p' || ev.key === 'P') {
        engine.prev();
      } else if (ev.key === 'l' || ev.key === 'L') {
        const t = engine.getSnapshot().track;
        if (t) toggleStarSong(t.id, Boolean(t.starred));
      } else if (ev.key === 'ArrowRight') {
        if (ev.shiftKey) engine.next();
        else engine.seek(engine.getSnapshot().currentTime + 10);
      } else if (ev.key === 'ArrowLeft') {
        if (ev.shiftKey) engine.prev();
        else engine.seek(engine.getSnapshot().currentTime - 10);
      }
    });

    // Boot session check: only drop saved credentials on explicit Subsonic auth errors (40/41/42/44).
    async function bootSession() {
      if (!client.isSignedIn()) {
        showAuthScreen();
        return;
      }
      try {
        await client.ping();
        await enterApp();
      } catch (err) {
        if (isSubsonicAuthError(err)) {
          client.signOut();
          showAuthScreen('Your previous session expired. Sign in again to continue.');
          return;
        }
        showShell();
        setError(
          err?.message || 'Could not reach your Octo server. Your sign-in is still saved.',
          () => bootSession(),
        );
      }
    }

    // Register PWA Service Worker (shell cache only, strict bypass for /rest/* and /api/*)
    if (typeof navigator !== 'undefined' && navigator.serviceWorker && typeof navigator.serviceWorker.register === 'function') {
      navigator.serviceWorker.register('/player/sw.js', { scope: '/player' }).catch(() => {});
    }

    bootSession();
  }

  root.OctoWebPlayer = {
    fmtTime,
    fmtTotalDuration,
    greetingForHour,
    formatCodecBadge,
    initials,
    isSubsonicAuthError,
    parseRouteHash,
    boot,
  };

  if (typeof document !== 'undefined') {
    if (document.readyState === 'loading') {
      document.addEventListener('DOMContentLoaded', boot);
    } else {
      boot();
    }
  }
})(typeof window !== 'undefined' ? window : globalThis);
