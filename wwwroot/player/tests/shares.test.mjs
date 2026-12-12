// Shares: what each link row says (what is in it, when it stops, how often it was opened), what
// an edit sends (an unchanged end is sent as it is, since Navidrome clears one left out), the
// downloads switch only where the server reports it, admins' Yours/Everyone's, and sharing off.
//   node --test wwwroot/player/tests/shares.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

process.env.TZ = 'America/Los_Angeles';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8');
const NOW = Date.UTC(2026, 11, 11, 18);
const DAY = 24 * 3600 * 1000;

function load() {
  const sandbox = { window: {}, URL, TextEncoder, setTimeout, clearTimeout };
  vm.createContext(sandbox);
  for (const file of ['player-pages.js', 'shares.js']) vm.runInContext(read(`../${file}`), sandbox, { filename: file });
  return sandbox.window;
}

const song = (title, album, albumId, artist = 'The Midnight') => ({ id: title, title, album, albumId, artist, coverArt: `al-${albumId}` });

test('a row says what is in the link, when it stops and how often it was opened', () => {
  const { OctoSharesPage: S } = load();
  assert.equal(S.expiryWords({}, NOW), 'Never expires');
  assert.equal(S.expiryWords({ expires: '2026-12-19T03:00:00Z' }, NOW), 'Expires Dec 18, 2026');
  assert.equal(S.expiryWords({ expires: '2026-12-01T20:00:00Z' }, NOW), 'Expired Dec 1, 2026');
  assert.equal(S.isExpired({ expires: '2026-12-01T20:00:00Z' }, NOW), true);
  assert.equal(S.isExpired({}, NOW), false);
  assert.equal(S.visitWords({ visitCount: 0 }), 'Not opened yet');
  assert.equal(S.visitWords({ visitCount: 1 }), 'Opened once');
  assert.equal(S.visitWords({ visitCount: 1200 }), 'Opened 1,200 times');

  assert.equal(S.contentsWords({ entry: [song('Sunset', 'Endless Summer', 1)] }), 'Sunset by The Midnight');
  assert.equal(S.contentsWords({ entry: [song('Sunset', 'Endless Summer', 1), song('Jason', 'Endless Summer', 1)] }), 'Endless Summer by The Midnight');
  assert.equal(S.contentsWords({ entry: [song('Sunset', 'Endless Summer', 1), song('Math', 'Geogaddi', 2)] }), '2 songs');
  assert.equal(S.contentsWords({ entry: [] }), 'Nothing in it anymore');
  assert.equal(S.titleOf({ description: '  Road trip ', entry: [] }), 'Road trip');
  assert.equal(S.titleOf({ description: '', entry: [song('Sunset', 'Endless Summer', 1)] }), 'Sunset by The Midnight');
});

test('an edit sends the end as chosen, and the downloads switch only where the server reports it', () => {
  const { OctoSharesPage: S } = load();
  const plain = v => JSON.parse(JSON.stringify(v));
  const dated = { id: 'sh1', expires: '2026-12-19T03:00:00Z', downloadable: true };
  const endMs = Date.parse(dated.expires);
  assert.deepEqual(plain(S.editParams(dated, { description: ' Beach ', expiry: 'keep', downloadable: false }, NOW)),
    { id: 'sh1', description: 'Beach', expires: endMs, downloadable: 'false' });
  assert.equal(S.editParams({ id: 'sh2' }, { expiry: 'keep' }, NOW).expires, 0, 'a link with no end keeps none');
  assert.equal(S.editParams(dated, { expiry: 'never' }, NOW).expires, 0);
  assert.equal(S.editParams(dated, { expiry: '7d' }, NOW).expires, NOW + 7 * DAY);
  assert.equal(S.editParams(dated, { expiry: '1d' }, NOW).expires, NOW + DAY);
  assert.equal(S.editParams(dated, { expiry: '30d' }, NOW).expires, NOW + 30 * DAY);
  const navidrome = { id: 'nd1', description: 'Mix' };
  assert.equal('downloadable' in S.editParams(navidrome, { expiry: 'keep', downloadable: true }, NOW), false,
    "Navidrome's Subsonic list doesn't say, so the page never guesses");
  assert.equal('downloadable' in S.editParams(dated, { expiry: 'keep' }, NOW), false, 'a disabled switch sends nothing');
});

function fakeStage() {
  const listeners = [];
  return {
    innerHTML: '',
    listeners,
    querySelector: () => null,
    querySelectorAll: () => [],
    addEventListener: (type, fn) => listeners.push([type, fn]),
    removeEventListener: () => {},
  };
}

