// Dynamic Web Player & Music Library Launchpad for Octo Admin (Sidebar card + Status hero).
(function (root) {
  'use strict';

  function esc(value) {
    return String(value ?? '')
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
  }

  function fmtNum(n) {
    const num = Number(n);
    if (!Number.isFinite(num)) return '0';
    return num.toLocaleString('en-US');
  }

  function fmtCompact(n) {
    const num = Number(n);
    if (!Number.isFinite(num)) return '0';
    if (num >= 1000000) return `${(num / 1000000).toFixed(1).replace(/\.0$/, '')}M`;
    if (num >= 10000) return `${(num / 1000).toFixed(num >= 100000 ? 0 : 1).replace(/\.0$/, '')}k`;
    if (num >= 1000) return `${(num / 1000).toFixed(1).replace(/\.0$/, '')}k`;
    return fmtNum(num);
  }

  function isLoopbackHost(hostname) {
    const h = String(hostname || '').trim().toLowerCase().replace(/^\[|\]$/g, '');
    return h === 'localhost' || h === '127.0.0.1' || h === '::1';
  }

  function safeLaunchUrl(raw) {
    const trimmed = String(raw || '').trim();
    if (!trimmed) return null;
    if (trimmed.startsWith('/') && !/^\/[/\\]/.test(trimmed)) {
      return trimmed;
    }
    try {
      const parsed = new URL(trimmed);
      if (parsed.protocol === 'http:' || parsed.protocol === 'https:') {
        parsed.username = '';
        parsed.password = '';
        const host = parsed.hostname.toLowerCase();
        const browserHost = String(root.location?.hostname || '').trim();
        const isUnreachableLocal =
          host === 'host.docker.internal' ||
          (!host.includes('.') && !host.includes(':') && host !== 'localhost') ||
          (isLoopbackHost(host) && browserHost && !isLoopbackHost(browserHost));
        if (isUnreachableLocal && browserHost) {
          parsed.hostname = browserHost.includes(':') && !browserHost.startsWith('[')
            ? `[${browserHost}]`
            : browserHost;
        }
        return parsed.href.replace(/\/+$/, '');
      }
    } catch (_) {
      return null;
    }
    return null;
  }

  function hostLabelOf(url) {
    if (!url || url.startsWith('/')) return '';
    try {
      const parsed = new URL(url);
      return parsed.host || '';
    } catch (_) {
      return '';
    }
  }

  const DISMISS_UPGRADE_KEY = 'octo.admin.dismissMoveToOcto';
  const LIVE_STATE_KEY = 'octo.player.liveState.v1';
  const LIVE_CHANNEL_NAME = 'octo-live-playback';
  const LIVE_STATE_MAX_AGE_MS = 6 * 60 * 60 * 1000;

  let lastApplyState = null;
  let liveListenersWired = false;

  function sanitizeLivePlayback(raw, nowMs) {
    let parsed = raw;
    if (typeof parsed === 'string') {
      try {
        parsed = JSON.parse(parsed);
      } catch (_) {
        return null;
      }
    }
    if (!parsed || typeof parsed !== 'object') return null;
    const title = String(parsed.title || '').trim();
    if (!title) return null;
    const now = Number.isFinite(Number(nowMs)) ? Number(nowMs) : Date.now();
    if (parsed.updatedAt !== undefined && parsed.updatedAt !== null) {
      const ts = Number(parsed.updatedAt);
      if (!Number.isFinite(ts) || now - ts > LIVE_STATE_MAX_AGE_MS || ts > now + 5 * 60 * 1000) {
        return null;
      }
    }
    const rawCover = String(parsed.coverUrl || '').trim();
    const coverUrl = rawCover ? (safeLaunchUrl(rawCover) || '') : '';
    return {
      title,
      artist: String(parsed.artist || '').trim(),
      coverUrl,
      playing: Boolean(parsed.playing),
      isRadio: Boolean(parsed.isRadio),
    };
  }

  function readLivePlayback(opts) {
    if (opts && Object.prototype.hasOwnProperty.call(opts, 'livePlayback')) {
      return sanitizeLivePlayback(opts.livePlayback, opts.nowMs);
    }
    try {
      const store = opts?.storage || root.localStorage;
      if (!store || typeof store.getItem !== 'function') return null;
      const raw = store.getItem(LIVE_STATE_KEY);
      if (!raw) return null;
      return sanitizeLivePlayback(raw, opts?.nowMs);
    } catch (_) {
      return null;
    }
  }

  function isUpgradeDismissed(storage) {
    try {
      const store = storage || root.localStorage;
      return Boolean(store && store.getItem(DISMISS_UPGRADE_KEY) === '1');
    } catch (_) {
      return false;
    }
  }

  function numOrNull(v) {
    if (v === null || v === undefined || v === '') return null;
    const n = Number(v);
    return Number.isFinite(n) && n >= 0 ? n : null;
  }

  function normalizeBackend(statusData, currentSettings, opts) {
    const mb = statusData && typeof statusData === 'object' ? statusData.musicBackend : null;
    const rawMode = String(
      (mb && mb.kind) ||
      statusData?.serverMode ||
      currentSettings?.Server?.Mode ||
      'octo'
    ).trim().toLowerCase();

    const kind = rawMode === 'octo' ? 'octo' : rawMode === 'subsonic' ? 'subsonic' : 'navidrome';
    const isOcto = kind === 'octo';
    const navProbe = statusData?.services?.navidrome || null;

    const configured = mb && typeof mb.configured === 'boolean'
      ? mb.configured
      : (isOcto ? true : Boolean(String(currentSettings?.Subsonic?.Url || '').trim()));

    const connected = mb && typeof mb.connected === 'boolean'
      ? mb.connected
      : (isOcto ? true : Boolean(configured && navProbe?.ok));
    const warning = Boolean(!isOcto && (navProbe?.warning === true || navProbe?.state === 'warn' || mb?.warning === true));

    const scanning = Boolean(mb && 'scanning' in mb ? mb.scanning : (isOcto && statusData?.library?.scanning));

    const playerUrl = safeLaunchUrl(opts?.playerUrl || statusData?.playerUrl) || '/player/';
    const rawWebUrl = mb && 'webUrl' in mb
      ? mb.webUrl
      : (isOcto ? playerUrl : (currentSettings?.Subsonic?.Url || null));
    const webUrl = isOcto && rawWebUrl === '/player/' ? playerUrl : safeLaunchUrl(rawWebUrl);

    const tracks = numOrNull(mb && 'tracks' in mb ? mb.tracks : (isOcto ? statusData?.library?.songs : null));
    const albums = numOrNull(mb && 'albums' in mb ? mb.albums : (isOcto ? statusData?.library?.albums : null));
    const artists = numOrNull(mb && 'artists' in mb ? mb.artists : (isOcto ? statusData?.library?.artists : null));
    const streamingTracks = numOrNull(mb && 'streamingTracks' in mb ? mb.streamingTracks : null);
    const scanPhaseRaw = mb?.scanPhase ?? statusData?.library?.scanPhase;
    const scanPhase = typeof scanPhaseRaw === 'string' && scanPhaseRaw.trim() ? scanPhaseRaw.trim() : null;
    const scanListed = numOrNull(mb?.scanListed ?? statusData?.library?.scanListed);
    const scanRead = numOrNull(mb?.scanRead ?? statusData?.library?.scanRead);
    const scanTotal = numOrNull(mb?.scanTotal ?? statusData?.library?.scanTotal);

    const rawName = String(mb?.name || '').trim();
    const serverName = isOcto
      ? 'Octo'
      : kind === 'navidrome'
        ? 'Navidrome'
        : (rawName || 'Music Server');
    const sidebarTitle = isOcto ? 'Web Player' : serverName;
    const heroTitle = isOcto ? 'Web Player' : serverName;

    let statusKind = 'ok';
    let statusLabel = isOcto ? 'Online' : 'Connected';
    if (!configured) {
      statusKind = 'off';
      statusLabel = 'Not configured';
    } else if (!connected) {
      statusKind = 'bad';
      statusLabel = 'Offline';
    } else if (warning) {
      statusKind = 'warn';
      statusLabel = 'Action needed';
    } else if (scanning) {
      statusKind = 'scanning';
      statusLabel = 'Scanning';
    }

    const host = hostLabelOf(webUrl);
    const subtitle = isOcto
      ? 'Personal catalog & streaming library'
      : !configured
        ? 'Connect your external Navidrome or OpenSubsonic server to browse and listen.'
        : !connected
          ? (mb?.detail || navProbe?.detail || (host ? `Cannot reach ${host} right now.` : 'Server did not answer the connection check.'))
          : warning
            ? (navProbe?.detail || mb?.detail || host || 'External music server')
            : (host || 'External music server');

    const canLaunch = Boolean(webUrl) && (isOcto || connected);
    const ctaLabel = !configured
      ? 'Set up server'
      : isOcto
        ? 'Open Player'
        : !connected
          ? 'Check server'
          : 'Open Web Player';

    let quickLine = '';
    if (!configured) {
      quickLine = 'Set up your music server';
    } else if (!connected) {
      quickLine = 'Check server connection';
    } else if (scanning) {
      if (scanTotal !== null && scanTotal > 0) {
        quickLine = `Scanning · ${fmtNum(scanRead ?? 0)} / ${fmtNum(scanTotal)} tracks`;
      } else if (scanListed !== null && scanListed > 0) {
        quickLine = `Scanning · ${fmtNum(scanListed)} files found`;
      } else if (tracks !== null && tracks > 0) {
        quickLine = `Scanning · ${fmtNum(tracks)} ${tracks === 1 ? 'track' : 'tracks'}`;
      } else {
        quickLine = 'Scanning library...';
      }
    } else if (tracks !== null && albums !== null) {
      if (tracks === 0 && streamingTracks && streamingTracks > 0) {
        quickLine = `${fmtNum(streamingTracks)} streaming ${streamingTracks === 1 ? 'track' : 'tracks'}`;
      } else if (tracks === 0) {
        quickLine = 'Ready to add music';
      } else if (tracks >= 10000) {
        quickLine = `${fmtCompact(tracks)} · ${fmtCompact(albums)} ${albums === 1 ? 'album' : 'albums'}`;
      } else {
        quickLine = `${fmtNum(tracks)} ${tracks === 1 ? 'track' : 'tracks'} · ${fmtNum(albums)} ${albums === 1 ? 'album' : 'albums'}`;
      }
    } else if (tracks !== null) {
      quickLine = tracks === 0
        ? 'Ready to add music'
        : tracks >= 10000
          ? `${fmtCompact(tracks)} tracks`
          : `${fmtNum(tracks)} ${tracks === 1 ? 'track' : 'tracks'}`;
    } else {
      quickLine = host || 'Open web library';
    }

    const stats = [];
    if (tracks !== null) stats.push({ label: 'Tracks', value: fmtNum(tracks) });
    if (albums !== null) stats.push({ label: 'Albums', value: fmtNum(albums) });
    if (artists !== null) stats.push({ label: 'Artists', value: fmtNum(artists) });
    if (streamingTracks !== null && streamingTracks > 0) {
      stats.push({ label: 'Streaming', value: fmtNum(streamingTracks), accent: true });
    }

    return {
      kind,
      isOcto,
      configured,
      connected,
      warning,
      scanning,
      scanPhase,
      scanListed,
      scanRead,
      scanTotal,
      statusKind,
      statusLabel,
      rawName,
      serverName,
      sidebarTitle,
      heroTitle,
      subtitle,
      webUrl,
      playerUrl,
      canLaunch,
      externalTarget: !isOcto && canLaunch,
      ctaLabel,
      quickLine,
      stats,
      showMoveShortcut: isOcto && !scanning && tracks === 0,
      showUpgradeCard: !isOcto && !isUpgradeDismissed(opts?.storage),
      livePlayback: readLivePlayback(opts),
    };
  }

  function renderEmblem(kind, sizeClass, coverUrl) {
    if (kind === 'octo') {
      if (coverUrl) {
        return `<span class="lp-emblem ${sizeClass} is-octo is-cover" aria-hidden="true"><img src="${esc(coverUrl)}" alt="" class="lp-emblem-cover" onerror="this.onerror=null;this.className='lp-emblem-img';this.src='/Assets/octo_logo.png'" /></span>`;
      }
      return `<span class="lp-emblem ${sizeClass} is-octo" aria-hidden="true"><img src="/Assets/octo_logo.png" alt="" class="lp-emblem-img" /></span>`;
    }
    const symbolId = kind === 'navidrome' ? 'b-navidrome' : 'b-mig-opensubsonic';
    return `<span class="lp-emblem ${sizeClass} is-${esc(kind)}" aria-hidden="true"><svg class="lp-emblem-svg"><use href="#${symbolId}"/></svg></span>`;
  }

  function renderLiveIndicator(live) {
    if (live && live.playing) {
      return '<span class="lp-live-eq" aria-hidden="true"><i></i><i></i><i></i></span>';
    }
    return '<span class="lp-live-paused" aria-hidden="true"></span>';
  }

  function renderArrowIcon(isExternal) {
    if (isExternal) {
      return '<svg class="lp-arrow" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"/><polyline points="15 3 21 3 21 9"/><line x1="10" y1="14" x2="21" y2="3"/></svg>';
    }
    return '<svg class="lp-arrow" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polygon points="6 4 20 12 6 20 6 4"/></svg>';
  }

  function renderWebPlayerSideCard(model) {
    const live = model.livePlayback;
    if (live) {
      const statusPrefix = live.playing ? 'Now playing' : 'Paused';
      const tooltip = `Web Player - ${statusPrefix}: ${live.title}${live.artist ? ` by ${live.artist}` : ''}`;
      const metaText = live.playing
        ? (live.artist || 'Playing in Web Player')
        : `Paused · ${live.artist || 'Web Player'}`;
      const liveClass = live.playing ? ' is-live-playing' : ' is-live-paused';
      return `
      <a class="lp-side-card is-octo is-state-${esc(model.statusKind)}${liveClass}" href="${esc(model.playerUrl)}" aria-label="${esc(tooltip)}" title="${esc(tooltip)}">
        <div class="lp-side-top">
          ${renderEmblem('octo', 'lp-emblem-sm', live.coverUrl)}
          <div class="lp-side-head">
            <div class="lp-side-title-row">
              <span class="lp-side-title">${esc(live.title)}</span>
              ${renderLiveIndicator(live)}
            </div>
            <div class="lp-side-meta">${esc(metaText)}</div>
          </div>
          <span class="lp-side-launch" aria-hidden="true">${renderArrowIcon(false)}</span>
        </div>
      </a>`;
    }

    const title = model.isOcto ? model.sidebarTitle : 'Web Player';
    const ariaLabel = `${title} (${model.statusLabel}) - ${model.quickLine}`;
    return `
      <a class="lp-side-card is-octo is-state-${esc(model.statusKind)}" href="${esc(model.playerUrl)}" aria-label="${esc(ariaLabel)}" title="${esc(ariaLabel)}">
        <div class="lp-side-top">
          ${renderEmblem('octo', 'lp-emblem-sm')}
          <div class="lp-side-head">
            <div class="lp-side-title-row">
              <span class="lp-side-title">${esc(title)}</span>
              <span class="lp-dot is-${esc(model.statusKind)}" aria-hidden="true"></span>
            </div>
            <div class="lp-side-meta">${esc(model.quickLine)}</div>
          </div>
          <span class="lp-side-launch" aria-hidden="true">${renderArrowIcon(false)}</span>
        </div>
      </a>`;
  }

  function renderSidebarMarkup(model) {
    const primaryCard = renderWebPlayerSideCard(model);
    if (model.isOcto) {
      return primaryCard;
    }

    const extTag = model.canLaunch ? 'a' : 'button';
    const extAttrs = model.canLaunch
      ? `href="${esc(model.webUrl)}" target="_blank" rel="noopener noreferrer"`
      : 'type="button" data-lp-open-tab="subsonic"';
    const extAria = `${model.serverName} (${model.statusLabel}) - ${model.quickLine}`;
    const extIcon = model.canLaunch ? renderArrowIcon(true) : renderGearIcon();

    return `${primaryCard}
      <${extTag} class="lp-side-card is-${esc(model.kind)} is-compact is-state-${esc(model.statusKind)}" ${extAttrs} aria-label="${esc(extAria)}" title="${esc(extAria)}">
        <div class="lp-side-top">
          ${renderEmblem(model.kind, 'lp-emblem-xs')}
          <div class="lp-side-head">
            <div class="lp-side-title-row">
              <span class="lp-side-title">${esc(model.serverName)}</span>
              <span class="lp-dot is-${esc(model.statusKind)}" aria-hidden="true"></span>
            </div>
          </div>
          <span class="lp-side-launch" aria-hidden="true">${extIcon}</span>
        </div>
      </${extTag}>`;
  }

  function renderGearIcon() {
    return '<svg class="lp-settings-ic" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09a1.65 1.65 0 0 0-1-1.51 1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09a1.65 1.65 0 0 0 1.51-1 1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33h.01a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82v.01a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"/></svg>';
  }

  function renderUpgradeCardMarkup(model) {
    if (!model || !model.showUpgradeCard) return '';
    const hasSpecificServer = (model.kind === 'navidrome' || Boolean(model.rawName)) && model.serverName !== 'Music Server';
    const title = hasSpecificServer
      ? `Move from ${model.serverName} to Octo`
      : 'Run your whole library in Octo';

    return `
      <aside class="lp-upgrade-card" data-lp-upgrade-card aria-label="Move to Octo built-in server">
        <button type="button" class="lp-upgrade-dismiss" data-lp-dismiss-upgrade aria-label="Dismiss Move to Octo card" title="Dismiss">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>
        </button>
        <div class="lp-upgrade-body">
          <span class="lp-upgrade-kicker">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polygon points="12 2 2 7 12 12 22 7 12 2"/><polyline points="2 17 12 22 22 17"/><polyline points="2 12 12 17 22 12"/></svg>
            <span>All-in-one server</span>
          </span>
          <h3 class="lp-upgrade-title">${esc(title)}</h3>
          <p class="lp-upgrade-desc">Drop the second server and unlock direct library control. Edit tags and artwork in place, catch missing metadata in Needs attention, build live smart playlists, and keep every playlist, favorite, rating, and play count intact.</p>
          <div class="lp-upgrade-chips">
            <span class="lp-upgrade-chip">
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 20h9"/><path d="M16.5 3.5a2.12 2.12 0 0 1 3 3L7 19l-4 1 1-4Z"/></svg>
              <span>Tag &amp; cover editor</span>
            </span>
            <span class="lp-upgrade-chip">
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 3l1.9 5.8H20l-4.9 3.6 1.9 5.8L12 14.6 7 18.2l1.9-5.8L4 8.8h6.1z"/></svg>
              <span>Needs attention</span>
            </span>
            <span class="lp-upgrade-chip">
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><line x1="8" y1="6" x2="21" y2="6"/><line x1="8" y1="12" x2="21" y2="12"/><line x1="8" y1="18" x2="21" y2="18"/><circle cx="3.5" cy="6" r="1.5"/><circle cx="3.5" cy="12" r="1.5"/><circle cx="3.5" cy="18" r="1.5"/></svg>
              <span>Smart playlists</span>
            </span>
            <span class="lp-upgrade-chip">
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="3" y="4" width="18" height="7" rx="2"/><rect x="3" y="13" width="18" height="7" rx="2"/><circle cx="7" cy="7.5" r="1"/><circle cx="7" cy="16.5" r="1"/></svg>
              <span>One server</span>
            </span>
          </div>
        </div>
        <div class="lp-upgrade-actions">
          <button type="button" class="btn btn-primary lp-upgrade-cta" data-lp-open-tab="migration">
            <span>Move to Octo</span>
            <svg class="lp-upgrade-cta-ic" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><line x1="5" y1="12" x2="19" y2="12"/><polyline points="12 5 19 12 12 19"/></svg>
          </button>
          <span class="lp-upgrade-trust">Read-only on your source · Backs up first</span>
        </div>
      </aside>`;
  }

  function renderHeroMarkup(model) {
    const metricStripHtml = model.stats.length
      ? `<div class="lp-metric-strip" style="--lp-cols:${model.stats.length}">
          ${model.stats.map((st) => `
            <div class="lp-metric${st.accent ? ' is-accent' : ''}">
              <span class="lp-metric-val">${esc(st.value)}</span>
              <span class="lp-metric-label">${esc(st.label)}</span>
            </div>`).join('')}
        </div>`
      : '';

    let primaryCta = '';
    let secondaryCta = '';

    if (model.isOcto) {
      primaryCta = `<a class="btn btn-primary lp-hero-cta" id="status-player-launch-btn" href="${esc(model.playerUrl)}">
          ${renderArrowIcon(false)}
          <span>Open Player</span>
        </a>`;
    } else if (!model.configured) {
      primaryCta = `<button type="button" class="btn btn-primary lp-hero-cta" id="status-player-launch-btn" data-lp-open-tab="subsonic">
          <span>Set up server</span>
        </button>`;
    } else if (!model.connected) {
      primaryCta = `<button type="button" class="btn btn-primary lp-hero-cta" id="status-player-launch-btn" data-lp-open-tab="subsonic">
          <span>Check server</span>
        </button>`;
      secondaryCta = `<a class="btn lp-hero-secondary" href="${esc(model.playerUrl)}">
          ${renderArrowIcon(false)}
          <span>Open Web Player</span>
        </a>`;
    } else if (model.warning) {
      primaryCta = `<button type="button" class="btn btn-primary lp-hero-cta" id="status-player-launch-btn" data-lp-open-tab="subsonic">
          <span>Fix server</span>
        </button>`;
      secondaryCta = `<a class="btn lp-hero-secondary" href="${esc(model.playerUrl)}">
          ${renderArrowIcon(false)}
          <span>Open Web Player</span>
        </a>`;
    } else {
      primaryCta = `<a class="btn btn-primary lp-hero-cta" id="status-player-launch-btn" href="${esc(model.playerUrl)}">
          ${renderArrowIcon(false)}
          <span>Open Web Player</span>
        </a>`;
      if (model.canLaunch) {
        secondaryCta = `<a class="btn lp-hero-secondary" href="${esc(model.webUrl)}" target="_blank" rel="noopener noreferrer">
          ${renderArrowIcon(true)}
          <span>Open ${esc(model.serverName)}</span>
        </a>`;
      }
    }

    const moveShortcut = model.showMoveShortcut
      ? '<button type="button" class="lp-settings-link" data-lp-open-tab="migration">Move music here</button>'
      : '';

    return `
      <div class="lp-hero-card is-${esc(model.kind)} is-state-${esc(model.statusKind)}" data-backend="${esc(model.kind)}">
        <div class="lp-hero-top">
          <div class="lp-hero-main">
            ${renderEmblem(model.kind, 'lp-emblem-lg')}
            <div class="lp-hero-copy">
              <div class="lp-hero-kicker-row">
                <span class="lp-status-pill is-${esc(model.statusKind)}">
                  <span class="lp-dot is-${esc(model.statusKind)}" aria-hidden="true"></span>
                  <span>${esc(model.statusLabel)}</span>
                </span>
              </div>
              <h2 class="lp-hero-title">${esc(model.heroTitle)}</h2>
              <p class="lp-hero-sub">${esc(model.subtitle)}</p>
            </div>
          </div>
          <div class="lp-hero-actions">
            <div class="lp-hero-cta-row">
              ${primaryCta}
              ${secondaryCta}
            </div>
            <div class="lp-hero-links">
              ${moveShortcut}
              <button type="button" class="lp-settings-link" data-lp-open-tab="subsonic" title="Configure music server settings">
                ${renderGearIcon()}
                <span>Server settings</span>
              </button>
            </div>
          </div>
        </div>
        ${metricStripHtml}
      </div>${renderUpgradeCardMarkup(model)}`;
  }

  function wireOpenTabDelegation(el, onOpenTab, doc, storage) {
    if (!el) return;
    el._lpHandlers = { onOpenTab, doc, storage };
    if (el.dataset?.lpDelegated === '1') return;
    if (el.dataset) el.dataset.lpDelegated = '1';
    el.addEventListener('click', (ev) => {
      const h = el._lpHandlers || {};
      const dismissBtn = ev.target?.closest?.('[data-lp-dismiss-upgrade]');
      if (dismissBtn) {
        try {
          const store = h.storage || root.localStorage;
          store?.setItem?.(DISMISS_UPGRADE_KEY, '1');
        } catch (_) {}
        const card = dismissBtn.closest?.('[data-lp-upgrade-card]') || el.querySelector?.('[data-lp-upgrade-card]');
        card?.remove?.();
        return;
      }
      const btn = ev.target?.closest?.('[data-lp-open-tab]');
      if (!btn) return;
      const tab = btn.getAttribute('data-lp-open-tab');
      const focusId = btn.getAttribute('data-lp-focus');
      if (typeof h.onOpenTab === 'function' && tab) {
        h.onOpenTab(tab);
        if (focusId && h.doc) {
          const target = h.doc.querySelector?.(`[data-spot="${focusId}"]`) || h.doc.getElementById?.(focusId);
          if (target && typeof target.scrollIntoView === 'function') {
            setTimeout(() => target.scrollIntoView({ behavior: 'smooth', block: 'start' }), 60);
          }
        }
      }
    });
  }

  function renderWebPlayerMobilePill(model) {
    const live = model.livePlayback;
    const title = model.isOcto ? model.sidebarTitle : 'Web Player';
    const ariaLabel = live
      ? `Web Player - ${live.playing ? 'Now playing' : 'Paused'}: ${live.title}${live.artist ? ` by ${live.artist}` : ''}`
      : `${title} (${model.statusLabel}) - ${model.quickLine}`;
    const liveClass = live ? (live.playing ? ' is-live-playing' : ' is-live-paused') : '';
    const badge = live ? renderLiveIndicator(live) : `<span class="lp-dot is-${esc(model.statusKind)}" aria-hidden="true"></span>`;
    return `
      <a class="lp-mobile-pill is-octo is-state-${esc(model.statusKind)}${liveClass}" href="${esc(model.playerUrl)}" aria-label="${esc(ariaLabel)}" title="${esc(ariaLabel)}">
        ${renderEmblem('octo', 'lp-emblem-xs', live ? live.coverUrl : '')}
        <span class="lp-mobile-label">Player</span>
        ${badge}
      </a>`;
  }

  function renderMobilePillMarkup(model) {
    const playerPill = renderWebPlayerMobilePill(model);
    if (model.isOcto) {
      return playerPill;
    }

    const extTag = model.canLaunch ? 'a' : 'button';
    const extAttrs = model.canLaunch
      ? `href="${esc(model.webUrl)}" target="_blank" rel="noopener noreferrer"`
      : 'type="button" data-lp-open-tab="subsonic"';
    const shortLabel = model.kind === 'navidrome'
      ? 'Navidrome'
      : (model.rawName && model.rawName.length <= 12 ? model.rawName : 'Server');
    const extAria = `${model.serverName} (${model.statusLabel}) - ${model.quickLine}`;

    return `${playerPill}
      <${extTag} class="lp-mobile-pill is-${esc(model.kind)} is-secondary is-state-${esc(model.statusKind)}" ${extAttrs} aria-label="${esc(extAria)}" title="${esc(extAria)}">
        ${renderEmblem(model.kind, 'lp-emblem-xs')}
        <span class="lp-mobile-label">${esc(shortLabel)}</span>
      </${extTag}>`;
  }

  function rerenderLiveSlots(overrideLive) {
    if (!lastApplyState || !lastApplyState.doc) return;
    const { doc, statusData, currentSettings, opts } = lastApplyState;
    const nextOpts = overrideLive !== undefined
      ? Object.assign({}, opts || {}, { livePlayback: overrideLive })
      : opts;
    const model = normalizeBackend(statusData, currentSettings, nextOpts);
    const onOpenTab = opts?.onOpenTab;
    const storage = opts?.storage;

    const sideSlot = doc.getElementById('sidebar-player-launchpad');
    if (sideSlot) {
      sideSlot.innerHTML = renderSidebarMarkup(model);
      sideSlot.hidden = false;
      wireOpenTabDelegation(sideSlot, onOpenTab, doc, storage);
    }

    const mobileSlot = doc.getElementById('mobile-player-launchpad');
    if (mobileSlot) {
      mobileSlot.innerHTML = renderMobilePillMarkup(model);
      mobileSlot.hidden = false;
      wireOpenTabDelegation(mobileSlot, onOpenTab, doc, storage);
    }
  }

  function ensureLiveListeners() {
    if (liveListenersWired) return;
    liveListenersWired = true;
    const BC = typeof root.BroadcastChannel === 'function'
      ? root.BroadcastChannel
      : (typeof BroadcastChannel === 'function' ? BroadcastChannel : null);
    if (BC) {
      try {
        const ch = new BC(LIVE_CHANNEL_NAME);
        ch.onmessage = (ev) => {
          const data = ev && ev.data;
          if (data && data.type === 'liveState') {
            rerenderLiveSlots(data.state ?? null);
          }
        };
      } catch (_) {}
    }
    if (typeof root.addEventListener === 'function') {
      try {
        root.addEventListener('storage', (ev) => {
          if (ev && ev.key === LIVE_STATE_KEY) {
            rerenderLiveSlots(undefined);
          }
        });
      } catch (_) {}
    }
  }

  function apply(doc, statusData, currentSettings, opts) {
    if (!doc) return null;
    lastApplyState = { doc, statusData, currentSettings, opts };
    ensureLiveListeners();

    const model = normalizeBackend(statusData, currentSettings, opts);
    const onOpenTab = opts?.onOpenTab;
    const storage = opts?.storage;

    const sideSlot = doc.getElementById('sidebar-player-launchpad');
    if (sideSlot) {
      sideSlot.innerHTML = renderSidebarMarkup(model);
      sideSlot.hidden = false;
      wireOpenTabDelegation(sideSlot, onOpenTab, doc, storage);
    }

    const mobileSlot = doc.getElementById('mobile-player-launchpad');
    if (mobileSlot) {
      mobileSlot.innerHTML = renderMobilePillMarkup(model);
      mobileSlot.hidden = false;
      wireOpenTabDelegation(mobileSlot, onOpenTab, doc, storage);
    }

    const heroSlot = doc.getElementById('status-player-hero');
    if (heroSlot) {
      heroSlot.innerHTML = renderHeroMarkup(model);
      heroSlot.hidden = false;
      wireOpenTabDelegation(heroSlot, onOpenTab, doc, storage);
    }

    return model;
  }

  root.OctoLaunchpad = {
    LIVE_STATE_KEY,
    normalizeBackend,
    safeLaunchUrl,
    sanitizeLivePlayback,
    renderSidebarMarkup,
    renderMobilePillMarkup,
    renderHeroMarkup,
    renderUpgradeCardMarkup,
    apply,
  };
})(typeof window !== 'undefined' ? window : globalThis);
