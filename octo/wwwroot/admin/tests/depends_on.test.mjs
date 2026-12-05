// The dependents helper (the `// ── Dependents` block of admin.js) and the lint that keeps it in use:
// rows that wait on a switch or choice above them are held and released by markup, never by
// code that writes `disabled` on a control inside such a row.
//
//   node --test octo/wwwroot/admin/tests/depends_on.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { Event, parseHtml } from './lib/mini_dom.mjs';
import { atLeast, stripComments } from './lib/source_text.mjs';

const read = path => readFileSync(new URL(path, import.meta.url), 'utf8');
const source = read('../admin.js');
const css = read('../admin.css');
const html = read('../index.html');

const start = source.indexOf('// ── Dependents');
const end = source.indexOf('// ── end Dependents');
assert.ok(start > 0 && end > start, 'the Dependents block is in admin.js');
const block = source.slice(start, end);

// One top-level function of admin.js, from its first line to the closing brace at column 0.
function functionSource(name) {
  const found = new RegExp(`^(?:async )?function ${name}\\(`, 'm').exec(source);
  if (!found) return '';
  return source.slice(found.index, source.indexOf('\n}\n', found.index) + 3);
}

// ── The lint ────────────────────────────────────────────────────────────────

const DEPENDS = '[data-depends-on], [data-depends-any]';
const KINDS = '.set-row, details, .set-section, form, .set-card, div.set-group';

// A line starting in column 0 opens a top-level statement; one statement is the lint's "function".
function statementAround(lines, index) {
  let from = index;
  while (from > 0 && !/^[A-Za-z_$]/.test(lines[from])) from -= 1;
  let to = index + 1;
  while (to < lines.length && !/^[A-Za-z_$]/.test(lines[to])) to += 1;
  return lines.slice(from, to).join('\n');
}

