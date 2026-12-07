// Octo vs Navidrome mode UI helpers for the Status and Music server pages.
(function (root) {
  'use strict';

  function normalizeMode(value) {
    return String(value || '').trim().toLowerCase() === 'octo' ? 'octo' : 'navidrome';
  }

  function applyStatusMode(doc, modeValue) {
    const isOcto = normalizeMode(modeValue) === 'octo';

    const card = doc.querySelector('.status-card[data-svc="navidrome"]');
    if (card) {
      const title = card.querySelector('.status-card-title');
      const foot = card.querySelector('.status-card-foot');
      if (title) title.textContent = isOcto ? 'Octo library' : 'Navidrome';
      if (foot) foot.textContent = isOcto ? 'Built-in OpenSubsonic server' : 'Your music library';
    }

    const lead = doc.getElementById('point-at-octo-lead');
    if (lead) {
      lead.innerHTML = isOcto
        ? 'In your OpenSubsonic or Subsonic app, set the <strong>server address</strong> to Octo below.'
        : 'In your Subsonic app, set the <strong>server address</strong> to Octo rather than to Navidrome.';
    }
    const fine = doc.getElementById('point-at-octo-fine');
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

  root.OctoServerMode = {
    normalizeMode,
    applyStatusMode,
    applyMusicServerPane,
    setupChecklistMusicRow,
  };
})(typeof window !== 'undefined' ? window : globalThis);
