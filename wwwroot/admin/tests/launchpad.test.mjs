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
const migrationCss = fs.readFileSync(path.join(__dirname, '..', 'migration.css'), 'utf8');
const adminJs = fs.readFileSync(path.join(__dirname, '..', 'admin.js'), 'utf8');

function loadLaunchpad(location = null) {
  const ctx = { window: location ? { location } : {}, URL };
  ctx.globalThis = ctx;
  vm.runInNewContext(launchpadSrc, ctx);
  return ctx.window.OctoLaunchpad;
}

function makeSlot(id) {
  const listeners = new Map();
  let removed = false;
  return {
    id,
    innerHTML: '',
    hidden: true,
    dataset: {},
    get upgradeRemoved() { return removed; },
    querySelector(sel) {
      if (sel === '[data-lp-upgrade-card]') {
        return { remove() { removed = true; } };
      }
      return null;
    },
    addEventListener(type, fn) {
      listeners.set(type, fn);
    },
    clickWith(btn, selector = '[data-lp-open-tab]') {
      const fn = listeners.get('click');
      if (fn) {
        fn({
          target: {
            closest: (s) => (s === selector ? btn : null),
          },
        });
      }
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
  assert.doesNotMatch(sideSlot.innerHTML, /is-compact/);
  assert.doesNotMatch(heroSlot.innerHTML, /lp-hero-secondary/);
  assert.equal(model.showUpgradeCard, false);
  assert.doesNotMatch(heroSlot.innerHTML, /lp-upgrade-card/);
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
  assert.match(heroSlot.innerHTML, /data-lp-open-tab="migration"[^>]*>Move music here/);
});

test('External Navidrome mode prioritizes Web Player first, Navidrome secondary, real track count, and Move to Octo card', () => {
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
  assert.equal(model.serverName, 'Navidrome');
  assert.equal(model.canLaunch, true);
  assert.equal(model.externalTarget, true);
  assert.equal(model.showUpgradeCard, true);
  assert.match(sideSlot.innerHTML, /#b-navidrome/);
  assert.match(sideSlot.innerHTML, /href="\/player\/"/);
  assert.match(sideSlot.innerHTML, /href="http:\/\/music\.lan:4533"/);
  assert.match(sideSlot.innerHTML, /target="_blank" rel="noopener noreferrer"/);
  assert.match(sideSlot.innerHTML, /4,320 tracks/);
  assert.ok(
    sideSlot.innerHTML.indexOf('href="/player/"') < sideSlot.innerHTML.indexOf('href="http://music.lan:4533"'),
    'Web Player card leads before external Navidrome compact card in sidebar',
  );
  assert.match(sideSlot.innerHTML, /lp-side-card is-navidrome is-compact/);
  assert.ok(
    mobileSlot.innerHTML.indexOf('href="/player/"') < mobileSlot.innerHTML.indexOf('href="http://music.lan:4533"'),
    'Player mobile pill leads before secondary Navidrome pill',
  );
  assert.match(mobileSlot.innerHTML, /lp-mobile-pill is-navidrome is-secondary/);
  assert.match(heroSlot.innerHTML, /<h2 class="lp-hero-title">Navidrome<\/h2>/);
  assert.match(heroSlot.innerHTML, /id="status-player-launch-btn" href="\/player\/"[\s\S]*Open Web Player/);
  assert.match(heroSlot.innerHTML, /lp-hero-secondary" href="http:\/\/music\.lan:4533" target="_blank" rel="noopener noreferrer"[\s\S]*Open Navidrome/);
  assert.match(heroSlot.innerHTML, /music\.lan:4533/);
  assert.doesNotMatch(heroSlot.innerHTML, /Albums/);
  assert.doesNotMatch(heroSlot.innerHTML, /Artists/);
  assert.match(heroSlot.innerHTML, /lp-upgrade-card/);
  assert.match(heroSlot.innerHTML, /Move from Navidrome to Octo/);
  assert.match(heroSlot.innerHTML, /lp-upgrade-cta" data-lp-open-tab="migration"/);
  assert.doesNotMatch(heroSlot.innerHTML, /data-lp-focus="move-to-octo-hub"/);
});

test('Generic OpenSubsonic servers like Gonic and unnamed Music Server render tailored names and Move to Octo dismissal works', () => {
  const L = loadLaunchpad({ hostname: '192.168.50.21' });
  const store = new Map();
  const storage = {
    getItem: (k) => (store.has(k) ? store.get(k) : null),
    setItem: (k, v) => store.set(k, String(v)),
  };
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

  const gonicModel = L.apply(
    doc,
    {
      serverMode: 'Navidrome',
      musicBackend: {
        kind: 'subsonic',
        name: 'Gonic',
        connected: true,
        configured: true,
        webUrl: 'http://gonic:4747',
        tracks: 980,
      },
    },
    null,
    { storage },
  );

  assert.equal(gonicModel.serverName, 'Gonic');
  assert.equal(gonicModel.webUrl, 'http://192.168.50.21:4747');
  assert.match(sideSlot.innerHTML, /Gonic/);
  assert.match(mobileSlot.innerHTML, />Gonic<\/span>/);
  assert.match(heroSlot.innerHTML, /Open Gonic/);
  assert.match(heroSlot.innerHTML, /Move from Gonic to Octo/);

  heroSlot.clickWith({ closest: () => null }, '[data-lp-dismiss-upgrade]');
  assert.equal(store.get('octo.admin.dismissMoveToOcto'), '1');
  assert.equal(heroSlot.upgradeRemoved, true);

  const afterDismiss = L.normalizeBackend(
    {
      serverMode: 'Navidrome',
      musicBackend: { kind: 'subsonic', name: 'Gonic', connected: true, configured: true, webUrl: 'http://gonic:4747' },
    },
    null,
    { storage },
  );
  assert.equal(afterDismiss.showUpgradeCard, false);
  assert.equal(L.renderUpgradeCardMarkup(afterDismiss), '');

  const unnamedModel = L.normalizeBackend(
    {
      serverMode: 'Navidrome',
      musicBackend: { kind: 'subsonic', name: '', connected: true, configured: true, webUrl: 'http://music.lan:4747' },
    },
  );
  assert.equal(unnamedModel.serverName, 'Music Server');
  assert.match(L.renderHeroMarkup(unnamedModel), /Open Music Server/);
  assert.match(L.renderUpgradeCardMarkup(unnamedModel), /Run your whole library in Octo/);
  assert.match(L.renderMobilePillMarkup(unnamedModel), />Server<\/span>/);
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
  assert.match(indexHtml, /id="navidrome-migration-section"\s+data-spot="move-to-octo-hub"/);
  assert.match(indexHtml, /src="\/admin\/launchpad\.js"/);
  assert.match(adminJs, /window\.OctoLaunchpad\?\.apply/);
  const onOpenTabMatch = adminJs.match(/OctoLaunchpad\?\.apply\([^)]*onOpenTab:\s*([A-Za-z0-9_$]+)/);
  assert.ok(onOpenTabMatch, 'expected onOpenTab callback in OctoLaunchpad.apply');
  assert.match(adminJs, new RegExp(`function\\s+${onOpenTabMatch[1]}\\s*\\(`), `missing function ${onOpenTabMatch[1]} referenced by OctoLaunchpad.apply`);
  assert.doesNotMatch(adminJs, /\bshowTab\b/);
  assert.match(adminCss, /\.sidebar-launchpad-slot/);
  assert.match(adminCss, /\.lp-hero-card/);
  assert.match(adminCss, /\.lp-upgrade-card/);
  assert.match(adminCss, /\.mobile-topbar\s*\{/);
  assert.match(adminCss, /\.sidebar-nav\s*\{[^}]*mask-image:\s*linear-gradient\(to bottom/);
  assert.doesNotMatch(adminCss, /#toast\.(?:ok|error)\s*\{[^}]*inset 3px 0 0/);
  const baseLaunchAt = adminCss.indexOf('.lp-side-launch {');
  const railAt = adminCss.lastIndexOf('@media (min-width: 761px) and (max-width: 1024px)');
  assert.ok(baseLaunchAt > 0 && railAt > baseLaunchAt, 'tablet rail media query sits after base .lp-side-launch rules');
  const railTail = adminCss.slice(railAt, railAt + 700);
  assert.match(railTail, /\.lp-side-card\.is-compact/);
  assert.match(railTail, /\.lp-side-head,\s*\.lp-side-launch\s*\{\s*display:\s*none;/);
  const firstRailAt = adminCss.indexOf('@media (min-width: 761px) and (max-width: 1024px)');
  const firstRailEnd = adminCss.indexOf('@media (pointer: coarse)', firstRailAt);
  assert.doesNotMatch(adminCss.slice(firstRailAt, firstRailEnd), /\.lp-side-/);
  assert.match(adminCss, /@media\s*\(max-width:\s*480px\)\s*\{[\s\S]*?\.mobile-topbar-slot\s+\.lp-mobile-pill\.is-secondary\s+\.lp-mobile-label\s*\{\s*display:\s*none;/);
  const migSourceNameAt = migrationCss.indexOf('.mig-source-name {');
  const migDesktopAt = migrationCss.indexOf('@media (min-width: 1180px)');
  assert.ok(migSourceNameAt > 0 && migDesktopAt > migSourceNameAt, 'migration.css 1180px media query sits after .mig-source-name');
  assert.doesNotMatch(launchpadSrc, /https?:\/\//);
  assert.doesNotMatch(launchpadSrc, /\u2014|\u2013/);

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

test('Live playback updates Web Player launchpad card in both Octo and external modes, rejects unsafe covers and stale state, and reacts to BroadcastChannel', () => {
  const channels = [];
  const storageListeners = [];
  const store = new Map();
  const storage = {
    getItem: (k) => (store.has(k) ? store.get(k) : null),
    setItem: (k, v) => store.set(k, String(v)),
    removeItem: (k) => store.delete(k),
  };
  class FakeBroadcastChannel {
    constructor(name) {
      this.name = name;
      this.onmessage = null;
      channels.push(this);
    }
    postMessage(data) {
      for (const ch of channels) {
        if (ch.name === this.name && typeof ch.onmessage === 'function') {
          ch.onmessage({ data });
        }
      }
    }
  }
  const win = {
    localStorage: storage,
    BroadcastChannel: FakeBroadcastChannel,
    addEventListener(type, fn) {
      if (type === 'storage') storageListeners.push(fn);
    },
  };
  const ctx = { window: win, URL, BroadcastChannel: FakeBroadcastChannel };
  ctx.globalThis = ctx;
  vm.runInNewContext(launchpadSrc, ctx);
  const L = ctx.window.OctoLaunchpad;

  const now = 1_700_000_000_000;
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

  const octoStatus = {
    serverMode: 'Octo',
    musicBackend: {
      kind: 'octo',
      name: 'Octo',
      connected: true,
      configured: true,
      webUrl: '/player/',
      tracks: 512,
      albums: 44,
    },
  };

  const playingModel = L.apply(doc, octoStatus, null, {
    storage,
    nowMs: now,
    livePlayback: {
      title: 'Midnight City',
      artist: 'M83',
      coverUrl: '/rest/getCoverArt?id=al-9&size=160',
      playing: true,
      updatedAt: now - 10_000,
    },
  });

  assert.equal(playingModel.livePlayback.title, 'Midnight City');
  assert.equal(playingModel.livePlayback.coverUrl, '/rest/getCoverArt?id=al-9&size=160');
  assert.match(sideSlot.innerHTML, /is-live-playing/);
  assert.match(sideSlot.innerHTML, /lp-emblem-cover/);
  assert.match(sideSlot.innerHTML, /\/rest\/getCoverArt\?id=al-9&amp;size=160/);
  assert.match(sideSlot.innerHTML, /lp-live-eq/);
  assert.match(sideSlot.innerHTML, /Midnight City/);
  assert.match(sideSlot.innerHTML, /M83/);
  assert.match(mobileSlot.innerHTML, /lp-live-eq/);

  const pausedModel = L.normalizeBackend(
    {
      serverMode: 'Navidrome',
      musicBackend: { kind: 'navidrome', name: 'Navidrome', connected: true, configured: true, webUrl: 'http://music.lan:4533', tracks: 900 },
    },
    null,
    {
      nowMs: now,
      livePlayback: {
        title: 'Dayvan Cowboy',
        artist: 'Boards of Canada',
        coverUrl: 'javascript:alert(1)',
        playing: false,
        updatedAt: now - 20_000,
      },
    },
  );
  assert.equal(pausedModel.livePlayback.coverUrl, '');
  const pausedHtml = L.renderSidebarMarkup(pausedModel);
  assert.match(pausedHtml, /Dayvan Cowboy/);
  assert.match(pausedHtml, /Paused · Boards of Canada/);
  assert.match(pausedHtml, /lp-live-paused/);
  assert.doesNotMatch(pausedHtml, /javascript:/);
  assert.match(pausedHtml, /octo_logo\.png/);
  assert.match(pausedHtml, /Navidrome/);

  const staleModel = L.normalizeBackend(octoStatus, null, {
    nowMs: now,
    livePlayback: {
      title: 'Old Song',
      artist: 'Old Artist',
      coverUrl: '/rest/getCoverArt?id=old',
      playing: true,
      updatedAt: now - (7 * 60 * 60 * 1000),
    },
  });
  assert.equal(staleModel.livePlayback, null);
  assert.match(L.renderSidebarMarkup(staleModel), /Web Player/);
  assert.match(L.renderSidebarMarkup(staleModel), /512 tracks · 44 albums/);

  const sender = new FakeBroadcastChannel('octo-live-playback');
  sender.postMessage({
    type: 'liveState',
    state: {
      title: 'Broadcast Track',
      artist: 'Live Artist',
      coverUrl: '/rest/getCoverArt?id=bc-1',
      playing: true,
      updatedAt: now,
    },
  });
  assert.match(sideSlot.innerHTML, /Broadcast Track/);
  assert.match(sideSlot.innerHTML, /Live Artist/);

  sender.postMessage({ type: 'liveState', state: null });
  assert.match(sideSlot.innerHTML, /Web Player/);
  assert.match(sideSlot.innerHTML, /512 tracks · 44 albums/);
  assert.doesNotMatch(sideSlot.innerHTML, /lp-live-eq/);

  store.set(L.LIVE_STATE_KEY, JSON.stringify({
    title: 'Storage Sync Track',
    artist: 'Sync Artist',
    coverUrl: '/rest/getCoverArt?id=st-2',
    playing: false,
    updatedAt: Date.now(),
  }));
  L.apply(doc, octoStatus, null, { storage });
  assert.match(sideSlot.innerHTML, /Storage Sync Track/);
  assert.match(sideSlot.innerHTML, /Paused · Sync Artist/);
  assert.ok(storageListeners.length >= 1);
});

test('Admin Status callout includes Get the apps with verified URLs and no F-Droid Copy repo button', () => {
  const appsJs = fs.readFileSync(path.join(__dirname, '..', '..', 'apps.js'), 'utf8');
  const callout = indexHtml.slice(indexHtml.indexOf('id="point-at-octo"'), indexHtml.indexOf('id="download-checks"'));
  assert.match(callout, /id="apps-block"/);
  assert.match(callout, /<div id="apps-tiles"><\/div>/);
  assert.match(indexHtml, /<div id="apps-list"><\/div>/);
  assert.match(appsJs, /var FDROID = 'https:\/\/winters27\.github\.io\/octo\/fdroid\/';/);
  assert.match(appsJs, /var APPS_REPO = 'https:\/\/github\.com\/winters27\/octo-player';/);
  assert.match(adminJs, /window\.OctoApps\.tiles\(document\)/);
  assert.match(adminJs, /window\.OctoApps\.list\(document\)/);
  for (const [name, text] of [['index.html', indexHtml], ['admin.js', adminJs], ['apps.js', appsJs]]) {
    assert.doesNotMatch(text, /Copy repo|copy-fdroid-repo|fingerprint=/, `${name} has no F-Droid Copy repo button`);
  }
  assert.match(adminCss, /\.lp-emblem-cover\s*\{/);
  assert.match(adminCss, /\.lp-live-eq\s*\{/);
  assert.match(adminCss, /\.lp-side-card\.is-live-playing\s*\{/);
  assert.match(adminCss, /\.app-tiles\s*\{/);
  assert.doesNotMatch(adminCss, /\.apps-promo/);
});

test('Octo mode scanning renders live scan progress counts honestly, never Scanning 0 tracks, and hides Move music here while scanning', () => {
  const L = loadLaunchpad();
  const sideSlot = makeSlot('sidebar-player-launchpad');
  const heroSlot = makeSlot('status-player-hero');
  const doc = {
    getElementById: (id) => (
      id === 'sidebar-player-launchpad'
        ? sideSlot
        : id === 'status-player-hero'
          ? heroSlot
          : null
    ),
  };

  const readingModel = L.apply(doc, {
    serverMode: 'Octo',
    musicBackend: {
      kind: 'octo',
      connected: true,
      configured: true,
      scanning: true,
      webUrl: '/player/',
      tracks: 0,
      albums: 0,
      artists: 0,
      scanPhase: 'reading',
      scanRead: 1240,
      scanTotal: 2827,
    },
  });
  assert.equal(readingModel.scanning, true);
  assert.equal(readingModel.quickLine, 'Scanning · 1,240 / 2,827 tracks');
  assert.equal(readingModel.showMoveShortcut, false);
  assert.match(sideSlot.innerHTML, /Scanning · 1,240 \/ 2,827 tracks/);
  assert.doesNotMatch(heroSlot.innerHTML, /Move music here/);

  const listingModel = L.normalizeBackend({
    serverMode: 'Octo',
    library: {
      scanning: true,
      songs: 0,
      scanPhase: 'listing',
      scanListed: 2827,
    },
    musicBackend: {
      kind: 'octo',
      connected: true,
      configured: true,
      scanning: true,
      webUrl: '/player/',
      tracks: 0,
    },
  });
  assert.equal(listingModel.quickLine, 'Scanning · 2,827 files found');
  assert.equal(listingModel.showMoveShortcut, false);

  const fallbackCountModel = L.normalizeBackend({
    serverMode: 'Octo',
    musicBackend: {
      kind: 'octo',
      connected: true,
      configured: true,
      scanning: true,
      webUrl: '/player/',
      tracks: 312,
    },
  });
  assert.equal(fallbackCountModel.quickLine, 'Scanning · 312 tracks');
  assert.equal(fallbackCountModel.showMoveShortcut, false);

  const startingModel = L.normalizeBackend({
    serverMode: 'Octo',
    musicBackend: {
      kind: 'octo',
      connected: true,
      configured: true,
      scanning: true,
      webUrl: '/player/',
      tracks: 0,
      scanListed: 0,
      scanTotal: 0,
    },
  });
  assert.equal(startingModel.quickLine, 'Scanning library...');
  assert.doesNotMatch(startingModel.quickLine, /0 tracks/);
  assert.equal(startingModel.showMoveShortcut, false);

  const warningDetail = 'Connected to http://127.0.0.1:4533. Music can still play, but it does not say it is Navidrome, so its accounts cannot open this dashboard.';
  const genericModel = L.normalizeBackend({
    serverMode: 'ExternalSubsonic',
    services: {
      navidrome: {
        ok: true,
        warning: true,
        state: 'warn',
        detail: warningDetail,
      },
    },
    musicBackend: {
      kind: 'subsonic',
      name: 'Music Server',
      warning: true,
      connected: true,
      configured: true,
      webUrl: '/player/',
    },
  });
  assert.equal(genericModel.warning, true);
  assert.equal(genericModel.statusKind, 'warn');
  assert.equal(genericModel.statusLabel, 'Action needed');
  assert.equal(genericModel.subtitle, warningDetail);
  assert.equal(genericModel.showMoveShortcut, false);
  assert.doesNotMatch(genericModel.title || '', /Navidrome/);

  const plexsonicModel = L.normalizeBackend({
    serverMode: 'ExternalSubsonic',
    services: {
      navidrome: {
        ok: true,
        warning: true,
        state: 'warn',
        detail: warningDetail,
      },
    },
    musicBackend: {
      kind: 'subsonic',
      name: 'Plexsonic',
      warning: true,
      connected: true,
      configured: true,
      webUrl: '/player/',
    },
  });
  assert.equal(plexsonicModel.warning, true);
  assert.equal(plexsonicModel.statusKind, 'warn');
  assert.equal(plexsonicModel.statusLabel, 'Action needed');
  assert.equal(plexsonicModel.subtitle, warningDetail);
  assert.doesNotMatch(plexsonicModel.title || '', /Navidrome/);
});
