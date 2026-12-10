import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8');
const SOURCE = read('../manage-attention.js');

const registered = new Map();
const sandbox = {
  window: {},
  TextEncoder,
  TextDecoder,
  URLSearchParams,
  AbortController,
  setTimeout,
  clearTimeout,
};
vm.createContext(sandbox);
vm.runInContext(read('../subsonic.js'), sandbox);
vm.runInContext(read('../manage-core.js'), sandbox);
sandbox.window.OctoManage = { registerView: (name, view) => registered.set(name, view) };
vm.runInContext(SOURCE, sandbox);
const Core = sandbox.window.OctoManageCore;
const Att = sandbox.window.OctoManageAttention;

const plain = v => (v === undefined ? v : JSON.parse(JSON.stringify(v)));
const deepEqual = (actual, expected, message) => assert.deepEqual(plain(actual), plain(expected), message);
const esc = s => String(s ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[c]);
const flush = () => new Promise(resolve => setImmediate(resolve));

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}

function failure(message, code, octoCode) {
  const err = new Error(message);
  err.code = code;
  err.octoCode = octoCode;
  return err;
}

// The mount: rows are read from the painted HTML, each with a note that keeps its words, and a
// row swap is recorded; `nodes` answers `querySelector` for the few single nodes a test plants
function fakeEl() {
  const listeners = new Map();
  const notes = new Map();
  const swaps = [];
  const nodes = new Map();
  const row = id => {
    if (!notes.has(id)) notes.set(id, { innerHTML: '', textContent: '' });
    return {
      getAttribute: name => (name === 'data-ma-row' ? id : null),
      setAttribute() {},
      querySelector: sel => (sel === '[data-ma-note]' ? notes.get(id) : null),
      querySelectorAll: () => [],
      set outerHTML(html) { swaps.push([id, html]); },
    };
  };
  const el = {
    innerHTML: '',
    listeners,
    notes,
    swaps,
    nodes,
    addEventListener(type, fn) { listeners.set(type, fn); },
    removeEventListener(type, fn) { if (listeners.get(type) === fn) listeners.delete(type); },
    querySelector: sel => nodes.get(sel) || null,
    querySelectorAll: sel => (sel === '[data-ma-row]'
      ? [...el.innerHTML.matchAll(/data-ma-row="([^"]*)"/g)].map(m => row(m[1]))
      : []),
  };
  return el;
}

const noteOf = (t, id) => t.el.notes.get(id)?.innerHTML || '';

// A click on a button carrying these data attributes
function click(el, attrs) {
  const btn = {
    disabled: false,
    getAttribute: name => (name in attrs ? attrs[name] : null),
    closest: sel => (sel === '[data-ma-act]' ? btn : null),
  };
  el.listeners.get('click')?.({ target: btn, preventDefault() {} });
}

function harness(route, { ask = 'go' } = {}) {
  const t = {
    el: fakeEl(),
    calls: [],
    posts: [],
    toasts: [],
    announced: [],
    asks: [],
    tabs: [],
    navs: [],
    inspected: [],
    runs: [],
    finished: [],
    ctl: new AbortController(),
  };
  t.ctx = {
    el: t.el,
    route,
    caps: { canManage: true },
    client: {
      call: (name, params) => {
        const d = deferred();
        t.calls.push({ name, params: plain(params), d });
        return d.promise;
      },
      post: (name, params) => {
        const d = deferred();
        t.posts.push({ name, params: plain(params), d });
        return d.promise;
      },
    },
    api: {
      finish: runId => { t.finished.push(['finish', runId]); return Promise.resolve('r-next'); },
      undo: runId => { t.finished.push(['undo', runId]); return Promise.resolve('r-back'); },
    },
    core: Core,
    esc,
    toast: (text, level) => t.toasts.push([text, level]),
    announce: text => t.announced.push(text),
    confirmAsk: (title, body, buttons, fallback) => {
      t.asks.push({ title, body, buttons: plain(buttons), fallback });
      return Promise.resolve(ask);
    },
    setTabCount: (name, n) => t.tabs.push([name, n]),
    navigate: hash => t.navs.push(hash),
    openInspector: target => t.inspected.push(plain(target)),
    startRun: (runId, o) => t.runs.push([runId, plain(o)]),
    signal: t.ctl.signal,
  };
  t.cleanup = Att.render(t.ctx);
  return t;
}

const fine = { id: 'dismiss', label: 'This is fine', does: 'Hides it from this list. Nothing in the library changes.' };
const ITEM = {
  kind: 'missing',
  key: 'song:s1',
  check: 'c0ffee',
  title: 'Gone Song',
  detail: 'Artist · Album',
  why: 'The file is gone from A/B/01.flac.',
  songIds: ['s1'],
  fixes: [
    { id: 'lookForIt', label: 'Look for it', does: 'Checks that folder again now.' },
    {
      id: 'remove',
      label: 'Remove from the library',
      does: 'Takes the song out of the library for good.',
      ask: { title: 'Remove Gone Song from the library?', body: 'Its stars go with it.', go: 'Remove' },
    },
    fine,
  ],
};
const list = (items, counts = { missing: items.length, trash: 0 }) => ({
  attention: { counts, total: items.length, items, next: null, capped: [] },
});

async function loaded(route = { name: 'attention' }, answer = list([ITEM]), opts) {
  const t = harness(route, opts);
  t.calls[0].d.resolve(answer);
  await flush();
  return t;
}

test('the view registers once, as attention', () => {
  assert.equal(registered.get('attention').render, Att.render);
  assert.equal(registered.size, 1);
});