function pageCtx(stage, { shares, error, username = 'brandon', profile = { adminRole: true } }) {
  const calls = [];
  return {
    calls,
    ctx: {
      stage: () => stage,
      esc: s => String(s ?? '').replace(/[&<>"']/g, c => `&#${c.charCodeAt(0)};`),
      stateCard: (title, body, opts = {}) => `<div class="state-card"><h3>${title}</h3><p>${body}</p>${opts.action || ''}</div>`,
      setLoading: () => {},
      animateStage: () => {},
      toast: () => {},
      profile: async () => profile,
      live: () => true,
      signal: null,
      client: {
        getSession: () => ({ username }),
        coverArtUrl: id => `/rest/getCoverArt?id=${id}`,
        call: async (endpoint, params) => {
          calls.push([endpoint, params]);
          if (error) throw error;
          return { shares: { share: shares } };
        },
      },
    },
  };
}

test('the list shows your links, and an admin can switch to everyone\'s', async () => {
  const { OctoSharesPage: S } = load();
  const shares = [
    { id: 'a', url: '/share/a', description: 'Road trip', username: 'brandon', created: '2026-12-01T00:00:00Z', visitCount: 2, entry: [song('Sunset', 'Endless Summer', 1)] },
    { id: 'b', url: '/share/b', username: 'kid', created: '2026-12-02T00:00:00Z', visitCount: 0, expires: '2026-01-01T00:00:00Z', entry: [song('Math', 'Geogaddi', 2)] },
  ];
  const stage = fakeStage();
  const { ctx, calls } = pageCtx(stage, { shares });
  await S.render(ctx);
  assert.deepEqual(calls.map(c => c[0]), ['getShares']);
  const html = stage.innerHTML;
  assert.match(html, /<h1>Shares<\/h1>/);
  assert.match(html, /data-share-row="a"/);
  assert.doesNotMatch(html, /data-share-row="b"/, "other people's links wait under Everyone's");
  assert.match(html, /data-shares-scope="all"/);
  assert.match(html, /Yours <span class="pill-count">1<\/span>/);
  assert.doesNotMatch(html, /page-count/, 'the tab already says how many');
  assert.match(html, /Copy link/);
  assert.match(html, /href="\/share\/a" target="_blank" rel="noopener noreferrer"/);
  assert.match(html, /Sunset by The Midnight/, 'a named link still says what is in it');
  assert.equal(stage.listeners.filter(([type]) => type === 'click').length, 1);

  const onClick = stage.listeners[0][1];
  onClick({ target: { closest: sel => (sel === '[data-shares-scope]' ? { dataset: { sharesScope: 'all' } } : null) } });
  assert.match(stage.innerHTML, /data-share-row="b"/);
  assert.match(stage.innerHTML, /<span class="pp-chip">kid<\/span>/);
  assert.match(stage.innerHTML, /pp-chip is-warn">Expired/);
  assert.match(stage.innerHTML, /Ended Jan 1, 2026|Ended Dec 31, 2025/);
  assert.equal(stage.innerHTML.match(/Expired/g).length, 1, 'said once');
});

test('with no links of their own a listener reads how to make one', async () => {
  const { OctoSharesPage: S } = load();
  const stage = fakeStage();
  await S.render(pageCtx(stage, { shares: [], profile: { adminRole: false } }).ctx);
  assert.match(stage.innerHTML, new RegExp(S.WORDS.emptyTitle));
  assert.doesNotMatch(stage.innerHTML, /data-shares-scope/);
});

test('a server with sharing off says so instead of failing', async () => {
  const { OctoSharesPage: S } = load();
  const stage = fakeStage();
  await S.render(pageCtx(stage, { error: new Error('Server returned HTTP 501 for getShares.') }).ctx);
  assert.match(stage.innerHTML, new RegExp(S.WORDS.sharingOff));
  assert.doesNotMatch(stage.innerHTML, /Try again/);

  const down = fakeStage();
  await S.render(pageCtx(down, { error: new Error('Server returned HTTP 502 for getShares.') }).ctx);
  assert.match(down.innerHTML, /Couldn't load your links/);
  assert.match(down.innerHTML, /Try again/);
});

test('with sharing off the owner reads how to turn it on, and everyone else who to ask', async () => {
  const { OctoSharesPage: S } = load();
  const error = new Error('Server returned HTTP 501 for getShares.');
  const owner = fakeStage();
  await S.render(pageCtx(owner, { error }).ctx);
  assert.match(owner.innerHTML, /ND_ENABLESHARING/);
  assert.doesNotMatch(owner.innerHTML, /The person who runs this server/);
  const listener = fakeStage();
  await S.render(pageCtx(listener, { error, profile: { adminRole: false } }).ctx);
  assert.match(listener.innerHTML, /The person who runs this server/);
  assert.doesNotMatch(listener.innerHTML, /ND_ENABLESHARING/);
});

test('the edit form says the end date as written, and what is in a link with no name', () => {
  const win = load();
  const S = win.OctoSharesPage;
  const stage = fakeStage();
  const { ctx } = pageCtx(stage, { shares: [{ id: 'a', url: '/share/a', username: 'brandon', expires: '2027-01-11T12:00:00Z', entry: [song('Sunset', 'Endless Summer', 1)] }] });
  let html = '';
  ctx.openModal = (_title, body) => { html = body; };
  return S.render(ctx).then(() => {
    stage.listeners[0][1]({ target: { closest: sel => (sel === '[data-share-edit]' ? { dataset: { shareEdit: 'a' } } : null) } });
    assert.match(html, /As it is: expires Jan 11, 2027/);
    assert.match(html, /A link to <strong>Sunset by The Midnight<\/strong>/);
    assert.match(html, /placeholder="Add a name"/);
  });
});
