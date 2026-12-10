// The Wanted view: dates in a zone west of UTC, its words, stale answers after leaving, full titles,
// and mounting only through registerView.
//   node --test octo/wwwroot/player/tests/manage-wanted.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

process.env.TZ = 'America/Los_Angeles';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8');
const SOURCE = read('../manage-wanted.js');

function load(extra = {}) {
  const registered = new Map();
  const sandbox = {
    OctoManage: { registerView: (name, view) => registered.set(name, view) },
    setTimeout,
    clearTimeout,
    ...extra,
  };
  vm.createContext(sandbox);
  vm.runInContext(SOURCE, sandbox, { filename: 'manage-wanted.js' });
  return { W: sandbox.OctoWanted, registered };
}

function fakeEl() {
  const listeners = new Map();
  return {
    innerHTML: '',
    addEventListener: (type, fn) => listeners.set(type, fn),
    removeEventListener: type => listeners.delete(type),
    querySelector: () => null,
    listeners,
  };
}

function deferred() {
  let resolve;
  const promise = new Promise(r => { resolve = r; });
  return { promise, resolve };
}

function ctxWith(el, client) {
  const ctl = new AbortController();
  return {
    ctx: {
      el,
      client,
      core: { errorWords: err => (err?.aborted ? '' : String(err?.message || err)) },
      esc: s => String(s ?? '').replace(/[&<>"']/g, c => `&#${c.charCodeAt(0)};`),
      toast: () => {},
      announce: () => {},
      confirmAsk: async () => 'cancel',
      signal: ctl.signal,
      route: { name: 'wanted' },
      caps: {},
    },
    ctl,
  };
}

test('the test runs in a zone west of UTC', () => {
  assert.ok(new Date(2026, 11, 8).getTimezoneOffset() > 0);
});

test('release dates read as their calendar text, never a day early', () => {
  const { W } = load();
  assert.equal(W.formatReleaseDate('2026-12-08', 'day'), 'Dec 8, 2026');
  assert.equal(W.formatReleaseDate('2027-01-01', 'day'), 'Jan 1, 2027');
  assert.equal(W.formatReleaseDate('2026-12', 'month'), 'December 2026');
  assert.equal(W.formatReleaseDate('2026', 'year'), '2026');
  assert.equal(W.formatReleaseDate('', 'unknown'), 'Date not announced');
  assert.equal(W.formatReleaseDate('2026-12-08', 'unknown'), 'Dec 8, 2026');
});

test("the view's words carry no dash, no preview and no lossless", () => {
  const { W } = load();
  const states = ['waiting', 'not-on-provider-yet', 'waiting-approval', 'over-limit', 'getting', 'retrying',
    'not-found-yet', 'declined', 'refused', 'here', 'dropped', 'unknown-state'];
  const words = [];
  for (const state of states) {
    const w = W.stateWords({ state, date: '2026-12-08', precision: 'day', detail: '' });
    words.push(w.label, w.more);
  }
  for (const state of ['queued', 'searching', 'downloading', 'verifying', 'importing', 'other']) {
    words.push(W.heartWords(state, 0.42));
  }
  words.push(W.kindLine('EP', ['Live']));
  const text = words.join('\n');
  const dash = String.fromCharCode(0x2014);
  assert.ok(!text.includes(dash), 'no em dash');
  assert.ok(!/preview/i.test(text));
  assert.ok(!/lossless/i.test(text));
  assert.ok(!/preview|lossless/i.test(SOURCE) && !SOURCE.includes(dash), 'none in the source either');
  assert.equal(W.stateWords({ state: 'waiting', date: '2026-12-08', precision: 'day' }).label, 'Out Dec 8, 2026');
  assert.equal(W.heartWords('downloading', 0.42), 'Downloading, 42%');
});

test('the view registers at load and never moves the page itself', () => {
  const { registered } = load();
  assert.equal(typeof registered.get('wanted')?.render, 'function');
  assert.ok(!/location\.hash|pushState|replaceState|\.navigate\(/.test(SOURCE));
});

test('an answer that comes after the view left paints nothing', async () => {
  const { W } = load();
  const el = fakeEl();
  const answer = deferred();
  const client = { call: () => answer.promise, post: () => answer.promise };
  const { ctx } = ctxWith(el, client);
  const cleanup = W.render(ctx);
  const loading = el.innerHTML;
  assert.match(loading, /Loading Wanted/);
  cleanup();
  assert.equal(el.listeners.size, 0, 'listeners removed');
  answer.resolve({ wanted: { isAdmin: false, hearts: [], failed: [], releases: [{ rgMbid: 'r', title: 'Late', state: 'here' }], artists: [] } });
  await answer.promise;
  await new Promise(r => setImmediate(r));
  assert.equal(el.innerHTML, loading, 'the left view is untouched');
});

test('a long title shows whole', async () => {
  const { W } = load();
  const el = fakeEl();
  const long = 'A very long album title that keeps going '.repeat(8).trim();
  const client = {
    call: async () => ({ wanted: { isAdmin: false, hearts: [], failed: [], artists: [],
      releases: [{ rgMbid: 'r1', title: long, artist: 'Beyonce', date: '2026-12-08', precision: 'day',
        primaryType: 'Album', secondaryTypes: [], state: 'waiting', detail: '' }] } }),
    post: async () => ({}),
  };
  const { ctx, ctl } = ctxWith(el, client);
  const cleanup = W.render(ctx);
  await new Promise(r => setImmediate(r));
  assert.ok(el.innerHTML.includes(long), 'the whole title');
  assert.ok(!el.innerHTML.includes(String.fromCharCode(0x2026)), 'no ellipsis');
  assert.match(el.innerHTML, /Out Dec 8, 2026/);
  ctl.abort();
  cleanup();
});

const settle = () => new Promise(r => setImmediate(r));
const wanted = extra => ({ wanted: { isAdmin: false, hearts: [], failed: [], releases: [], artists: [], ...extra } });

test('leaving through the signal alone clears the poll and the picker and removes the listeners', async () => {
  const { W } = load();
  const el = fakeEl();
  let loads = 0;
  const client = { call: async () => { loads += 1; return wanted(); }, post: async () => ({}) };
  const { ctx, ctl } = ctxWith(el, client);
  const cleanup = W.render(ctx);
  await settle();
  assert.equal(loads, 1);
  el.listeners.get('click')({ target: { closest: () => ({ getAttribute: n => (n === 'data-w' ? 'watch-open' : null) }) } });
  assert.match(el.innerHTML, /data-w-query/, 'the picker is open');
  ctl.abort();
  assert.equal(el.listeners.size, 0, 'the abort ran the cleanup');
  const painted = el.innerHTML;
  cleanup();
  await settle();
  assert.equal(el.innerHTML, painted, 'nothing paints after leaving');
  assert.equal(loads, 1, 'no poll after leaving');
});

test('the hidden line and an unknown track count show, and the list is not called empty', async () => {
  const { W } = load();
  const el = fakeEl();
  const client = {
    call: async () => wanted({
      someHidden: true,
      releases: [{ rgMbid: 'r1', title: 'Clean Title', artist: 'A', date: '2026-12-08', precision: 'day',
        primaryType: 'Album', secondaryTypes: [], state: 'waiting', detail: '', tracksKnown: false }],
    }),
    post: async () => ({}),
  };
  const { ctx, ctl } = ctxWith(el, client);
  W.render(ctx);
  await settle();
  assert.ok(el.innerHTML.includes(W.SOME_HIDDEN));
  assert.ok(el.innerHTML.includes(W.TRACKS_UNKNOWN));
  assert.ok(!/Nothing wanted yet/.test(el.innerHTML), 'a list with hidden rows is not called empty');
  ctl.abort();
});

test('a hidden-only list still shows the hidden line and no empty card', async () => {
  const { W } = load();
  const el = fakeEl();
  const client = { call: async () => wanted({ someHidden: true }), post: async () => ({}) };
  const { ctx, ctl } = ctxWith(el, client);
  W.render(ctx);
  await settle();
  assert.ok(el.innerHTML.includes(W.SOME_HIDDEN));
  assert.ok(!/Nothing wanted yet/.test(el.innerHTML));
  ctl.abort();
});

test("two people's retries of one item are busy apart, and the busy one says so", async () => {
  const { W } = load();
  const el = fakeEl();
  const pending = deferred();
  const posts = [];
  const failed = [
    { key: 'rel:x', user: 'ann', title: 'Same', artist: 'A', why: '' },
    { key: 'rel:x', user: 'bob', title: 'Same', artist: 'A', why: '' },
  ];
  const client = {
    call: async () => wanted({ isAdmin: true, failed }),
    post: (endpoint, params) => { posts.push(params); return pending.promise; },
  };
  const { ctx, ctl } = ctxWith(el, client);
  W.render(ctx);
  await settle();
  const attrs = { 'data-w': 'retry', 'data-key': 'rel:x', 'data-user': 'ann' };
  el.listeners.get('click')({ target: { closest: () => ({ getAttribute: n => attrs[n] ?? null }) } });
  assert.equal(posts.length, 1);
  const buttons = el.innerHTML.match(/<button[^>]*data-w="retry"[^>]*>[^<]*<\/button>/g) || [];
  assert.equal(buttons.length, 2);
  assert.equal(buttons.filter(b => b.includes('aria-busy="true"')).length, 1, 'only ann is busy');
  assert.ok(buttons.some(b => b.includes('data-user="bob"') && !b.includes('disabled')), 'bob can still retry');
  ctl.abort();
  pending.resolve(wanted());
});

test('a refused change reads the list again', async () => {
  const { W } = load();
  const el = fakeEl();
  let loads = 0;
  const client = {
    call: async () => { loads += 1; return wanted({ releases: [] }); },
    post: async () => { throw new Error('This changed. Refresh to see it now.'); },
  };
  const { ctx, ctl } = ctxWith(el, client);
  W.render(ctx);
  await settle();
  const attrs = { 'data-w': 'request', 'data-rg': 'rg1' };
  el.listeners.get('click')({ target: { closest: () => ({ getAttribute: n => attrs[n] ?? null }) } });
  await settle();
  await settle();
  assert.equal(loads, 2, 'the refusal loads Wanted again');
  ctl.abort();
});

test('the poll waits while the picker is open, and typed text survives a repaint', async () => {
  const { W } = load();
  const el = fakeEl();
  const client = { call: async () => wanted(), post: async () => ({}) };
  const { ctx, ctl } = ctxWith(el, client);
  W.render(ctx);
  await settle();
  el.listeners.get('click')({ target: { closest: () => ({ getAttribute: n => (n === 'data-w' ? 'watch-open' : null) }) } });
  const input = { value: 'Radiohead', hasAttribute: n => n === 'data-w-query' };
  el.listeners.get('input')({ target: input });
  el.listeners.get('click')({ target: { closest: () => ({ getAttribute: n => (n === 'data-w' ? 'watch-close' : null) }) } });
  el.listeners.get('click')({ target: { closest: () => ({ getAttribute: n => (n === 'data-w' ? 'watch-open' : null) }) } });
  assert.ok(!el.innerHTML.includes('value="Radiohead"'), 'closing forgets the text');
  el.listeners.get('input')({ target: input });
  el.listeners.get('click')({ target: { closest: () => ({ getAttribute: n => (n === 'data-w' ? 'pick' : null) }) } });
  assert.ok(el.innerHTML.includes('value="Radiohead"'), 'a repaint keeps what was typed');
  assert.ok(!/octoMode/.test(SOURCE), 'the view reads no server mode');
  ctl.abort();
});

test('a poll that comes due while the picker is open waits, and loads once it closes', async () => {
  const timers = [];
  const { W } = load({
    setTimeout: fn => timers.push(fn),
    clearTimeout: id => { if (id) timers[id - 1] = null; },
  });
  const due = () => {
    const at = timers.findLastIndex(fn => fn);
    assert.ok(at >= 0, 'a poll is set');
    const fn = timers[at];
    timers[at] = null;
    fn();
  };
  const el = fakeEl();
  let loads = 0;
  const client = { call: async () => { loads += 1; return wanted(); }, post: async () => ({}) };
  const { ctx, ctl } = ctxWith(el, client);
  const click = w => el.listeners.get('click')({ target: { closest: () => ({ getAttribute: n => (n === 'data-w' ? w : null) }) } });
  W.render(ctx);
  try {
    await settle();
    assert.equal(loads, 1);
    click('watch-open');
    due();
    await settle();
    assert.equal(loads, 1, 'the open picker holds the poll');
    click('watch-close');
    due();
    await settle();
    assert.equal(loads, 2, 'the closed picker lets the poll load');
  } finally {
    ctl.abort();
  }
});

test("a former name's watches and failures leave the main lists for Not a current account", async () => {
  const { W } = load();
  const el = fakeEl();
  const doc = wanted({
    isAdmin: true,
    everyone: true,
    formerUsers: ['oldsam'],
    accounts: ['admin', 'sam'],
    artists: [{ mbid: 'a1', name: 'Gone Watcher', user: 'oldsam', autoGet: false, upcoming: [], recent: [] }],
    failed: [{ key: 'acq:x1', title: 'Gone Failure', artist: 'A', album: 'B', reason: 'other', user: 'oldsam' }],
  });
  const client = { call: async () => doc, post: async () => doc };
  const { ctx, ctl } = ctxWith(el, client);
  W.render(ctx);
  try {
    await settle();
    el.listeners.get('click')({ target: { closest: () => ({ getAttribute: n => ({ 'data-w': 'scope', 'data-v': 'everyone' })[n] ?? null }) } });
    await settle();
    assert.match(el.innerHTML, /Not a current account/);
    assert.equal(el.innerHTML.split('Gone Watcher').length - 1, 1, 'the watch shows once, under the old name');
    assert.equal(el.innerHTML.split('Gone Failure').length - 1, 1, 'the failure shows once, under the old name');
  } finally {
    ctl.abort();
  }
});

test("an admin sees a former name's rows under Not a current account and gives them on", async () => {
  const { W } = load();
  const el = fakeEl();
  const posts = [];
  const doc = wanted({
    isAdmin: true,
    everyone: true,
    formerUsers: ['oldsam'],
    accounts: ['admin', 'sam'],
    releases: [{ rgMbid: 'r1', title: 'Left Behind', artist: 'A', date: '2026-12-08', precision: 'day',
      primaryType: 'Album', secondaryTypes: [], state: 'waiting', detail: '', user: 'oldsam' }],
  });
  const client = { call: async () => doc, post: async (endpoint, params) => { posts.push([endpoint, params]); return doc; } };
  const { ctx, ctl } = ctxWith(el, client);
  let asked = '';
  ctx.confirmAsk = async title => { asked = title; return 'go'; };
  W.render(ctx);
  try {
    await settle();
    const click = attrs => el.listeners.get('click')({ target: { closest: () => ({ getAttribute: n => attrs[n] ?? null }) } });
    click({ 'data-w': 'scope', 'data-v': 'everyone' });
    await settle();
    assert.match(el.innerHTML, /Not a current account/);
    assert.equal(el.innerHTML.split('Left Behind').length - 1, 1, 'the row shows once, under the old name');
    assert.ok(el.innerHTML.includes('Give to...'));
    click({ 'data-w': 'give-open', 'data-from': 'oldsam' });
    assert.match(el.innerHTML, /data-w="give-go" disabled/, 'Give waits for an account');
    el.listeners.get('input')({ target: { value: 'sam', hasAttribute: n => n === 'data-w-give-to' } });
    click({ 'data-w': 'give-go' });
    await settle();
    await settle();
    assert.equal(asked, "Give oldsam's items to sam?");
    assert.equal(JSON.stringify(posts[0]), JSON.stringify(['moveWanted', { from: 'oldsam', to: 'sam', everyone: 'true' }]));
    assert.ok(!el.innerHTML.includes(String.fromCharCode(0x2014)), 'no em dash');
  } finally {
    ctl.abort();
  }
});

test('5s active poll preserves focus on Retry across paint', async () => {
  const timers = [];
  const focused = [];
  const retryBtn = {
    disabled: false,
    hasAttribute: () => false,
    getAttribute: n => ({ 'data-w': 'retry', 'data-key': 'acq:k1' })[n] ?? null,
    focus: () => focused.push('retry'),
  };
  const page = { activeElement: retryBtn };
  const { W } = load({
    document: page,
    setTimeout: fn => timers.push(fn),
    clearTimeout: id => { if (id) timers[id - 1] = null; },
  });
  const el = fakeEl();
  el.contains = node => node === retryBtn;
  el.querySelector = sel => (sel === '[data-w="retry"][data-key="acq:k1"]' ? retryBtn : null);
  const doc = wanted({
    hearts: [{ title: 'Track', artist: 'A', album: 'B', state: 'downloading', progress: 0.4 }],
    failed: [{ key: 'acq:k1', title: 'Miss', artist: 'A', album: 'B', why: 'Gone' }],
  });
  const client = { call: async () => doc, post: async () => doc };
  const { ctx, ctl } = ctxWith(el, client);
  W.render(ctx);
  try {
    await settle();
    focused.length = 0;
    const poll = timers.findLast(Boolean);
    assert.ok(poll);
    poll();
    await settle();
    assert.deepEqual(focused, ['retry']);
  } finally {
    ctl.abort();
  }
});

test('Wanted supports change on give-to, danger confirm buttons, radiogroup arrows, picker search focus, and Escape', async () => {
  const { W } = load();
  const focused = [];
  const el = fakeEl();
  const focusNodes = {
    '[data-w="pick"]': { focus: () => focused.push('first-pick') },
    '[data-w="pick"][data-mbid="a2"]': { focus: () => focused.push('pick-a2') },
    '[data-w="watch-open"]': { focus: () => focused.push('watch-open') },
    '[data-w="give-open"][data-from="oldsam"]': { focus: () => focused.push('give-open') },
  };
  el.querySelector = sel => focusNodes[sel] || null;
  const asks = [];
  const doc = wanted({
    isAdmin: true,
    everyone: true,
    formerUsers: ['oldsam'],
    accounts: ['sam'],
    artists: [{ mbid: 'm1', name: 'Band', autoGet: false, upcoming: [], recent: [] }],
    releases: [{ rgMbid: 'r1', title: 'Album', artist: 'Band', date: '2026-12-08', precision: 'day', primaryType: 'Album', secondaryTypes: [], state: 'getting', detail: '' }],
  });
  const client = {
    call: async () => doc,
    post: async endpoint => {
      if (endpoint === 'findArtistForWatch') {
        return { wantedArtists: { artist: [{ mbid: 'a1', name: 'One' }, { mbid: 'a2', name: 'Two' }] } };
      }
      return doc;
    },
  };
  const { ctx, ctl } = ctxWith(el, client);
  ctx.confirmAsk = async (title, _body, buttons) => { asks.push({ title, buttons }); return 'cancel'; };
  W.render(ctx);
  try {
    await settle();
    const click = attrs => el.listeners.get('click')({ target: { closest: () => ({ getAttribute: n => attrs[n] ?? null }) } });

    click({ 'data-w': 'unwatch', 'data-mbid': 'm1' });
    click({ 'data-w': 'cancel', 'data-rg': 'r1' });
    await settle();
    assert.equal(asks[0].buttons[0].danger, true);
    assert.equal(asks[1].buttons[0].danger, true);

    click({ 'data-w': 'watch-open' });
    el.listeners.get('input')({ target: { value: 'One', hasAttribute: n => n === 'data-w-query' } });
    el.listeners.get('submit')({ target: { getAttribute: n => (n === 'data-w-form' ? 'find' : null) }, preventDefault() {} });
    await settle();
    assert.equal(focused.at(-1), 'first-pick');

    el.listeners.get('keydown')({
      key: 'ArrowDown',
      target: { closest: sel => (sel === '[data-w="pick"]' ? { getAttribute: n => (n === 'data-mbid' ? 'a1' : null) } : null) },
      preventDefault() {},
    });
    assert.equal(focused.at(-1), 'pick-a2');
    assert.match(el.innerHTML, /data-w="pick" data-mbid="a2"/);

    el.listeners.get('keydown')({ key: 'Escape', preventDefault() {}, stopPropagation() {} });
    assert.equal(focused.at(-1), 'watch-open');
    assert.doesNotMatch(el.innerHTML, /class="w-picker/);

    click({ 'data-w': 'scope', 'data-v': 'everyone' });
    await settle();
    click({ 'data-w': 'give-open', 'data-from': 'oldsam' });
    assert.match(el.innerHTML, /data-w="give-go" disabled/);
    el.listeners.get('change')({ target: { value: 'sam', hasAttribute: n => n === 'data-w-give-to' } });
    assert.doesNotMatch(el.innerHTML, /data-w="give-go" disabled/);

    click({ 'data-w': 'give-go' });
    await settle();
    assert.equal(asks[2].buttons[0].danger, true);

    el.listeners.get('keydown')({ key: 'Escape', preventDefault() {}, stopPropagation() {} });
    assert.equal(focused.at(-1), 'give-open');
    assert.doesNotMatch(el.innerHTML, /class="w-give"/);
  } finally {
    ctl.abort();
  }
});

test('Wanted Escape ignores keydown when a higher global overlay is open', async () => {
  let modalOpen = true;
  const page = {
    querySelector: sel => (modalOpen && sel.includes('#modal-backdrop:not([hidden])') ? {} : null),
    activeElement: null,
  };
  const { W } = load({ document: page });
  const el = fakeEl();
  const client = { call: async () => wanted(), post: async () => wanted() };
  const { ctx, ctl } = ctxWith(el, client);
  W.render(ctx);
  try {
    await settle();
    el.listeners.get('click')({ target: { closest: () => ({ getAttribute: n => (n === 'data-w' ? 'watch-open' : null) }) } });
    assert.match(el.innerHTML, /class="w-picker/);

    let stopped = false;
    el.listeners.get('keydown')({ key: 'Escape', preventDefault() {}, stopPropagation() { stopped = true; } });
    assert.equal(stopped, false);
    assert.match(el.innerHTML, /class="w-picker/);

    modalOpen = false;
    el.listeners.get('keydown')({ key: 'Escape', preventDefault() {}, stopPropagation() { stopped = true; } });
    assert.equal(stopped, true);
    assert.doesNotMatch(el.innerHTML, /class="w-picker/);
  } finally {
    ctl.abort();
  }
});