test('kinds, aliases, links, counts and row ids', () => {
  assert.equal(Att.kindOf('covers'), 'no-cover');
  assert.equal(Att.kindOf('lyrics'), 'no-lyrics');
  assert.equal(Att.kindOf('better-copy'), 'better-copy');
  assert.equal(Att.kindOf('old-trash'), 'old-trash');
  assert.equal(Att.kindOf('colors'), null);
  assert.equal(Att.hashFor(''), '#/attention');
  assert.equal(Att.hashFor('held'), '#/attention/held');
  assert.equal(Att.hashFor('trash'), '#/trash');
  assert.equal(Att.listTotal({ missing: 2, 'no-cover': 3, 'old-trash': 1, trash: 9 }), 6);
  assert.equal(Att.KINDS.length, 16);
  for (const kind of Att.KINDS) assert.ok(Att.LABELS[kind], `${kind} has a label`);
  assert.equal(Att.rowId('no-lyrics', 'song:s1'), 'no-lyrics|song:s1');
});

test('the eight reconciled kind labels read as decided', () => {
  deepEqual(
    ['missing', 'no-cover', 'missing-tags', 'duplicates', 'unreadable', 'failed-download', 'no-lyrics', 'old-trash'].map(k => Att.LABELS[k]),
    ['Missing files', 'No cover', 'Tag problems', 'Possible duplicates', "Can't play", 'Failed downloads', 'No lyrics', 'Old trash'],
  );
});

test('trash words: who removed it, no end date, and the Empty trash ask', () => {
  assert.equal(Att.removedLine({ removedBy: 'ana', removedAt: 0 }), 'Removed by ana.');
  assert.doesNotMatch(Att.removedLine({ removedBy: 'ana', removedAt: 0, daysLeft: 3 }), /left|today/);
  deepEqual(Att.emptyAsk(3), { title: 'Delete 3 songs for good?', body: "This empties the trash. It can't be undone." });
  assert.equal(Att.emptyAsk(1).title, 'Delete 1 song for good?');
});

test('an item escapes what it shows, names its row by kind and key, and ends with This is fine', () => {
  const html = Att.itemHtml({ ...ITEM, title: '<b>Gone</b>' }, esc);
  assert.match(html, /&lt;b&gt;Gone&lt;\/b&gt;/);
  assert.doesNotMatch(html, /<b>Gone/);
  assert.match(html, /data-ma-row="missing\|song:s1"/);
  const fixes = [...html.matchAll(/data-ma-fix="([^"]+)"/g)].map(m => m[1]);
  deepEqual(fixes, ['lookForIt', 'remove', 'dismiss']);
  assert.equal([...html.matchAll(/data-ma-kind="missing" data-ma-key="song:s1"/g)].length, 3, 'every button names its row');
  assert.match(html, /class="btn btn-ghost ma-fine"[^>]*data-ma-fix="dismiss"/);
  assert.match(html, /data-ma-does>Checks that folder again now\.</, 'the main fix says what it does before it runs');
});

