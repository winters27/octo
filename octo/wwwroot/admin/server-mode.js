// Octo vs Navidrome mode UI helpers for the Status and Music server pages.
(function (root) {
  'use strict';

  function normalizeMode(value) {
    return String(value || '').trim().toLowerCase() === 'octo' ? 'octo' : 'navidrome';
  }

  const OCTO_ICON_HTML = '<img src="/Assets/octo_logo.png" alt="" class="icon brand octo-mode-icon" />';
  const NAVIDROME_ICON_HTML = '<svg class="icon brand" aria-hidden="true"><use href="#b-navidrome"/></svg>';

  function applyStatusMode(doc, modeValue) {
    if (!doc) return;
    const isOcto = normalizeMode(modeValue) === 'octo';
    const iconHtml = isOcto ? OCTO_ICON_HTML : NAVIDROME_ICON_HTML;

    const card = doc.querySelector?.('.status-card[data-svc="navidrome"]');
    if (card) {
      const mark = card.querySelector?.('.status-card-mark');
      const title = card.querySelector?.('.status-card-title');
      const foot = card.querySelector?.('.status-card-foot');
      if (mark) mark.innerHTML = iconHtml;
      if (title) title.textContent = isOcto ? 'Octo library' : 'Navidrome';
      if (foot) foot.textContent = isOcto ? 'Built-in OpenSubsonic server' : 'Your music library';
    }

    const navBtn = doc.querySelector?.('.sidebar-nav-item[data-tab="subsonic"]');
    const navIconSlot =
      doc.getElementById?.('nav-music-server-icon') ||
      navBtn?.querySelector?.('.sidebar-nav-icon') ||
      doc.querySelector?.('.sidebar-nav-item[data-tab="subsonic"] .sidebar-nav-icon');
    if (navIconSlot) {
      navIconSlot.innerHTML = iconHtml;
    } else {
      const existingIcon = navBtn?.querySelector?.('.icon');
      if (existingIcon && typeof existingIcon.outerHTML === 'string') {
        existingIcon.outerHTML = iconHtml;
      }
    }

    const pageIcon = doc.querySelector?.('section[data-pane="subsonic"] .page-header .page-icon');
    if (pageIcon) {
      pageIcon.innerHTML = iconHtml;
    }

    const lead = doc.getElementById?.('point-at-octo-lead');
    if (lead) {
      lead.innerHTML = isOcto
        ? 'In your OpenSubsonic or Subsonic app, set the <strong>server address</strong> to Octo below.'
        : 'In your Subsonic app, set the <strong>server address</strong> to Octo rather than to Navidrome.';
    }
    const fine = doc.getElementById?.('point-at-octo-fine');
    if (fine) {
      fine.textContent = isOcto
        ? 'Sign in with an Octo account from the Users page, or with an OpenSubsonic API key.'
        : 'Sign in with your usual Navidrome username and password. An app pointed straight at Navidrome skips Octo, so it gets no discovery and no downloads on heart.';
    }
  }

  function applyMusicServerPane(doc, modeValue) {
    const isOcto = normalizeMode(modeValue) === 'octo';

    const subtitle = doc.getElementById('music-server-subtitle');
    if (subtitle) {
      subtitle.textContent = isOcto
        ? 'Octo serves your music library directly over OpenSubsonic, with no external music server required.'
        : 'The Navidrome server Octo sits in front of. Octo needs this before anything else.';
    }

    const navSection = doc.getElementById('navidrome-connection-section');
    if (navSection) navSection.hidden = isOcto;

    const octoCard = doc.getElementById('octo-mode-server-section');
    if (octoCard) octoCard.hidden = !isOcto;

    const proxyDesc = doc.querySelector?.('#trusted-proxies-form .set-info-d');
    if (proxyDesc) {
      proxyDesc.textContent = isOcto
        ? 'Addresses or networks, separated by commas. A request from one of them may name the real client address behind it.'
        : 'Addresses or networks, separated by commas. A request from one of them may name the person behind it, and Octo passes that address on to Navidrome.';
    }
  }

  function setupChecklistMusicRow(serverMode, navProbe, pending) {
    const isOcto = normalizeMode(serverMode) === 'octo';
    if (!navProbe) return pending;
    if (navProbe.ok) {
      return {
        state: 'ok',
        detail: isOcto
          ? (navProbe.detail || 'Octo is serving your library directly.')
          : 'Navidrome answers.',
      };
    }
    return {
      state: 'bad',
      detail: navProbe.detail || (isOcto ? 'Octo library is not ready.' : 'Not answering.'),
    };
  }

  // Parts of a pane whose per-item lists live in the web player in Octo mode: `hide` ids get
  // data-manage-hidden, `show` ids (cards that point at the player) are shown.
  const MANAGE_PANES = {
    health: {
      hide: ['health-overview', 'health-refresh', 'health-gate', 'health-result', 'health-run-wrap', 'health-body', 'health-foot'],
      show: ['health-overview-octo', 'health-manage-card'],
    },
    lossy: {
      hide: ['lossy-overview', 'lossy-gate', 'lossy-filters', 'lossy-shown', 'lossy-list', 'lossy-count', 'lossy-hint', 'lossy-amount-group', 'lossy-none', 'lossy-go', 'lossy-how'],
      show: ['lossy-overview-octo', 'lossy-manage-card'],
    },
    trash: {
      hide: ['trash-card'],
      show: ['trash-manage-card'],
    },
    smartplaylists: {
      hide: ['sp-add-btn', 'sp-refresh', 'sp-stats', 'sp-list-section'],
      show: ['sp-manage-card'],
    },
    libraryactions: {
      hide: ['library-actions-nd-note', 'library-actions-retention-row', 'library-actions-replaced-nd', 'library-actions-warn-nd'],
      show: ['library-actions-octo-note', 'library-actions-retention-octo', 'library-actions-replaced-octo', 'library-actions-warn-octo'],
    },
  };

  // Activity cards whose page moved to the web player in Octo mode, by the card's page.
  const ACTIVITY_ROUTES = {
    health: '#/attention',
    lossy: '#/attention/better-copy',
  };

  function manageHides(modeValue, section) {
    return normalizeMode(modeValue) === 'octo' && Object.hasOwn(MANAGE_PANES, section);
  }

  // Hides or shows the manage parts for the mode this server started in, and moves the player
  // caps to the Users pane in Octo mode (back to Smart playlists otherwise).
  function applyManagePanes(doc, modeValue) {
    if (!doc || typeof doc.getElementById !== 'function') return;
    const isOcto = normalizeMode(modeValue) === 'octo';
    for (const pane of Object.values(MANAGE_PANES)) {
      for (const id of pane.hide) {
        const el = doc.getElementById(id);
        if (!el) continue;
        if (isOcto) el.setAttribute?.('data-manage-hidden', '');
        else el.removeAttribute?.('data-manage-hidden');
      }
      for (const id of pane.show) {
        const el = doc.getElementById(id);
        if (el) el.hidden = !isOcto;
      }
    }
    const caps = doc.getElementById('sp-caps-section');
    const target = doc.getElementById(isOcto ? 'users-caps-slot' : 'sp-caps-home');
    if (caps && target && caps.parentNode !== target && typeof target.appendChild === 'function') {
      target.appendChild(caps);
    }
  }

  function activityPlayerRoute(modeValue, page) {
    if (normalizeMode(modeValue) !== 'octo') return null;
    return Object.hasOwn(ACTIVITY_ROUTES, page) ? ACTIVITY_ROUTES[page] : null;
  }

  // The player address plus one of its routes. Anything but a `#/` route opens the player's start.
  function managePlayerHref(playerUrl, route) {
    let base = typeof playerUrl === 'string' && playerUrl.trim() ? playerUrl.trim() : '/player/';
    const hashAt = base.indexOf('#');
    if (hashAt >= 0) base = base.slice(0, hashAt);
    if (!base.endsWith('/')) base += '/';
    const tail = typeof route === 'string' && route.startsWith('#/') ? route : '#/';
    return `${base}${tail}`;
  }

  function applyManageLinks(doc, playerUrl) {
    if (!doc || typeof doc.querySelectorAll !== 'function') return;
    for (const link of doc.querySelectorAll('[data-manage-open]')) {
      const route = link.getAttribute?.('data-manage-open');
      if (route) link.setAttribute?.('href', managePlayerHref(playerUrl, route));
    }
  }

  root.OctoServerMode = {
    normalizeMode,
    applyStatusMode,
    applyMusicServerPane,
    setupChecklistMusicRow,
    MANAGE_PANES,
    manageHides,
    applyManagePanes,
    activityPlayerRoute,
    managePlayerHref,
    applyManageLinks,
  };
})(typeof window !== 'undefined' ? window : globalThis);