function lintDepends(markup, js) {
  const doc = parseHtml(markup);
  const hits = [];
  const containers = Array.from(doc.querySelectorAll(DEPENDS));
  const nameOf = el => el.id || `${el.localName}.${el.className.split(/\s+/).join('.')}`;
  const idsOf = el => (el.getAttribute('data-depends-on') ?? el.getAttribute('data-depends-any')).split(/\s+/).filter(Boolean);
  const edges = new Map(containers.map(container => [container, new Set()]));

  containers.forEach(container => {
    const name = nameOf(container);
    const ids = idsOf(container);
    if (!container.matches(KINDS)) hits.push(`${name} is not a row, details, section, form, card or group`);
    if (container.hasAttribute('data-depends-on') && container.hasAttribute('data-depends-any')) {
      hits.push(`${name} has both data-depends-on and data-depends-any`);
    }
    ids.forEach(id => {
      const target = doc.getElementById(id);
      if (!target) { hits.push(`missing control "${id}" in ${name}`); return; }
      if (!['input', 'select'].includes(target.localName)) hits.push(`"${id}" in ${name} is not an input or select`);
      const holder = target.closest(DEPENDS);
      if (holder) edges.get(container).add(holder);
    });
    const oneSelect = ids.length === 1 && doc.getElementById(ids[0])?.localName === 'select';
    if (container.hasAttribute('data-depends-when') && !oneSelect) hits.push(`data-depends-when needs exactly one select in ${name}`);
    if (container.hasAttribute('data-depends-hide') && !oneSelect) hits.push(`data-depends-hide needs exactly one select in ${name}`);
  });

  Array.from(doc.querySelectorAll('[data-held-for]')).forEach(el => {
    const owner = el.closest(DEPENDS);
    if (!owner) hits.push(`data-held-for "${el.getAttribute('data-held-for')}" sits outside any depends container`);
    else if (!idsOf(owner).includes(el.getAttribute('data-held-for'))) {
      hits.push(`data-held-for "${el.getAttribute('data-held-for')}" is not a parent of ${nameOf(owner)}`);
    }
  });
  Array.from(doc.querySelectorAll('[data-held-only]')).forEach(el => {
    if (!el.closest(DEPENDS)) hits.push('data-held-only sits outside any depends container');
  });

  const seen = new Set();
  const walk = (container, path) => {
    if (path.includes(container)) {
      const loop = path.slice(path.indexOf(container)).map(nameOf);
      const key = [...loop].sort().join(' ');
      if (!seen.has(key)) { seen.add(key); hits.push(`cycle ${[...loop, loop[0]].join(' -> ')}`); }
      return;
    }
    edges.get(container).forEach(next => walk(next, [...path, container]));
  };
  containers.forEach(container => walk(container, []));

  const inside = new Map();
  containers.forEach(container => {
    inside.set(container.id, container);
    Array.from(container.querySelectorAll('[id]')).forEach(el => { if (!inside.has(el.id)) inside.set(el.id, container); });
  });
  const code = stripComments(js);
  const lines = code.split('\n');
  let unresolved = 0;
  lines.forEach((line, index) => {
    for (const found of line.matchAll(/document\.getElementById\('([^']+)'\)\.disabled\s*=(?!=)/g)) {
      const owner = inside.get(found[1]);
      if (owner) hits.push(`writer of "${found[1]}" sits inside depends container ${nameOf(owner)}`);
    }
    for (const found of line.matchAll(/(?<![\w$)\]'"])([A-Za-z_$][\w$]*)\.disabled\s*=(?!=)/g)) {
      const name = found[1];
      const window = statementAround(lines, index);
      const declared = new RegExp(`(?:const|let)\\s+${name}\\s*=\\s*document\\.(?:getElementById\\('([^']+)'\\)|querySelector\\('#([^']+)'\\))`).exec(window);
      if (!declared) { unresolved += 1; continue; }
      const id = declared[1] ?? declared[2];
      const owner = inside.get(id);
      if (owner) hits.push(`writer of "${id}" sits inside depends container ${nameOf(owner)}`);
    }
  });
  return { hits, containers, unresolved };
}

// A stylesheet's rules, one `{selector, body}` each, with the rules inside @media blocks listed on
// their own.
function cssRules(text) {
  const plain = text.replace(/\/\*[\s\S]*?\*\//g, '');
  return Array.from(plain.matchAll(/([^{}]+)\{([^{}]*)\}/g), found => ({ selector: found[1].trim(), body: found[2] }));
}

function cssHits(text) {
  const hits = [];
  cssRules(text).forEach(({ selector }) => {
    if (selector.includes('is-held') && selector.includes('source-priority-row')) hits.push(`${selector} pairs is-held with a list row`);
    if (selector.includes('.sw-track') && /\.is-(?!held\b)[a-z-]+/.test(selector)) hits.push(`${selector} recolors a switch for a state other than is-held`);
  });
  return hits;
}

test('(a) the markup and script of the page hold the dependents rules', t => {
  const { hits, containers, unresolved } = lintDepends(html, source);
  assert.deepEqual(hits, []);
  atLeast('depends containers', containers, 2);
  t.diagnostic(`${containers.length} depends containers; ${unresolved} .disabled = writers whose receiver the lint could not resolve`);
});

test('(a) the lint reports exactly the five seeded problems', () => {
  const { hits, unresolved } = lintDepends(read('./fixtures/lint/depends-bad.html'), read('./fixtures/lint/depends-bad.js'));
  assert.deepEqual([...hits].sort(), [
    'cycle cycle-a -> cycle-b -> cycle-a',
    'data-depends-when needs exactly one select in two-ids',
    'missing control "no-such-control" in missing-row',
    'writer of "one-line-target" sits inside depends container writer-one',
    'writer of "variable-target" sits inside depends container writer-var',
  ]);
  assert.equal(unresolved, 1, 'the receiver it cannot resolve is counted, not failed');
});

test('(n) the held look pairs with no list row and no other state recolors a switch', () => {
  assert.deepEqual(cssHits(css), []);
  assert.deepEqual(cssHits('.is-disabled .sw-track { background: red; }\n.is-held .source-priority-row { opacity: 0.4; }').length, 2);
  const held = cssRules(css).filter(rule => rule.selector.includes('.is-held') && rule.selector.includes('.sw-track'));
  atLeast('is-held switch rules', held, 1);
  assert.ok(held.some(rule => rule.body.includes('--ink-4')), 'a held switch takes the off-track color');
  assert.equal(css.includes('.set-row.is-disabled .set-info'), false, 'the old dimming rule is gone');
});

// ── The helper ──────────────────────────────────────────────────────────────

function world(markup, extra = '') {
  const doc = parseHtml(`<body>${markup}</body>`);
  const segments = { count: 0 };
  const context = { document: doc, syncSegments: () => { segments.count += 1; }, console };
  vm.createContext(context);
  vm.runInContext(`${block}\n${extra}`, context);
  const el = id => doc.getElementById(id);
  const fire = (target, type = 'change') => target.dispatchEvent(new Event(type, { bubbles: true }));
  const flip = (id, on = !el(id).checked) => { el(id).checked = on; fire(el(id)); };
  return { doc, context, segments, el, fire, flip, sync: root => context.syncDependents(root) };
}

test('(b) a parent that is off holds its row, and turning it on releases it', () => {
  const w = world(`
    <input id="p" type="checkbox">
    <div class="set-row" id="row" data-depends-on="p">
      <div class="set-info"></div>
      <input id="n" type="number"><textarea id="t"></textarea><button id="b" data-held-too></button>
    </div>`);
  w.sync();
  const row = w.el('row');
  assert.ok(row.classList.contains('is-held'));
  assert.equal(row.getAttribute('aria-disabled'), 'true');
  assert.equal(row.getAttribute('data-held-by'), 'p');
  ['n', 't', 'b'].forEach(id => {
    assert.equal(w.el(id).disabled, true, `${id} is disabled`);
    assert.equal(w.el(id).hasAttribute('data-held'), true, `${id} carries data-held`);
  });
  w.flip('p');
  assert.equal(row.classList.contains('is-held'), false);
  assert.equal(row.hasAttribute('aria-disabled'), false);
  assert.equal(row.hasAttribute('data-held-by'), false);
  ['n', 't', 'b'].forEach(id => {
    assert.equal(w.el(id).disabled, false);
    assert.equal(w.el(id).hasAttribute('data-held'), false);
  });
});

test('(c) a parent inside a held container counts as off, whatever the document order', () => {
  const parts = {
    first: `<div id="a" data-depends-on="sw-b"><input id="a-child" type="checkbox"></div>`,
    second: `<div id="b" data-depends-on="sw-c"><input id="sw-b" type="checkbox" checked></div>`,
  };
  [[parts.first, parts.second], [parts.second, parts.first]].forEach(order => {
    const w = world(`<input id="sw-c" type="checkbox">${order.join('')}`);
    w.sync();
    assert.ok(w.el('b').classList.contains('is-held'), 'b waits on sw-c');
    assert.ok(w.el('a').classList.contains('is-held'), 'a waits on sw-b, which sits in the held b');
    assert.equal(w.el('a-child').disabled, true);
    assert.equal(w.el('a').getAttribute('data-held-by'), 'sw-b');
    w.flip('sw-c');
    assert.equal(w.el('b').classList.contains('is-held'), false);
    assert.equal(w.el('a').classList.contains('is-held'), false, 'sw-b is on once b is released');
    assert.equal(w.el('a-child').disabled, false);
  });
});

test('(c) an outer hold wins over an inner parent that is on', () => {
  const w = world(`
    <input id="outer-p" type="checkbox"><input id="inner-p" type="checkbox" checked>
    <div id="outer" data-depends-on="outer-p">
      <div id="inner" data-depends-on="inner-p"><input id="leaf" type="number"></div>
    </div>`);
  w.sync();
  assert.ok(w.el('inner').classList.contains('is-held'));
  assert.equal(w.el('leaf').disabled, true);
  assert.equal(w.el('inner').hasAttribute('data-held-by'), false, 'its own parent is on; only the outer one holds');
  w.flip('outer-p');
  assert.equal(w.el('leaf').disabled, false);
  w.flip('inner-p');
  assert.equal(w.el('leaf').disabled, true, 'the inner parent now holds it on its own');
  assert.equal(w.el('inner').getAttribute('data-held-by'), 'inner-p');
});

test('(d) a select parent counts as on for the values of data-depends-when, or for any value without it', () => {
  const w = world(`
    <select id="mode"><option value="a">A</option><option value="b">B</option><option value="">None</option></select>
    <div id="listed" data-depends-on="mode" data-depends-when="b|c"><input id="listed-child"></div>
    <div id="any" data-depends-on="mode"><input id="any-child"></div>
    <div id="hidden" data-depends-on="mode" data-depends-when="b" data-depends-hide><input id="hidden-child"></div>`);
  w.sync();
  assert.equal(w.el('listed-child').disabled, true, 'a is not in the list');
  assert.equal(w.el('any-child').disabled, false, 'any value counts without data-depends-when');
  assert.equal(w.el('hidden').hidden, true, 'data-depends-hide hides instead of dimming');
  assert.equal(w.el('hidden').hasAttribute('aria-disabled'), false);
  w.el('mode').value = 'b';
  w.fire(w.el('mode'));
  assert.equal(w.el('listed-child').disabled, false);
  assert.equal(w.el('hidden').hidden, false);
  w.el('mode').value = '';
  w.fire(w.el('mode'), 'input');
  assert.equal(w.el('listed-child').disabled, true);
  assert.equal(w.el('any-child').disabled, true, 'an empty value is off');
});

test('(e) Undo draws held rows again from the values it put back', () => {
  const w = world(`
    <form id="f"><input id="p" name="A.P" type="checkbox">
      <div id="row" data-depends-on="p"><input id="c" name="A.C"></div></form>`, `
    const noop = () => {};
    const renderHeartSourceOrder = noop, renderLyricsSources = noop, renderChartChoices = noop, renderRadioDiscovery = noop;
    const renderGenreMappings = noop, renderLibraryActions = noop, renderTrustedProxies = noop, syncPlaybackSourceControl = noop, syncSaveSongsInControl = noop;
    const updateStreamSettings = noop, updateYouTubeFormat = noop, syncMinSizeMb = noop, syncAlbumHeartsWarning = noop, syncGenreUnknownRow = noop, syncLibraryActionsNotice = noop, syncLanguagePick = noop, updateDiscoveryBanner = noop;
    const formFingerprint = () => '', fingerprintOf = () => '', entriesOf = () => [], updateDirty = noop;
    ${functionSource('revertForm')}`);
  w.sync();
  const form = w.el('f');
  form._snapshot = [{ key: '|A.P', el: w.el('p'), value: 'on', checked: false, inFingerprint: true }];
  w.flip('p', true);
  assert.equal(w.el('c').disabled, false);
  w.context.revertForm(form);
  assert.equal(w.el('p').checked, false, 'Undo put the switch back');
  assert.equal(w.el('c').disabled, true, 'and the row it controls is held again');
  assert.ok(w.el('row').classList.contains('is-held'));
});

test('(f) a control disabled by other code stays disabled when its container is released', () => {
  const w = world(`
    <input id="p" type="checkbox">
    <div data-depends-on="p"><input id="other" disabled><input id="mine"></div>`);
  w.sync();
  assert.equal(w.el('other').hasAttribute('data-held'), false, 'it was not held by the container');
  assert.equal(w.el('mine').hasAttribute('data-held'), true);
  w.flip('p');
  assert.equal(w.el('other').disabled, true);
  assert.equal(w.el('mine').disabled, false);
});

test('(g) a held field still saves; a field disabled by other code does not', () => {
  const w = world(`
    <form id="f"><input id="p" name="A.One" type="checkbox">
      <div data-depends-on="p"><input name="A.Two" type="number" value="5"></div>
      <input name="A.Three" value="x" disabled>
      <input name="A.Four" value="y" data-held-note="why" disabled></form>`, `
    const isFieldDirty = () => false;
    ${functionSource('collectPatch')}`);
  w.sync();
  const { patch } = w.context.collectPatch(w.el('f'));
  assert.deepEqual(JSON.parse(JSON.stringify(patch)), { A: { One: false, Two: 5, Four: 'y' } });
});

test('(h) loadSettings fills, then holds, then marks the cards clean', () => {
  const load = functionSource('loadSettings');
  const fill = load.indexOf("document.querySelectorAll('[name]').forEach");
  const hold = load.indexOf('syncDependents();');
  const clean = load.indexOf('markClean(form);');
  assert.ok(fill > 0 && hold > fill && clean > hold, 'fill, then syncDependents(), then markClean');
  assert.equal(load.includes('updateRadioPublicationSettings'), false);
  assert.equal(load.includes('updateDownloadOnPlaySettings'), false);

  const names = ['formControls', 'entryKeyOf', 'entryOf', 'entriesOf', 'captureForm', 'fingerprintOf', 'formFingerprint', 'markClean', 'updateDirty', 'updateNavDirty'];
  const w = world(`
    <form id="f"><input id="p" name="A.P" type="checkbox">
      <div data-depends-on="p"><input name="A.C" type="number"></div>
      <div class="form-actions"></div></form>`, `
    const navItems = [];
    ${names.map(functionSource).join('\n')}`);
  const form = w.el('f');
  form.querySelector('[name="A.C"]').value = '7';
  w.sync();
  w.context.markClean(form);
  assert.equal(form.classList.contains('unsaved'), false, 'holding a field changes no value, so the card stays clean');
  form.querySelector('[name="A.C"]').value = '8';
  w.context.updateDirty(form);
  assert.equal(form.classList.contains('unsaved'), true, 'a real edit still shows');
});

test('(i) holdControl holds one control with a note that a container release never frees', () => {
  const w = world(`
    <input id="p" type="checkbox">
    <div class="set-row" id="r" data-depends-on="p"><div class="set-info"></div><input id="c"></div>`);
  w.sync();
  w.context.holdControl(w.el('c'), true, 'Needs a key first.');
  assert.equal(w.el('c').disabled, true);
  assert.equal(w.el('c').hasAttribute('data-held'), false, 'a control hold is not a container hold');
  assert.equal(w.el('c').getAttribute('data-held-note'), 'Needs a key first.');
  assert.equal(w.el('r').querySelector('.set-held-note').textContent, 'Needs a key first.');
  w.sync();
  assert.equal(w.el('r').querySelector('.set-held-note')?.textContent, 'Needs a key first.', 'a sync keeps the note');
  w.flip('p');
  assert.equal(w.el('c').disabled, true, 'releasing the container leaves the control held');
  w.context.holdControl(w.el('c'), false);
  assert.equal(w.el('c').disabled, false);
  assert.equal(w.el('c').hasAttribute('data-held-note'), false);
  assert.equal(w.el('r').querySelector('.set-held-note'), null);
});

test('(i) holdControl released inside a held container hands the control back to the container', () => {
  const w = world(`
    <input id="p" type="checkbox">
    <div class="set-row" id="r" data-depends-on="p"><div class="set-info"></div><input id="c"></div>`);
  w.sync();
  w.context.holdControl(w.el('c'), true, 'Reason');
  w.context.holdControl(w.el('c'), false);
  assert.equal(w.el('c').disabled, true, 'the container still holds it');
  assert.equal(w.el('c').hasAttribute('data-held'), true);
});

test('(j) with two parents, the first one that is off is named and its link is the one shown', () => {
  const w = world(`
    <input id="a" type="checkbox"><input id="b" type="checkbox">
    <div id="row" data-depends-on="a b">
      <a id="link-a" data-held-only data-held-for="a" hidden>Turn on a</a>
      <a id="link-b" data-held-only data-held-for="b" hidden>Turn on b</a>
      <p id="any-note" data-held-only hidden>Held</p>
      <input id="child">
    </div>`);
  w.sync();
  assert.equal(w.el('row').getAttribute('data-held-by'), 'a', 'attribute order decides when both are off');
  assert.equal(w.el('link-a').hidden, false);
  assert.equal(w.el('link-b').hidden, true);
  assert.equal(w.el('any-note').hidden, false, 'a data-held-only without data-held-for shows while held');
  w.flip('a');
  assert.equal(w.el('row').getAttribute('data-held-by'), 'b');
  assert.equal(w.el('link-a').hidden, true);
  assert.equal(w.el('link-b').hidden, false);
  w.flip('b');
  assert.equal(w.el('row').hasAttribute('data-held-by'), false);
  ['link-a', 'link-b', 'any-note'].forEach(id => assert.equal(w.el(id).hidden, true, `${id} is hidden once released`));
});

test('(l) a data-held-only element shows only while its container is held, and only for its own parent', () => {
  const w = world(`
    <input id="a" type="checkbox"><input id="b" type="checkbox">
    <div id="row" data-depends-on="a b">
      <p id="for-a" data-held-only data-held-for="a" hidden>a</p>
      <p id="for-b" data-held-only data-held-for="b" hidden>b</p>
      <p id="always" data-held-only hidden>any</p>
    </div>
    <p id="outside" data-held-only hidden>no container</p>`);
  w.sync();
  assert.deepEqual(['for-a', 'for-b', 'always', 'outside'].map(id => w.el(id).hidden), [false, true, false, true]);
  w.flip('a');
  assert.deepEqual(['for-a', 'for-b', 'always'].map(id => w.el(id).hidden), [true, false, false]);
  w.flip('b');
  assert.deepEqual(['for-a', 'for-b', 'always'].map(id => w.el(id).hidden), [true, true, true], 'nothing shows once released');
});

test('(k) data-depends-any holds only while every parent is off', () => {
  const w = world(`
    <input id="a" type="checkbox"><input id="b" type="checkbox">
    <div id="row" data-depends-any="a b"><input id="child"></div>`);
  w.sync();
  assert.equal(w.el('child').disabled, true);
  assert.equal(w.el('row').getAttribute('data-held-by'), 'a');
  w.flip('b');
  assert.equal(w.el('child').disabled, false);
  w.flip('b');
  assert.equal(w.el('child').disabled, true);
});

test('(m) a change or input on a known parent runs the sync, and one on anything else does not', () => {
  const w = world(`
    <input id="p" type="checkbox"><input id="other" type="checkbox">
    <div id="row" data-depends-on="p"><input id="child"></div>`);
  w.sync();
  assert.equal(w.el('child').disabled, true);
  w.el('p').checked = true;
  w.el('child').disabled = true;
  w.fire(w.el('other'));
  assert.equal(w.el('child').disabled, true, 'an unrelated change runs nothing');
  w.fire(w.el('p'), 'input');
  assert.equal(w.el('child').disabled, false, 'the document listener inside the block ran the sync');
});

test('(o) a hold under a control hold, then a release, leaves the control disabled with its note', () => {
  const w = world(`
    <input id="p" type="checkbox">
    <div class="set-row" id="r" data-depends-on="p"><div class="set-info"></div><input id="c"></div>`);
  w.sync();
  assert.equal(w.el('c').hasAttribute('data-held'), true);
  w.context.holdControl(w.el('c'), true, 'Reason');
  assert.equal(w.el('c').hasAttribute('data-held'), false, 'holdControl moves the hold to the control');
  w.flip('p');
  assert.equal(w.el('c').disabled, true);
  assert.equal(w.el('c').getAttribute('data-held-note'), 'Reason');
});

test('(p) a held segmented select holds its buttons too, and releases them', () => {
  const w = world(`
    <input id="p" type="checkbox">
    <div id="row" data-depends-on="p">
      <select id="sel"><option value="x">X</option><option value="y">Y</option></select>
      <div class="seg" data-seg-for="sel"><button type="button">X</button><button type="button">Y</button></div>
    </div>`);
  w.sync();
  const seg = w.el('row').querySelector('.seg');
  assert.ok(seg.classList.contains('is-held'));
  assert.equal(w.segments.count, 1, 'the thumbs are placed again after a segment changed');
  seg.querySelectorAll('button').forEach(button => {
    assert.equal(button.disabled, true);
    assert.equal(button.hasAttribute('data-held'), true);
  });
  w.flip('p');
  assert.equal(seg.classList.contains('is-held'), false);
  seg.querySelectorAll('button').forEach(button => assert.equal(button.disabled, false));
  assert.equal(w.segments.count, 2);
});

test('a sync limited to one root writes only inside it, and still reads the whole page', () => {
  const w = world(`
    <input id="p" type="checkbox">
    <div id="outer" data-depends-on="p">
      <div id="list"><input id="drawn"></div>
    </div>
    <div id="far" data-depends-on="p"><input id="far-child"></div>`);
  w.sync(w.el('list'));
  assert.equal(w.el('drawn').disabled, true, 'a control drawn inside a held container is held');
  assert.equal(w.el('far-child').disabled, false, 'a container outside the root is left alone');
  w.sync();
  assert.equal(w.el('far-child').disabled, true);
});

test('the radio rows and the keep-what-is-played row wait on their switches in the page markup', () => {
  const doc = parseHtml(html);
  const waits = {
    'radio-stream-quality-row': 'f-radio-streams',
    'radio-icy-metadata-row': 'f-radio-streams',
    'download-on-play-after-row': 'f-download-on-play',
  };
  Object.entries(waits).forEach(([row, parent]) => {
    assert.equal(doc.getElementById(row).getAttribute('data-depends-on'), parent, row);
  });
  assert.equal(doc.getElementById('download-on-play-after-row').getAttribute('data-stream-source'), 'YouTube', 'the source hide still composes with the hold');
  assert.equal(source.includes("classList.toggle('is-disabled', !enabled)"), false, 'no code dims these rows any more');
});