test('a duplicates item puts Keep this one on each copy and ends with Keep both', () => {
  const html = Att.itemHtml({
    kind: 'duplicates',
    key: 'dup:a,b',
    title: 'Song',
    fixes: [
      { id: 'keepThis', label: 'Keep this one', does: 'Keeps this copy.' },
      { id: 'keepBoth', label: 'Keep both', does: 'Keeps every copy.' },
    ],
    copies: [
      { id: 'a', path: 'A/a.flac', suffix: 'flac', bitRate: 900, best: true },
      { id: 'b', path: 'A/b.mp3', suffix: 'mp3', bitRate: 320, best: false },
    ],
  }, esc);
  deepEqual([...html.matchAll(/data-ma-keep="([^"]+)"/g)].map(m => m[1]), ['a', 'b']);
  assert.match(html, /FLAC 900 kbps · Best copy/);
  assert.equal([...html.matchAll(/data-ma-fix="keepThis"/g)].length, 2, 'no extra Keep this one under the item');
  assert.match(html, /class="btn btn-ghost ma-fine"[^>]*data-ma-fix="keepBoth">Keep both</);
  assert.match(html, /data-ma-kind="duplicates" data-ma-key="dup:a,b" data-ma-fix="keepThis" data-ma-keep="a"/);
});

test('chips: kinds with nothing hide, the active one is filled and checked, Trash sits after a gap', () => {
  const html = Att.chipsHtml({ missing: 2, 'no-cover': 0, trash: 4 }, 'missing', esc);
  assert.match(html, /data-ma-kind="missing" aria-pressed="true">.*pi-check/);
  assert.match(html, /data-ma-kind="no-cover" aria-pressed="false" hidden>/);
  assert.match(html, /ma-chip-gap[^]*data-ma-kind="trash"/);
  const on = Att.chipsHtml({}, 'held', esc);
  assert.doesNotMatch(on, /data-ma-kind="held" aria-pressed="true" hidden/, 'the open kind shows even at 0');
});

test('a load paints the groups and the tab count', async () => {
  const t = await loaded();
  deepEqual(t.calls[0].params, { size: 100 });
  assert.match(t.el.innerHTML, /Missing files/);
  assert.match(t.el.innerHTML, /Gone Song/);
  deepEqual(t.tabs.at(-1), ['attention', 1]);
});

test('a capped kind heads its group 5,000+', async () => {
  const answer = list([ITEM], { missing: 7200, trash: 0 });
  answer.attention.capped = ['missing'];
  const t = await loaded({ name: 'attention' }, answer);
  assert.match(t.el.innerHTML, /<span class="ma-group-n">5,000\+<\/span>/);
  assert.match(t.el.innerHTML, /Only the first 5,000 of a kind show here\./);
});

test('a kind route asks for that kind, an alias too; Trash asks for the trash', () => {
  deepEqual(harness({ name: 'attention', kind: 'covers' }).calls[0].params, { size: 100, kind: 'no-cover' });
  deepEqual(harness({ name: 'attention', kind: 'colors' }).calls[0].params, { size: 100 });
  deepEqual(harness({ name: 'trash' }).calls[0].params, { size: 100, kind: 'trash' });
});

test('an empty list and a failed load say so', async () => {
  const t = await loaded({ name: 'attention' }, list([]));
  assert.match(t.el.innerHTML, /Nothing needs your attention\./);
  const bad = harness({ name: 'attention' });
  bad.calls[0].d.reject(failure('This needs Octo to run its own library', 0, 'not_octo'));
  await flush();
  assert.match(bad.el.innerHTML, /This needs Octo to run its own library/);
  assert.match(bad.el.innerHTML, /data-ma-act="reload"/);
});

const S1 = { 'data-ma-kind': 'missing', 'data-ma-key': 'song:s1' };
const fix = (t, id, more = {}) => click(t.el, { 'data-ma-act': 'fix', ...S1, 'data-ma-fix': id, ...more });

test('This is fine posts the check it was shown, then offers Undo', async () => {
  const t = await loaded();
  fix(t, 'dismiss');
  await flush();
  deepEqual(t.posts[0].params, { kind: 'missing', key: 'song:s1', action: 'dismiss', check: 'c0ffee' });
  t.posts[0].d.resolve({ attentionAction: { done: true, runId: null, words: 'Marked as fine.', state: 'fixed' } });
  await flush();
  assert.ok(t.announced.includes('Gone Song Marked as fine.'));
  assert.ok(t.calls.some(c => c.params.size === 1), 'the counts are read again');
  const [id, html] = t.el.swaps.at(-1);
  assert.equal(id, 'missing|song:s1');
  assert.match(html, /data-ma-act="undo" data-ma-kind="missing" data-ma-key="song:s1"/);
  click(t.el, { 'data-ma-act': 'undo', ...S1 });
  await flush();
  deepEqual(t.posts[1].params, { kind: 'missing', key: 'song:s1', action: 'undismiss' });
  t.posts[1].d.resolve({ attentionAction: { done: true, words: 'Back on the list.' } });
  await flush();
  assert.ok(t.announced.includes('Back on the list.'));
  // Leaving clears the Undo timer, so nothing waits on the clock
  t.cleanup();
});

test('a fix that asks first does nothing on Cancel, and runs on the danger button', async () => {
  const cancel = await loaded(undefined, undefined, { ask: 'cancel' });
  fix(cancel, 'remove');
  await flush();
  assert.equal(cancel.asks[0].title, 'Remove Gone Song from the library?');
  deepEqual(cancel.asks[0].buttons, [{ id: 'go', label: 'Remove', danger: true }, { id: 'cancel', label: 'Cancel' }]);
  assert.equal(cancel.posts.length, 0, 'Cancel posts nothing');
  const go = await loaded();
  fix(go, 'remove');
  await flush();
  assert.equal(go.posts[0].params.action, 'remove');
});

test('a fix a Manage run took reads Fixed. with the run Undo', async () => {
  const t = await loaded();
  fix(t, 'lookForIt');
  await flush();
  t.posts[0].d.resolve({ attentionAction: { done: true, runId: 'run-1', words: 'Moving it to the trash.', state: 'fixed' } });
  await flush();
  deepEqual(t.runs, [['run-1', { total: 1, noun: 'songs' }]]);
  assert.ok(t.announced.includes('Gone Song Fixed.'));
  const [, html] = t.el.swaps.at(-1);
  assert.match(html, /is-fixed/);
  assert.match(html, /data-ma-act="undorun"/);
  click(t.el, { 'data-ma-act': 'undorun', ...S1 });
  await flush();
  deepEqual(t.finished, [['undo', 'run-1']]);
  deepEqual(t.runs.at(-1), ['r-back', { total: 1, noun: 'songs' }]);
  assert.ok(t.announced.includes('Gone Song Putting it back.'));
});

test('a finished fix shows a check; a started one shows its words without one', async () => {
  const done = await loaded();
  fix(done, 'lookForIt');
  await flush();
  done.posts[0].d.resolve({ attentionAction: { done: true, runId: null, words: 'Read again.', state: 'fixed' } });
  await flush();
  assert.match(done.el.swaps.at(-1)[1], /is-fixed[^]*pi-check[^]*Read again\./);
  const started = await loaded();
  fix(started, 'lookForIt');
  await flush();
  started.posts[0].d.resolve({ attentionAction: { done: true, runId: null, words: 'Octo is looking in that folder now.', state: 'started' } });
  await flush();
  const html = started.el.swaps.at(-1)[1];
  assert.doesNotMatch(html, /pi-check|is-fixed/);
  assert.match(html, /Octo is looking in that folder now\./);
});

test('a failed fix says why in its own row; This changed adds Refresh; nothing toasts', async () => {
  const t = await loaded();
  fix(t, 'lookForIt');
  await flush();
  t.posts[0].d.reject(failure('This changed. Refresh to see it now.', 70, 'attention_changed'));
  await flush();
  assert.match(noteOf(t, 'missing|song:s1'), /^This changed\. Refresh to see it now\. <button[^>]*data-ma-act="reload"/);
  fix(t, 'lookForIt');
  await flush();
  t.posts[1].d.reject(failure("That isn't ready on this server yet.", 0, 'not_ready'));
  await flush();
  assert.equal(noteOf(t, 'missing|song:s1'), "That isn&#39;t ready on this server yet.");
  assert.equal(t.toasts.length, 0);
});

test('one song under two kinds is two rows, and each fix reaches its own kind', async () => {
  const tags = { ...ITEM, kind: 'missing-tags', check: 'aa', title: 'Song One', fixes: [fine] };
  const lyrics = { ...ITEM, kind: 'no-lyrics', check: 'bb', title: 'Song One', fixes: [fine] };
  const t = await loaded({ name: 'attention' }, list([tags, lyrics], { 'missing-tags': 1, 'no-lyrics': 1 }));
  assert.match(t.el.innerHTML, /data-ma-row="missing-tags\|song:s1"/);
  assert.match(t.el.innerHTML, /data-ma-row="no-lyrics\|song:s1"/);
  click(t.el, { 'data-ma-act': 'fix', 'data-ma-kind': 'no-lyrics', 'data-ma-key': 'song:s1', 'data-ma-fix': 'dismiss' });
  click(t.el, { 'data-ma-act': 'fix', 'data-ma-kind': 'missing-tags', 'data-ma-key': 'song:s1', 'data-ma-fix': 'dismiss' });
  await flush();
  deepEqual(t.posts.map(p => [p.params.kind, p.params.check]), [['no-lyrics', 'bb'], ['missing-tags', 'aa']],
    'the second fix is not held up by the first row being busy');
  t.posts[0].d.resolve({ attentionAction: { done: true, words: 'Marked as fine.', state: 'fixed' } });
  await flush();
  deepEqual(t.el.swaps.map(([id]) => id), ['no-lyrics|song:s1'], 'only the no-lyrics row changes');
  click(t.el, { 'data-ma-act': 'undo', 'data-ma-kind': 'missing-tags', 'data-ma-key': 'song:s1' });
  await flush();
  assert.equal(t.posts.length, 2, 'the other kind has no Undo to offer');
  click(t.el, { 'data-ma-act': 'undo', 'data-ma-kind': 'no-lyrics', 'data-ma-key': 'song:s1' });
  await flush();
  deepEqual(t.posts[2].params, { kind: 'no-lyrics', key: 'song:s1', action: 'undismiss' });
  t.cleanup();
});

test('Keep both is a mark with Undo', async () => {
  const pair = {
    kind: 'versions', key: 'song:v1', check: 'v', title: 'Live Song', songIds: ['v1'],
    fixes: [{ id: 'keepThis', label: 'Keep this one', does: 'Keeps it.' }, { id: 'keepBoth', label: 'Keep both', does: 'Keeps both.' }],
  };
  const t = await loaded({ name: 'attention' }, list([pair], { versions: 1 }));
  click(t.el, { 'data-ma-act': 'fix', 'data-ma-kind': 'versions', 'data-ma-key': 'song:v1', 'data-ma-fix': 'keepBoth' });
  await flush();
  deepEqual(t.posts[0].params, { kind: 'versions', key: 'song:v1', action: 'keepBoth', check: 'v' });
  t.posts[0].d.resolve({ attentionAction: { done: true, words: 'Kept as they are.', state: 'fixed' } });
  await flush();
  assert.ok(t.announced.includes('Live Song Kept as they are.'));
  assert.match(t.el.swaps.at(-1)[1], /data-ma-act="undo"/);
  t.cleanup();
});

test('leaving the page ends an Undo offer at once, before the view is torn down', async () => {
  const set = [];
  const cleared = [];
  sandbox.window.setTimeout = (fn, ms) => {
    const id = setTimeout(fn, ms);
    set.push(id);
    return id;
  };
  sandbox.window.clearTimeout = id => {
    cleared.push(id);
    clearTimeout(id);
  };
  try {
    const t = await loaded({ name: 'attention' }, list([ITEM]));
    fix(t, 'dismiss');
    await flush();
    t.posts[0].d.resolve({ attentionAction: { done: true, words: 'Marked as fine.', state: 'fixed' } });
    await flush();
    assert.equal(set.length, 1, 'the Undo offer runs on one timer');
    t.ctl.abort();
    assert.equal(cleared.length, 1, 'the abort itself ends the timer');
    assert.equal(cleared[0], set[0]);
    t.cleanup();
  } finally {
    delete sandbox.window.setTimeout;
    delete sandbox.window.clearTimeout;
  }
});

test('Show more answered after a Refresh changes nothing, and a Refresh drops old Undo offers', async () => {
  const answer = list([ITEM]);
  answer.attention.next = '0|song:s1';
  const t = await loaded({ name: 'attention' }, answer);
  fix(t, 'dismiss');
  await flush();
  t.posts[0].d.resolve({ attentionAction: { done: true, words: 'Marked as fine.', state: 'fixed' } });
  await flush();
  click(t.el, { 'data-ma-act': 'more' });
  click(t.el, { 'data-ma-act': 'reload' });
  const more = t.calls.find(c => c.params.cursor);
  const fresh = t.calls.at(-1);
  fresh.d.resolve(list([{ ...ITEM, key: 'song:s2', title: 'Fresh Song' }]));
  await flush();
  more.d.resolve(list([{ ...ITEM, key: 'song:s9', title: 'Stale Song' }]));
  await flush();
  assert.match(t.el.innerHTML, /Fresh Song/);
  assert.doesNotMatch(t.el.innerHTML, /Stale Song/);
  click(t.el, { 'data-ma-act': 'undo', ...S1 });
  await flush();
  assert.equal(t.posts.length, 1, 'the Undo offer ended with the list it belonged to');
});

test('chips move only through ctx.navigate', async () => {
  const t = await loaded();
  click(t.el, { 'data-ma-act': 'go', 'data-ma-kind': 'no-cover' });
  click(t.el, { 'data-ma-act': 'go', 'data-ma-kind': '' });
  click(t.el, { 'data-ma-act': 'go', 'data-ma-kind': 'trash' });
  deepEqual(t.navs, ['#/attention/no-cover', '#/trash'], 'the open chip does not navigate');
});

test('nothing touches the page after the view leaves', async () => {
  const t = harness({ name: 'attention' });
  const painted = t.el.innerHTML;
  t.cleanup();
  assert.equal(t.el.listeners.size, 0, 'every listener is removed');
  t.calls[0].d.resolve(list([ITEM]));
  await flush();
  assert.equal(t.el.innerHTML, painted);
  assert.equal(t.tabs.length, 0);
});

test('a fix answered after the view left changes nothing', async () => {
  const t = await loaded();
  fix(t, 'dismiss');
  await flush();
  const tabs = t.tabs.length;
  t.ctl.abort();
  t.posts[0].d.resolve({ attentionAction: { done: true, words: 'Marked as fine.', state: 'fixed' } });
  await flush();
  assert.equal(t.announced.length, 0);
  assert.equal(t.tabs.length, tabs);
  assert.equal(t.calls.length, 1, 'no count read after leaving');
});

const LYRICS_ITEM = {
  kind: 'no-lyrics',
  key: 'lyrics:all',
  check: 'l',
  title: '120 songs have no lyrics',
  songIds: [],
  fixes: [{ id: 'findLyrics', label: 'Find lyrics', does: 'Looks for lyrics.', client: 'lyrics' }, fine],
};
const LYRICS_ROW = 'no-lyrics|lyrics:all';
const noLyricsPage = n => ({
  attention: { counts: { 'no-lyrics': n }, items: Array.from({ length: n }, (_, i) => ({ kind: 'no-lyrics', key: `song:n${i}`, songIds: [`n${i}`] })), next: null },
});

test('Find lyrics sends the no-lyrics list 50 songs at a time and ends with how many got lyrics', async () => {
  const t = await loaded({ name: 'attention' }, list([LYRICS_ITEM], { 'no-lyrics': 1 }));
  click(t.el, { 'data-ma-act': 'fix', 'data-ma-kind': 'no-lyrics', 'data-ma-key': 'lyrics:all', 'data-ma-fix': 'findLyrics' });
  await flush();
  deepEqual(t.calls[1].params, { kind: 'no-lyrics', size: 500 });
  assert.match(noteOf(t, LYRICS_ROW), /^Getting the songs with no lyrics\. <button[^>]*data-ma-act="stoplyrics"/);
  t.calls[1].d.resolve(noLyricsPage(120));
  await flush();
  assert.match(noteOf(t, LYRICS_ROW), /^Looking for lyrics: 0 of 120 songs\./);
  for (const [at, size, found] of [[0, 50, 30], [1, 50, 25], [2, 20, 15]]) {
    const sent = t.posts[at].params;
    assert.equal(sent.ids.length, size);
    deepEqual([sent.kind, sent.key, sent.action, sent.check], ['no-lyrics', 'lyrics', 'findLyrics', undefined]);
    t.posts[at].d.resolve({ attentionAction: { done: true, state: 'fixed', found, looked: size } });
    await flush();
  }
  assert.equal(t.posts.length, 3);
  assert.equal(t.posts[1].params.ids[0], 'n50');
  assert.match(noteOf(t, LYRICS_ROW), /^Found lyrics for 70 of 120 songs\. <button[^>]*data-ma-act="reload"/);
  assert.ok(t.announced.includes('Found lyrics for 70 of 120 songs.'));
  assert.equal(t.toasts.length, 0);
});

test('Stop ends Find lyrics after the batch in flight; leaving ends it too', async () => {
  const t = await loaded({ name: 'attention' }, list([LYRICS_ITEM], { 'no-lyrics': 1 }));
  click(t.el, { 'data-ma-act': 'fix', 'data-ma-kind': 'no-lyrics', 'data-ma-key': 'lyrics:all', 'data-ma-fix': 'findLyrics' });
  await flush();
  t.calls[1].d.resolve(noLyricsPage(120));
  await flush();
  click(t.el, { 'data-ma-act': 'stoplyrics' });
  assert.equal(noteOf(t, LYRICS_ROW), 'Stopping after these songs.');
  t.posts[0].d.resolve({ attentionAction: { done: true, found: 12, looked: 50 } });
  await flush();
  assert.equal(t.posts.length, 1, 'no batch after Stop');
  assert.match(noteOf(t, LYRICS_ROW), /^Found lyrics for 12 of 50 songs\. Stopped\./);

  const gone = await loaded({ name: 'attention' }, list([LYRICS_ITEM], { 'no-lyrics': 1 }));
  click(gone.el, { 'data-ma-act': 'fix', 'data-ma-kind': 'no-lyrics', 'data-ma-key': 'lyrics:all', 'data-ma-fix': 'findLyrics' });
  await flush();
  gone.calls[1].d.resolve(noLyricsPage(120));
  await flush();
  gone.ctl.abort();
  gone.posts[0].d.resolve({ attentionAction: { done: true, found: 12, looked: 50 } });
  await flush();
  assert.equal(gone.posts.length, 1, 'leaving the page stops the run');
  assert.equal(gone.announced.length, 0);
});

test('Old trash opens the trash through ctx.navigate', async () => {
  const old = {
    kind: 'old-trash',
    key: 'old:777600000',
    check: 'o',
    title: 'Trash holds 2 songs from more than 30 days ago',
    songIds: [],
    fixes: [{ id: 'openTrash', label: 'Open the trash', does: 'Opens the trash.', client: 'trash' }, fine],
  };
  const t = await loaded({ name: 'attention' }, list([old], { 'old-trash': 1 }));
  assert.match(t.el.innerHTML, /Old trash/);
  click(t.el, { 'data-ma-act': 'fix', 'data-ma-kind': 'old-trash', 'data-ma-key': 'old:777600000', 'data-ma-fix': 'openTrash' });
  await flush();
  deepEqual(t.navs, ['#/trash']);
  assert.equal(t.posts.length, 0);
});

const POOL_KEY = 'pool:/m/.octo-trash/p.flac';
const TRASH = {
  attention: {
    counts: { missing: 1, trash: 4 },
    total: 1,
    trash: {
      rows: [
        { key: 'run:r9:11', source: 'run', songId: 'x11', title: 'Eleven', removedBy: 'ana', removedAt: 5, runId: 'r9', item: 11, blocksDownloads: false },
        { key: 'app:a9', source: 'app', songId: 'a9', title: 'Nine', removedBy: 'bo', removedAt: 4, blocksDownloads: true },
        { key: POOL_KEY, source: 'pool', songId: '', title: 'Pool Song', removedBy: 'family', removedAt: 3, blocksDownloads: false },
      ],
      next: null,
      runCount: 2,
      appCount: 1,
      poolCount: 1,
    },
  },
};

test('each trash row names where it came from in one word', async () => {
  deepEqual(plain(Att.SOURCES), { run: 'Octo', app: 'Apps', pool: 'Family' });
  const t = await loaded({ name: 'trash' }, TRASH);
  const labels = [...t.el.innerHTML.matchAll(/data-ma-source="([^"]*)">([^<]*)</g)].map(m => [m[1], m[2]]);
  deepEqual(labels, [['run', 'Octo'], ['app', 'Apps'], ['pool', 'Family']]);
  assert.match(t.el.innerHTML, /Removed when no one in Family had it any more, on /);
  assert.match(t.el.innerHTML, /data-ma-row="trash\|pool:\/m\/\.octo-trash\/p\.flac"/);
  const family = t.el.innerHTML.split('data-ma-row=').find(part => part.startsWith(`"trash|${POOL_KEY}"`));
  assert.doesNotMatch(family, /allowDownloads/, 'a Family file keeps no download');
});

test('Empty trash names every song the trash holds, says it cannot be undone, and posts that count', async () => {
  const t = await loaded({ name: 'trash' }, TRASH);
  assert.match(t.el.innerHTML, /data-ma-act="empty"/);
  assert.match(t.el.innerHTML, /4 songs in the trash/, 'the Family row counts');
  assert.doesNotMatch(t.el.innerHTML, /days left/);
  assert.match(t.el.innerHTML, /Allow downloading again/);
  click(t.el, { 'data-ma-act': 'empty' });
  await flush();
  assert.equal(t.asks[0].title, 'Delete 4 songs for good?');
  assert.equal(t.asks[0].body, "This empties the trash. It can't be undone.");
  deepEqual(t.asks[0].buttons, [{ id: 'go', label: 'Delete for good', danger: true }, { id: 'cancel', label: 'Cancel' }]);
  assert.equal(t.asks[0].fallback, 'cancel');
  deepEqual(t.posts[0].params, { kind: 'trash', key: 'all', action: 'empty', count: 4 });
  t.posts[0].d.resolve({ attentionAction: { done: true, state: 'fixed', words: 'Deleted 4 songs for good.' } });
  await flush();
  assert.ok(t.announced.includes('Deleted 4 songs for good.'));
  const reread = t.calls.at(-1);
  deepEqual(reread.params, { size: 100, kind: 'trash' });
  reread.d.resolve({ attention: { counts: { trash: 0 }, trash: { rows: [], next: null, runCount: 0, appCount: 0, poolCount: 0 } } });
  await flush();
  assert.match(t.el.innerHTML, /The trash is empty\.[^]*data-ma-head-note[^>]*>Deleted 4 songs for good\.</);

  const kept = await loaded({ name: 'trash' }, TRASH, { ask: 'cancel' });
  click(kept.el, { 'data-ma-act': 'empty' });
  await flush();
  assert.equal(kept.posts.length, 0, 'Cancel deletes nothing');
});

test('Empty trash on a trash that changed shows what it holds now, with the reason on top', async () => {
  const t = await loaded({ name: 'trash' }, TRASH);
  click(t.el, { 'data-ma-act': 'empty' });
  await flush();
  t.posts[0].d.reject(failure('This changed. Refresh to see it now.', 70, 'attention_changed'));
  await flush();
  const reread = t.calls.at(-1);
  deepEqual(reread.params, { size: 100, kind: 'trash' });
  reread.d.resolve(TRASH);
  await flush();
  assert.match(t.el.innerHTML, /data-ma-head-note[^>]*>This changed\. Refresh to see it now\.</);
  assert.equal(t.toasts.length, 0);
});

test('Put back: a run row through manageUndo, an app row through attentionAction; the head follows', async () => {
  const t = await loaded({ name: 'trash' }, TRASH);
  const sum = { textContent: '' };
  const emptyBtn = { disabled: false, removed: false, remove() { this.removed = true; } };
  t.el.nodes.set('.ma-trash-sum', sum);
  t.el.nodes.set('[data-ma-act="empty"]', emptyBtn);
  click(t.el, { 'data-ma-act': 'trash', 'data-ma-kind': 'trash', 'data-ma-key': 'run:r9:11', 'data-ma-do': 'restore' });
  click(t.el, { 'data-ma-act': 'trash', 'data-ma-kind': 'trash', 'data-ma-key': 'app:a9', 'data-ma-do': 'allowDownloads' });
  await flush();
  deepEqual(t.posts.map(p => [p.name, p.params]), [
    ['manageUndo', { runId: 'r9', item: [11] }],
    ['attentionAction', { kind: 'trash', key: 'app:a9', action: 'allowDownloads' }],
  ]);
  t.posts[0].d.resolve({ manageRun: { runId: 'r-u' } });
  t.posts[1].d.resolve({ attentionAction: { done: true, state: 'fixed', words: 'Octo can download it again.' } });
  await flush();
  deepEqual(t.runs, [['r-u', { total: 1, noun: 'songs' }]]);
  assert.equal(sum.textContent, '3 songs in the trash');
  assert.equal(emptyBtn.removed, false);
  assert.equal(noteOf(t, 'trash|app:a9'), 'Octo can download it again.');
  click(t.el, { 'data-ma-act': 'trash', 'data-ma-kind': 'trash', 'data-ma-key': 'app:a9', 'data-ma-do': 'restore' });
  await flush();
  deepEqual(t.posts[2].params, { kind: 'trash', key: 'app:a9', action: 'restore' });
  t.posts[2].d.resolve({ attentionAction: { done: true, state: 'fixed', words: 'Put back.' } });
  await flush();
  assert.equal(sum.textContent, '2 songs in the trash');
  assert.equal(emptyBtn.removed, false, 'the Family song is still there to delete');
  assert.equal(t.toasts.length, 0);

  const last = await loaded({ name: 'trash' }, {
    attention: { counts: { trash: 1 }, trash: { rows: [TRASH.attention.trash.rows[1]], next: null, runCount: 0, appCount: 1 } },
  });
  const lastSum = { textContent: '' };
  const lastBtn = { disabled: false, removed: false, remove() { this.removed = true; } };
  last.el.nodes.set('.ma-trash-sum', lastSum);
  last.el.nodes.set('[data-ma-act="empty"]', lastBtn);
  click(last.el, { 'data-ma-act': 'trash', 'data-ma-kind': 'trash', 'data-ma-key': 'app:a9', 'data-ma-do': 'restore' });
  await flush();
  last.posts[0].d.resolve({ attentionAction: { done: true, state: 'fixed', words: 'Put back.' } });
  await flush();
  assert.equal(lastSum.textContent, '0 songs in the trash');
  assert.equal(lastBtn.removed, true, 'nothing is left to empty');
});

test('Put back of a Family row goes through attentionAction and takes it off the count', async () => {
  const t = await loaded({ name: 'trash' }, TRASH);
  const sum = { textContent: '' };
  t.el.nodes.set('.ma-trash-sum', sum);
  click(t.el, { 'data-ma-act': 'trash', 'data-ma-kind': 'trash', 'data-ma-key': POOL_KEY, 'data-ma-do': 'restore' });
  await flush();
  deepEqual(t.posts.map(p => [p.name, p.params]), [
    ['attentionAction', { kind: 'trash', key: POOL_KEY, action: 'restore' }],
  ]);
  t.posts[0].d.resolve({ attentionAction: { done: true, state: 'fixed', words: 'Put back.' } });
  await flush();
  assert.equal(sum.textContent, '3 songs in the trash');
  assert.equal(t.el.swaps.at(-1)[0], `trash|${POOL_KEY}`);
  assert.match(t.el.swaps.at(-1)[1], /is-fixed[^]*Put back\./);
  assert.equal(t.runs.length, 0, 'no Manage run for a Family file');
});

test("a Put back whose saved copy is gone, or went back only in part, says so in its row", async () => {
  const gone = await loaded({ name: 'trash' }, TRASH);
  click(gone.el, { 'data-ma-act': 'trash', 'data-ma-kind': 'trash', 'data-ma-key': 'run:r9:11', 'data-ma-do': 'restore' });
  await flush();
  gone.posts[0].d.reject(failure("The saved copy is gone, so this can't be undone.", 70, 'not_found'));
  await flush();
  assert.equal(noteOf(gone, 'trash|run:r9:11'), 'The saved copy is gone, so this can&#39;t be undone.');
  assert.equal(gone.toasts.length, 0);

  const part = await loaded({ name: 'trash' }, TRASH);
  const sum = { textContent: 'unchanged' };
  part.el.nodes.set('.ma-trash-sum', sum);
  click(part.el, { 'data-ma-act': 'trash', 'data-ma-kind': 'trash', 'data-ma-key': 'run:r9:11', 'data-ma-do': 'restore' });
  await flush();
  part.posts[0].d.resolve({ manageRun: { runId: 'r-p', words: '1 could not be put back because their saved copy is gone.' } });
  await flush();
  assert.match(noteOf(part, 'trash|run:r9:11'), /^1 could not be put back because their saved copy is gone\. <button[^>]*data-ma-act="reload"/);
  deepEqual(part.runs, [['r-p', { total: 1, noun: 'songs' }]]);
  assert.equal(part.el.swaps.length, 0, 'the row stays');
  assert.equal(sum.textContent, 'unchanged', 'the count waits for the next load');
  assert.equal(part.toasts.length, 0);
});

test('fixes the player runs open the inspector or the run actions', async () => {
  const item = {
    kind: 'no-cover',
    key: 'album:al1',
    check: 'x',
    title: 'Bare',
    albumId: 'al1',
    songIds: [],
    fixes: [{ id: 'findCover', label: 'Find a cover', does: 'Opens the cover.', client: 'cover' }, fine],
  };
  const run = {
    kind: 'interrupted-edit',
    key: 'run:r1',
    check: 'y',
    title: 'Fix 40 songs',
    runId: 'r1',
    songIds: [],
    fixes: [{ id: 'finish', label: 'Finish it', does: 'Finishes it.', client: 'finish' }, fine],
  };
  const t = await loaded({ name: 'attention' }, list([item, run], { 'no-cover': 1, 'interrupted-edit': 1 }));
  click(t.el, { 'data-ma-act': 'fix', 'data-ma-kind': 'no-cover', 'data-ma-key': 'album:al1', 'data-ma-fix': 'findCover' });
  click(t.el, { 'data-ma-act': 'fix', 'data-ma-kind': 'interrupted-edit', 'data-ma-key': 'run:r1', 'data-ma-fix': 'finish' });
  await flush();
  assert.equal(t.inspected[0].kind, 'album');
  deepEqual(t.inspected[0].ids, ['al1']);
  assert.equal(t.inspected[0].focus, 'cover');
  deepEqual(t.finished, [['finish', 'r1']]);
  deepEqual(t.runs[0][0], 'r-next');
  assert.equal(t.posts.length, 0, 'the player runs these itself');
});

test('the view never touches the address and keeps to the player words', () => {
  for (const banned of ['location.', 'history.', 'pushState', 'replaceState', 'innerHTML +=']) {
    assert.ok(!SOURCE.includes(banned), `no ${banned}`);
  }
  // Built from parts so this file passes the same rules it checks
  assert.ok(!SOURCE.toLowerCase().includes(['pre', 'view'].join('')), 'a fix hint is never called that');
  assert.ok(!SOURCE.includes(String.fromCharCode(0x2014)), 'no long dash');
  assert.match(SOURCE, /registerView\('attention', \{ render \}\)/);
});

test('markedFine updates group count, pauses Undo timer on hover/focus, and restores focus on last row drop', async () => {
  const scheduled = [];
  let nextId = 1;
  sandbox.window.setTimeout = (fn, ms) => {
    const id = nextId;
    nextId += 1;
    scheduled.push({ id, fn, ms, cleared: false });
    return id;
  };
  sandbox.window.clearTimeout = id => {
    const hit = scheduled.find(x => x.id === id);
    if (hit) hit.cleared = true;
  };
  try {
    const t = await loaded({ name: 'attention' }, list([ITEM], { missing: 1 }));
    const rowListeners = new Map();
    const activeChipFocused = [];
    const activeChip = {
      matches: () => true,
      hasAttribute: () => false,
      focus: () => activeChipFocused.push('chip'),
    };
    const badge = { textContent: '1' };
    const groupNode = {
      removed: false,
      nextElementSibling: null,
      previousElementSibling: null,
      getAttribute: n => (n === 'data-ma-group' ? 'missing' : null),
      querySelector: sel => (sel === '.ma-group-n' ? badge : null),
      remove() { this.removed = true; },
    };
    const undoBtn = {};
    const ownerDocument = { activeElement: undoBtn };
    const liveRow = {
      removed: false,
      ownerDocument,
      nextElementSibling: null,
      previousElementSibling: null,
      getAttribute: n => (n === 'data-ma-row' ? 'missing|song:s1' : null),
      setAttribute() {},
      closest: sel => (sel === '.ma-group' ? groupNode : null),
      contains: node => node === undoBtn,
      querySelector: () => null,
      querySelectorAll: () => [],
      addEventListener: (type, fn) => rowListeners.set(type, fn),
      set outerHTML(_html) {},
      remove() { this.removed = true; },
    };
    t.el.querySelector = sel => (sel === '.ma-chip.is-on' ? activeChip : null);
    t.el.querySelectorAll = sel => {
      if (sel === '[data-ma-row]') return liveRow.removed ? [] : [liveRow];
      if (sel === '[data-ma-group]') return [groupNode];
      return [];
    };

    fix(t, 'dismiss');
    await flush();
    t.posts[0].d.resolve({ attentionAction: { done: true, words: 'Marked as fine.', state: 'fixed' } });
    await flush();

    assert.equal(badge.textContent, '0');
    assert.equal(scheduled.length, 1);
    assert.equal(scheduled[0].ms, 10000);

    rowListeners.get('focusin')();
    assert.equal(scheduled[0].cleared, true);

    rowListeners.get('focusout')({ relatedTarget: null });
    assert.equal(scheduled.length, 2);
    assert.ok(scheduled[1].ms >= 3000);

    scheduled[1].fn();
    assert.equal(liveRow.removed, true);
    assert.equal(groupNode.removed, true);
    assert.deepEqual(activeChipFocused, ['chip']);
    t.cleanup();
  } finally {
    delete sandbox.window.setTimeout;
    delete sandbox.window.clearTimeout;
  }
});
