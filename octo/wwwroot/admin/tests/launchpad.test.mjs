import { test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const launchpadSrc = fs.readFileSync(path.join(__dirname, '..', 'launchpad.js'), 'utf8');
const indexHtml = fs.readFileSync(path.join(__dirname, '..', 'index.html'), 'utf8');
const adminCss = fs.readFileSync(path.join(__dirname, '..', 'admin.css'), 'utf8');
const adminJs = fs.readFileSync(path.join(__dirname, '..', 'admin.js'), 'utf8');

function loadLaunchpad(location = null) {
  const ctx = { window: location ? { location } : {}, URL };
  ctx.globalThis = ctx;
  vm.runInNewContext(launchpadSrc, ctx);
  return ctx.window.OctoLaunchpad;
}

function makeSlot(id) {
  const listeners = new Map();
  return {
    id,
    innerHTML: '',
    hidden: true,
    dataset: {},
    addEventListener(type, fn) {
      listeners.set(type, fn);
    },
    clickWith(btn) {
      const fn = listeners.get('click');
      if (fn) fn({ target: { closest: () => btn } });
    },
  };
}

test('Octo mode renders built-in Octo Player emblem, real library counts, streaming badge, and /player/ link', () => {
  const L = loadLaunchpad();
  const sideSlot = makeSlot('sidebar-player-launchpad');
  const mobileSlot = makeSlot('mobile-player-launchpad');
  const heroSlot = makeSlot('status-player-hero');
  const doc = {
    getElementById: (id) => (
      id === 'sidebar-player-launchpad'
        ? sideSlot
        : id === 'mobile-player-launchpad'
          ? mobileSlot
          : id === 'status-player-hero'
            ? heroSlot
            : null
    ),
  };

  const model = L.apply(doc, {
    serverMode: 'Octo',
    musicBackend: {
      kind: 'octo',
      name: 'Octo Web Player',
      connected: true,
      configured: true,
      scanning: false,
      webUrl: '/player/',
      tracks: 1248,
      albums: 84,
      artists: 31,
      streamingTracks: 12,
      detail: 'Octo built-in library',
    },
  });

  assert.equal(model.kind, 'octo');
  assert.equal(model.canLaunch, true);
  assert.equal(model.externalTarget, false);
  assert.equal(sideSlot.hidden, false);
  assert.equal(mobileSlot.hidden, false);
  assert.equal(heroSlot.hidden, false);
  assert.match(mobileSlot.innerHTML, /href="\/player\/"/);
  assert.match(mobileSlot.innerHTML, /Player/);
  assert.match(sideSlot.innerHTML, /href="\/player\/"/);
  assert.match(sideSlot.innerHTML, /octo_logo\.png/);
  assert.match(sideSlot.innerHTML, /Web Player/);
  assert.doesNotMatch(sideSlot.innerHTML, /Octo Player/);
  assert.match(sideSlot.innerHTML, /1,248 tracks · 84 albums/);
  assert.match(heroSlot.innerHTML, /<h2 class="lp-hero-title">Web Player<\/h2>/);
  assert.match(heroSlot.innerHTML, /Personal catalog &amp; streaming library/);
  assert.match(heroSlot.innerHTML, /Open Player/);
  assert.match(heroSlot.innerHTML, /Server settings/);
  assert.doesNotMatch(heroSlot.innerHTML, /Built-in Web Player/);
  assert.match(heroSlot.innerHTML, /lp-metric-strip/);
  assert.match(heroSlot.innerHTML, /1,248/);
  assert.match(heroSlot.innerHTML, /84/);
  assert.match(heroSlot.innerHTML, /31/);
  assert.match(heroSlot.innerHTML, /Streaming/);
  assert.doesNotMatch(heroSlot.innerHTML, /target="_blank"/);
  assert.doesNotMatch(sideSlot.innerHTML, /lp-side-player-link/);
  assert.doesNotMatch(heroSlot.innerHTML, /lp-hero-secondary/);
});

test('Octo mode with 0 tracks offers honest Ready to add music copy and Move music here shortcut', () => {
  const L = loadLaunchpad();
  const sideSlot = makeSlot('sidebar-player-launchpad');
  const heroSlot = makeSlot('status-player-hero');
  const doc = {
    getElementById: (id) => (id === 'sidebar-player-launchpad' ? sideSlot : id === 'status-player-hero' ? heroSlot : null),
  };

  const model = L.apply(doc, {
    serverMode: 'Octo',
    musicBackend: {
      kind: 'octo',
      name: 'Octo Web Player',
      connected: true,
      configured: true,
      scanning: false,
      webUrl: '/player/',
      tracks: 0,
      albums: 0,
      artists: 0,
      streamingTracks: null,
    },
  });

  assert.equal(model.showMoveShortcut, true);
  assert.match(sideSlot.innerHTML, /Ready to add music/);
  assert.match(heroSlot.innerHTML, /Move music here/);
});

test('External Navidrome mode shows Navidrome emblem, real track count without fake zero albums/artists, and opens in new tab', () => {
  const L = loadLaunchpad();
  const sideSlot = makeSlot('sidebar-player-launchpad');
  const heroSlot = makeSlot('status-player-hero');
  const doc = {
    getElementById: (id) => (id === 'sidebar-player-launchpad' ? sideSlot : id === 'status-player-hero' ? heroSlot : null),
  };

  const model = L.apply(doc, {
    serverMode: 'Navidrome',
    services: { navidrome: { ok: true, detail: 'HTTP 200 from http://music.lan:4533' } },
    musicBackend: {
      kind: 'navidrome',
      name: 'Navidrome',
      connected: true,
      configured: true,
      scanning: false,
      webUrl: 'http://music.lan:4533',
      tracks: 4320,
      albums: null,
      artists: null,
      streamingTracks: null,
      detail: 'HTTP 200 from http://music.lan:4533',
    },
  });

  assert.equal(model.kind, 'navidrome');
  assert.equal(model.canLaunch, true);
  assert.equal(model.externalTarget, true);
  assert.match(sideSlot.innerHTML, /#b-navidrome/);
  assert.match(sideSlot.innerHTML, /href="http:\/\/music\.lan:4533"/);
  assert.match(sideSlot.innerHTML, /target="_blank" rel="noopener noreferrer"/);
  assert.match(sideSlot.innerHTML, /4,320 tracks/);
  assert.match(heroSlot.innerHTML, /<h2 class="lp-hero-title">Navidrome<\/h2>/);
  assert.match(heroSlot.innerHTML, /Open Navidrome/);
  assert.match(heroSlot.innerHTML, /music\.lan:4533/);
  // Must NOT fake 0 albums or 0 artists when external server returned null
  assert.doesNotMatch(heroSlot.innerHTML, /Albums/);
  assert.doesNotMatch(heroSlot.innerHTML, /Artists/);
  assert.match(sideSlot.innerHTML, /lp-side-player-link/);
  assert.match(sideSlot.innerHTML, /href="\/player\/"/);
  assert.match(heroSlot.innerHTML, /lp-hero-secondary/);
  assert.match(heroSlot.innerHTML, /Open Web Player/);
});

test('Navidrome launch URL rewrites unreachable internal container and loopback hosts to browser hostname while preserving real domains', () => {
  const L = loadLaunchpad({ hostname: '192.168.50.21' });
  assert.equal(L.safeLaunchUrl('http://navidrome:4533'), 'http://192.168.50.21:4533');
  assert.equal(L.safeLaunchUrl('http://navidrome-starter:4533/app/'), 'http://192.168.50.21:4533/app');
  assert.equal(L.safeLaunchUrl('http://host.docker.internal:4533'), 'http://192.168.50.21:4533');
  assert.equal(L.safeLaunchUrl('http://localhost:4533'), 'http://192.168.50.21:4533');
  assert.equal(L.safeLaunchUrl('http://127.0.0.1:4533'), 'http://192.168.50.21:4533');
  assert.equal(L.safeLaunchUrl('http://music.lan:4533'), 'http://music.lan:4533');
  assert.equal(L.safeLaunchUrl('http://192.168.50.99:4533'), 'http://192.168.50.99:4533');
  assert.equal(L.safeLaunchUrl('https://navidrome.example.com'), 'https://navidrome.example.com');

  const localL = loadLaunchpad({ hostname: 'localhost' });
  assert.equal(localL.safeLaunchUrl('http://localhost:4533'), 'http://localhost:4533');

  const sideSlot = makeSlot('sidebar-player-launchpad');
  const mobileSlot = makeSlot('mobile-player-launchpad');
  const heroSlot = makeSlot('status-player-hero');
  const doc = {
    getElementById: (id) => (
      id === 'sidebar-player-launchpad'
        ? sideSlot
        : id === 'mobile-player-launchpad'
          ? mobileSlot
          : id === 'status-player-hero'
            ? heroSlot
            : null
    ),
  };

  const model = L.apply(
    doc,
    {
      serverMode: 'Navidrome',
      musicBackend: {
        kind: 'navidrome',
        name: 'Navidrome',
        connected: true,
        configured: true,
        webUrl: 'http://navidrome:4533',
        tracks: 210,
      },
    },
    null,
    { playerUrl: 'http://192.168.50.21:5275/player/' },
  );

  assert.equal(model.webUrl, 'http://192.168.50.21:4533');
  assert.equal(model.subtitle, '192.168.50.21:4533');
  assert.equal(model.playerUrl, 'http://192.168.50.21:5275/player');
  assert.match(sideSlot.innerHTML, /href="http:\/\/192\.168\.50\.21:4533"/);
  assert.match(sideSlot.innerHTML, /href="http:\/\/192\.168\.50\.21:5275\/player"/);
  assert.match(mobileSlot.innerHTML, /href="http:\/\/192\.168\.50\.21:4533"/);
  assert.match(mobileSlot.innerHTML, /href="http:\/\/192\.168\.50\.21:5275\/player"/);
  assert.match(heroSlot.innerHTML, /href="http:\/\/192\.168\.50\.21:4533"/);
  assert.match(heroSlot.innerHTML, /href="http:\/\/192\.168\.50\.21:5275\/player"/);
  assert.match(heroSlot.innerHTML, /192\.168\.50\.21:4533/);
  assert.doesNotMatch(heroSlot.innerHTML, /navidrome:4533/);
});

test('Offline or unconfigured external server falls back honestly to Music server setup tab and blocks unsafe URLs', () => {
  const L = loadLaunchpad();
  assert.equal(L.safeLaunchUrl('javascript:alert(1)'), null);
  assert.equal(L.safeLaunchUrl('//evil.example/x'), null);
  assert.equal(L.safeLaunchUrl('/\\evil.example/x'), null);
  assert.equal(L.safeLaunchUrl('/player/'), '/player/');
  assert.equal(L.safeLaunchUrl('https://music.example.com/'), 'https://music.example.com');
  assert.equal(
    L.safeLaunchUrl('https://admin:supersecret@music.example.com:4533/app/'),
    'https://music.example.com:4533/app',
  );

  const sideSlot = makeSlot('sidebar-player-launchpad');
  const heroSlot = makeSlot('status-player-hero');
  const opened = [];
  const doc = {
    getElementById: (id) => (id === 'sidebar-player-launchpad' ? sideSlot : id === 'status-player-hero' ? heroSlot : null),
  };

  const model = L.apply(
    doc,
    {
      serverMode: 'Navidrome',
      musicBackend: {
        kind: 'navidrome',
        name: 'Navidrome',
        connected: false,
        configured: false,
        scanning: false,
        webUrl: null,
        tracks: null,
        albums: null,
        artists: null,
      },
    },
    null,
    { onOpenTab: (t) => opened.push(t) },
  );

  assert.equal(model.canLaunch, false);
  assert.equal(model.statusLabel, 'Not configured');
  assert.match(sideSlot.innerHTML, /data-lp-open-tab="subsonic"/);
  assert.match(heroSlot.innerHTML, /Set up server/);
  assert.doesNotMatch(heroSlot.innerHTML, /<a\b[^>]*href=/);

  sideSlot.clickWith({
    getAttribute: (k) => (k === 'data-lp-open-tab' ? 'subsonic' : null),
  });
  assert.deepEqual(opened, ['subsonic']);
});

test('Admin HTML, CSS, and JS wire Launchpad cleanly with valid icons.svg symbols, zero external URLs, and zero em dashes', () => {
  const L = loadLaunchpad();
  const iconsSvg = fs.readFileSync(path.join(__dirname, '..', 'icons.svg'), 'utf8');
  for (const kind of ['navidrome', 'subsonic']) {
    const model = L.normalizeBackend({
      serverMode: 'Navidrome',
      musicBackend: { kind, name: 'Gonic', connected: true, configured: true, webUrl: 'http://music.lan:4747' },
    });
    const html = L.renderSidebarMarkup(model) + L.renderHeroMarkup(model);
    const refs = [...html.matchAll(/href="#(b-[a-z0-9-]+)"/g)].map((m) => m[1]);
    assert.ok(refs.length >= 2, `expected brand symbol refs for ${kind}`);
    for (const sym of refs) {
      assert.match(iconsSvg, new RegExp(`id="${sym}"`), `missing <symbol id="${sym}"> in icons.svg`);
    }
  }
  assert.match(indexHtml, /id="sidebar-player-launchpad"/);
  assert.match(indexHtml, /id="mobile-player-launchpad"/);
  assert.match(indexHtml, /id="mobile-topbar"/);
  assert.match(indexHtml, /id="mobile-nav-toggle"/);
  assert.match(indexHtml, /id="mobile-drawer-backdrop"/);
  assert.match(indexHtml, /id="status-player-hero"/);
  assert.match(indexHtml, /src="\/admin\/launchpad\.js"/);
  assert.match(adminJs, /window\.OctoLaunchpad\?\.apply/);
  const onOpenTabMatch = adminJs.match(/OctoLaunchpad\?\.apply\([^)]*onOpenTab:\s*([A-Za-z0-9_$]+)/);
  assert.ok(onOpenTabMatch, 'expected onOpenTab callback in OctoLaunchpad.apply');
  assert.match(adminJs, new RegExp(`function\\s+${onOpenTabMatch[1]}\\s*\\(`), `missing function ${onOpenTabMatch[1]} referenced by OctoLaunchpad.apply`);
  assert.doesNotMatch(adminJs, /\bshowTab\b/);
  assert.match(adminCss, /\.sidebar-launchpad-slot/);
  assert.match(adminCss, /\.lp-hero-card/);
  assert.match(adminCss, /\.mobile-topbar\s*\{/);
  assert.match(adminCss, /\.sidebar-nav\s*\{[^}]*mask-image:\s*linear-gradient\(to bottom/);
  assert.doesNotMatch(adminCss, /#toast\.(?:ok|error)\s*\{[^}]*inset 3px 0 0/);
  assert.doesNotMatch(launchpadSrc, /https?:\/\//);
  assert.doesNotMatch(launchpadSrc, /\u2014/);

  // Compact sidebar count formatting prevents truncation for >= 10,000 tracks while hero keeps exact counts
  const bigModel = L.normalizeBackend({
    serverMode: 'Octo',
    musicBackend: {
      kind: 'octo',
      connected: true,
      configured: true,
      webUrl: '/player/',
      tracks: 14820,
      albums: 1204,
      artists: 312,
    },
  });
  assert.equal(bigModel.quickLine, '14.8k · 1.2k albums');
  assert.equal(bigModel.stats[0].value, '14,820');
  assert.equal(bigModel.stats[1].value, '1,204');
});
