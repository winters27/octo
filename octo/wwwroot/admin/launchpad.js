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

    const scanning = Boolean(mb ? mb.scanning : (isOcto && statusData?.library?.scanning));

    const playerUrl = safeLaunchUrl(opts?.playerUrl || statusData?.playerUrl) || '/player/';
    const rawWebUrl = mb && 'webUrl' in mb
      ? mb.webUrl
      : (isOcto ? playerUrl : (currentSettings?.Subsonic?.Url || null));
    const webUrl = isOcto && rawWebUrl === '/player/' ? playerUrl : safeLaunchUrl(rawWebUrl);

    const tracks = numOrNull(mb && 'tracks' in mb ? mb.tracks : (isOcto ? statusData?.library?.songs : null));
    const albums = numOrNull(mb && 'albums' in mb ? mb.albums : (isOcto ? statusData?.library?.albums : null));
    const artists = numOrNull(mb && 'artists' in mb ? mb.artists : (isOcto ? statusData?.library?.artists : null));
    const streamingTracks = numOrNull(mb && 'streamingTracks' in mb ? mb.streamingTracks : null);

    const rawName = String(mb?.name || '').trim();
    const sidebarTitle = isOcto
      ? 'Web Player'
      : kind === 'navidrome'
        ? 'Navidrome'
        : (rawName || 'Music Server');
    const heroTitle = isOcto
      ? 'Web Player'
      : kind === 'navidrome'
        ? 'Navidrome'
        : (rawName || 'Music Server');

    let statusKind = 'ok';
    let statusLabel = isOcto ? 'Online' : 'Connected';
    if (!configured) {
      statusKind = 'off';
      statusLabel = 'Not configured';
    } else if (!connected) {
      statusKind = 'bad';
      statusLabel = 'Offline';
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
          : (host || 'External music server');

    const canLaunch = Boolean(webUrl) && (isOcto || connected);
    const ctaLabel = !configured
      ? 'Set up server'
      : !canLaunch
        ? 'Check server'
        : isOcto
          ? 'Open Player'
          : kind === 'navidrome'
            ? 'Open Navidrome'
            : `Open ${rawName || 'Library'}`;

    let quickLine = '';
    if (!configured) {
      quickLine = 'Set up your music server';
    } else if (!connected) {
      quickLine = 'Check server connection';
    } else if (scanning && tracks !== null) {
      quickLine = `Scanning · ${fmtNum(tracks)} ${tracks === 1 ? 'track' : 'tracks'}`;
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
      scanning,
      statusKind,
      statusLabel,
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
      showMoveShortcut: isOcto && tracks === 0,
    };
  }

  function renderEmblem(kind, sizeClass) {
    if (kind === 'octo') {
      return `<span class="lp-emblem ${sizeClass} is-octo" aria-hidden="true"><img src="/Assets/octo_logo.png" alt="" class="lp-emblem-img" /></span>`;
    }
    const symbolId = kind === 'navidrome' ? 'b-navidrome' : 'b-mig-opensubsonic';
    return `<span class="lp-emblem ${sizeClass} is-${esc(kind)}" aria-hidden="true"><svg class="lp-emblem-svg"><use href="#${symbolId}"/></svg></span>`;
  }

  function renderArrowIcon(isExternal) {
    if (isExternal) {
      return '<svg class="lp-arrow" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"/><polyline points="15 3 21 3 21 9"/><line x1="10" y1="14" x2="21" y2="3"/></svg>';
    }
    return '<svg class="lp-arrow" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polygon points="6 4 20 12 6 20 6 4"/></svg>';
  }

  function renderSidebarMarkup(model) {
    const tag = model.canLaunch ? 'a' : 'button';
    const attrs = model.canLaunch
      ? `href="${esc(model.webUrl)}"${model.externalTarget ? ' target="_blank" rel="noopener noreferrer"' : ''}`
      : 'type="button" data-lp-open-tab="subsonic"';
    const ariaLabel = `${model.sidebarTitle} (${model.statusLabel}) - ${model.quickLine}`;

    const playerCard = !model.isOcto
      ? `
      <a class="lp-side-card is-octo is-compact lp-side-player-link" href="${esc(model.playerUrl)}" aria-label="Open Web Player" title="Open Web Player">
        <div class="lp-side-top">
          ${renderEmblem('octo', 'lp-emblem-xs')}
          <div class="lp-side-head">
            <div class="lp-side-title-row">
              <span class="lp-side-title">Web Player</span>
            </div>
          </div>
          <span class="lp-side-launch" aria-hidden="true">${renderArrowIcon(false)}</span>
        </div>
      </a>`
      : '';

    return `
      <${tag} class="lp-side-card is-${esc(model.kind)} is-state-${esc(model.statusKind)}" ${attrs} aria-label="${esc(ariaLabel)}" title="${esc(ariaLabel)}">
        <div class="lp-side-top">
          ${renderEmblem(model.kind, 'lp-emblem-sm')}
          <div class="lp-side-head">
            <div class="lp-side-title-row">
              <span class="lp-side-title">${esc(model.sidebarTitle)}</span>
              <span class="lp-dot is-${esc(model.statusKind)}" aria-hidden="true"></span>
            </div>
            <div class="lp-side-meta">${esc(model.quickLine)}</div>
          </div>
          <span class="lp-side-launch" aria-hidden="true">${renderArrowIcon(model.externalTarget)}</span>
        </div>
      </${tag}>${playerCard}`;
  }

  function renderGearIcon() {
    return '<svg class="lp-settings-ic" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09a1.65 1.65 0 0 0-1-1.51 1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09a1.65 1.65 0 0 0 1.51-1 1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33h.01a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82v.01a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"/></svg>';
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

    const primaryCta = model.canLaunch
      ? `<a class="btn btn-primary lp-hero-cta" id="status-player-launch-btn" href="${esc(model.webUrl)}"${model.externalTarget ? ' target="_blank" rel="noopener noreferrer"' : ''}>
          ${renderArrowIcon(model.externalTarget)}
          <span>${esc(model.ctaLabel)}</span>
        </a>`
      : `<button type="button" class="btn btn-primary lp-hero-cta" id="status-player-launch-btn" data-lp-open-tab="subsonic">
          <span>${esc(model.ctaLabel)}</span>
        </button>`;

    const secondaryCta = !model.isOcto && model.configured
      ? `<a class="btn lp-hero-secondary" href="${esc(model.playerUrl)}">
          ${renderArrowIcon(false)}
          <span>Open Web Player</span>
        </a>`
      : '';

    const moveShortcut = model.showMoveShortcut
      ? '<button type="button" class="lp-settings-link" data-lp-open-tab="subsonic" data-lp-focus="move-to-octo-hub">Move music here</button>'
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
      </div>`;
  }

  function wireOpenTabDelegation(el, onOpenTab, doc) {
    if (!el || el.dataset?.lpDelegated === '1') return;
    if (el.dataset) el.dataset.lpDelegated = '1';
    el.addEventListener('click', (ev) => {
      const btn = ev.target?.closest?.('[data-lp-open-tab]');
      if (!btn) return;
      const tab = btn.getAttribute('data-lp-open-tab');
      const focusId = btn.getAttribute('data-lp-focus');
      if (typeof onOpenTab === 'function' && tab) {
        onOpenTab(tab);
        if (focusId && doc) {
          const target = doc.getElementById(focusId);
          if (target && typeof target.scrollIntoView === 'function') {
            setTimeout(() => target.scrollIntoView({ behavior: 'smooth', block: 'start' }), 60);
          }
        }
      }
    });
  }

  function renderMobilePillMarkup(model) {
    const tag = model.canLaunch ? 'a' : 'button';
    const attrs = model.canLaunch
      ? `href="${esc(model.webUrl)}"${model.externalTarget ? ' target="_blank" rel="noopener noreferrer"' : ''}`
      : 'type="button" data-lp-open-tab="subsonic"';
    const shortLabel = model.isOcto ? 'Player' : model.kind === 'navidrome' ? 'Navidrome' : 'Library';
    const ariaLabel = `${model.sidebarTitle} (${model.statusLabel}) - ${model.quickLine}`;
    const playerPill = !model.isOcto && model.configured
      ? `
      <a class="lp-mobile-pill is-octo" href="${esc(model.playerUrl)}" aria-label="Open Web Player" title="Open Web Player">
        ${renderEmblem('octo', 'lp-emblem-xs')}
        <span class="lp-mobile-label">Player</span>
      </a>`
      : '';
    return `
      <${tag} class="lp-mobile-pill is-${esc(model.kind)} is-state-${esc(model.statusKind)}" ${attrs} aria-label="${esc(ariaLabel)}" title="${esc(ariaLabel)}">
        ${renderEmblem(model.kind, 'lp-emblem-xs')}
        <span class="lp-mobile-label">${esc(shortLabel)}</span>
        <span class="lp-dot is-${esc(model.statusKind)}" aria-hidden="true"></span>
      </${tag}>${playerPill}`;
  }

  function apply(doc, statusData, currentSettings, opts) {
    if (!doc) return null;
    const model = normalizeBackend(statusData, currentSettings, opts);
    const onOpenTab = opts?.onOpenTab;

    const sideSlot = doc.getElementById('sidebar-player-launchpad');
    if (sideSlot) {
      sideSlot.innerHTML = renderSidebarMarkup(model);
      sideSlot.hidden = false;
      wireOpenTabDelegation(sideSlot, onOpenTab, doc);
    }

    const mobileSlot = doc.getElementById('mobile-player-launchpad');
    if (mobileSlot) {
      mobileSlot.innerHTML = renderMobilePillMarkup(model);
      mobileSlot.hidden = false;
      wireOpenTabDelegation(mobileSlot, onOpenTab, doc);
    }

    const heroSlot = doc.getElementById('status-player-hero');
    if (heroSlot) {
      heroSlot.innerHTML = renderHeroMarkup(model);
      heroSlot.hidden = false;
      wireOpenTabDelegation(heroSlot, onOpenTab, doc);
    }

    return model;
  }

  root.OctoLaunchpad = {
    normalizeBackend,
    safeLaunchUrl,
    renderSidebarMarkup,
    renderMobilePillMarkup,
    renderHeroMarkup,
    apply,
  };
})(typeof window !== 'undefined' ? window : globalThis);
