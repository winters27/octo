// Disclosure wording in the dashboard, and the fold helpers of admin.js's Folds block.
//
// The lint reads index.html and admin.js and reports:
//   1. a `set-opt` element whose text is not a range ("1 to 10") or a unit ("seconds");
//   2. "Optional." or "Optional," in visible text or a string literal;
//   3. `set-opt">optional` or `>optional<`;
//   4. a `details.set-more` or `details.set-fold` whose summary is empty or only "More",
//      "Advanced", "Options" or "Settings";
//   5. `class="imp-settings"` or `class="radio-advanced"`, the two folds the shared fold replaces.
//
// A line the lint finds that a page has not been rebuilt past yet is listed in PENDING by file and
// whole trimmed line, with how many hits it holds. The list only shrinks: the card that rewrites a
// line deletes its entry.
//
// The behavior tests run the Folds block of admin.js against a small fake of the page. A fold
// change reaches `toggle` listeners from a queued task, as in a browser, so the fake queues it too.
//
//   node --test octo/wwwroot/admin/tests/disclosures.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { atLeast, pendingCheck, stringLiterals, stripComments, visibleText } from './lib/source_text.mjs';

const here = rel => new URL(rel, import.meta.url);
const read = rel => readFileSync(here(rel), 'utf8');
const indexHtml = read('../index.html');
const adminJs = read('../admin.js');
const adminCss = read('../admin.css');

const RANGE = /^\d[\d,.]* to \d[\d,.]*$/;
const UNITS = new Set([
  'songs', 'seconds', 'minutes', 'hours', 'days', 'weeks', 'months', 'gb', 'mb', 'bytes', 'plays',
  'percent', '%', 'lufs', 'kbps', 'artists', 'mixes', 'songs an hour', 'songs a week', 'a day',
  'per check', 'per artist', 'two-letter codes', 'year mixes', 'country mixes',
]);
const BARE_SUMMARIES = new Set(['', 'more', 'advanced', 'options', 'settings']);

const lineAt = (text, index) => text.slice(0, index).split('\n').length;
const classTokens = attributes => (/\bclass="([^"]*)"/.exec(attributes)?.[1] ?? '').split(/\s+/).filter(Boolean);
const plain = html => html.replace(/<[^>]*>/g, ' ').replace(/\s+/g, ' ').trim();

// Every `class` attribute value with its token list, for counting what the floors count.
const classElements = (html, token) => [...html.matchAll(/<([a-z][\w-]*)\b([^>]*)>/g)].filter(match => classTokens(match[2]).includes(token));

const literalsOf = new Map();
const scriptLiterals = source => {
  if (!literalsOf.has(source)) literalsOf.set(source, stringLiterals(stripComments(source)));
  return literalsOf.get(source);
};

// The pieces of text that hold markup: the whole page, or each string literal of a script.
function markupPieces(file, source) {
  if (file.endsWith('.html')) return [{ text: source, startLine: 1 }];
  return scriptLiterals(source).map(literal => ({ text: literal.raw, startLine: literal.line }));
}

// Every disclosure hit of one file: { file, lineText, rule }.
function lintHits(file, source) {
  const lines = source.split('\n');
  const hits = [];
  const hit = (line, rule) => hits.push({ file, lineText: lines[line - 1].trim(), rule });

  if (file.endsWith('.html')) {
    for (const match of source.matchAll(/<([a-z][\w-]*)\b([^>]*)>([^<]*)<\/\1>/g)) {
      if (!classTokens(match[2]).includes('set-opt')) continue;
      const text = match[3].replace(/\s+/g, ' ').trim();
      if (RANGE.test(text) || UNITS.has(text.toLowerCase())) continue;
      hit(lineAt(source, match.index), 1);
    }
    for (const item of visibleText(source)) if (/\bOptional[.,]/.test(item.text)) hit(item.line, 2);
  } else {
    for (const literal of scriptLiterals(source)) if (/\bOptional[.,]/.test(literal.text)) hit(literal.line, 2);
  }

  for (const piece of markupPieces(file, source)) {
    const at = index => piece.startLine + lineAt(piece.text, index) - 1;
    for (const match of piece.text.matchAll(/set-opt">optional|>optional</g)) hit(at(match.index), 3);
    for (const match of piece.text.matchAll(/<details\b([^>]*)>\s*<summary\b[^>]*>([\s\S]*?)<\/summary>/g)) {
      const tokens = classTokens(match[1]);
      if (!tokens.includes('set-more') && !tokens.includes('set-fold')) continue;
      if (BARE_SUMMARIES.has(plain(match[2]).toLowerCase())) hit(at(match.index), 4);
    }
    for (const match of piece.text.matchAll(/<[a-z][\w-]*\b([^>]*)>/g)) {
      if (classTokens(match[1]).some(token => token === 'imp-settings' || token === 'radio-advanced')) hit(at(match.index), 5);
    }
  }
  return hits;
}

// The hits as ready-to-paste PENDING lines, for the failure message.
function asEntries(hits) {
  const counts = new Map();
  for (const { file, lineText } of hits) counts.set(JSON.stringify([file, lineText]), (counts.get(JSON.stringify([file, lineText])) ?? 0) + 1);
  return [...counts].map(([key, count]) => {
    const [file, line] = JSON.parse(key);
    return `  { file: '${file}', line: ${JSON.stringify(line)}, count: ${count} },`;
  }).join('\n');
}

// Lines of index.html and admin.js the lint finds that their pages have not been rebuilt past.
const PENDING = [
  { file: 'index.html', line: "<div class=\"set-info-t\">Download path <span class=\"set-opt\">fallback</span></div>", count: 1 },
  { file: 'index.html', line: "<label class=\"set-info-t\" for=\"f-prefetch-folder\">Folder <span class=\"set-opt\">optional</span></label>", count: 2 },
  { file: 'index.html', line: "<div class=\"set-info-t\">Admin sign-in <span class=\"set-opt\">optional</span></div>", count: 2 },
  { file: 'index.html', line: "<div class=\"set-info-t\">Shared secret <span class=\"set-opt\">for scrobbling</span></div>", count: 1 },
  { file: 'index.html', line: "<div class=\"set-info-t\"><svg class=\"icon brand\" aria-hidden=\"true\"><use href=\"#b-ntfy\"/></svg>ntfy access token <span class=\"set-opt\">optional</span></div>", count: 2 },
  { file: 'index.html', line: "<div class=\"set-info-t\">Preferred countries <span class=\"set-opt\">optional</span></div>", count: 2 },
  { file: 'index.html', line: "<div class=\"set-info-t\">Per-listener tokens <span class=\"set-opt\">optional</span></div>", count: 2 },
  { file: 'index.html', line: "<div class=\"set-info\"><div class=\"set-info-t\">Name <span class=\"set-opt\">{0} is the genre, decade, year, country or artist</span></div><div class=\"set-info-d\">A picture named after a mix in the <code>covers</code> folder beside <code>settings.json</code> replaces its cover.</div></div>", count: 1 },
  { file: 'index.html', line: "<div class=\"set-info-t\">slskd's page <span class=\"set-opt\">optional</span></div>", count: 2 },
  { file: 'index.html', line: "<div class=\"set-info-t\" id=\"lyrics-source-order-label\">Sources <span class=\"set-opt\">in order</span></div>", count: 1 },
  { file: 'index.html', line: "<label class=\"set-info-t\" for=\"f-lidarr-webhook\">Webhook password <span class=\"set-opt\">optional</span></label>", count: 2 },
  { file: 'index.html', line: "<label class=\"set-info-t\" for=\"f-spotiflac-services\">Extensions to try <span class=\"set-opt\">optional</span></label>", count: 2 },
  { file: 'index.html', line: "<label class=\"set-info-t\" for=\"f-spotiflac-folder\">Music folder in Mornye <span class=\"set-opt\">optional</span></label>", count: 2 },
  { file: 'index.html', line: "<div class=\"status-card-foot\">Optional, songs Soulseek does not have</div>", count: 1 },
  { file: 'index.html', line: "<div class=\"status-card-foot\">Optional, whole albums</div>", count: 1 },
  { file: 'index.html', line: "<div class=\"status-card-foot\">Optional, discovery and radio</div>", count: 1 },
  { file: 'index.html', line: "<details class=\"radio-advanced\">", count: 2 },
  { file: 'index.html', line: "<details class=\"set-section imp-settings\" id=\"imp-settings\">", count: 1 },
  { file: 'admin.js', line: "const MORNYE_OFF_PROBE = { ok: true, configured: false, warning: false, detail: 'Off. Optional.' };", count: 1 },
  { file: 'admin.js', line: "? { state: 'optional', detail: 'Optional. A Last.fm key adds songs you do not own to search, and radio.' }", count: 1 },
  { file: 'admin.js', line: ": { state: 'optional', detail: 'Optional. The only way to hear that a heart failed.' }) : pending),", count: 1 },
];

test('the dashboard pages hold no disclosure wording that is not listed as pending', () => {
  const hits = [...lintHits('index.html', indexHtml), ...lintHits('admin.js', adminJs)];
  const found = pendingCheck(hits.map(({ file, lineText }) => ({ file, lineText })), PENDING);
  assert.deepEqual(found ?? [], [], `the hits are\n${asEntries(hits)}`);
});

test('the lint sees every set-opt element, every set-more fold and the scripts', () => {
  const everyOpt = classElements(indexHtml, 'set-opt');
  const holdingOnlyText = [...indexHtml.matchAll(/<([a-z][\w-]*)\b([^>]*)>([^<]*)<\/\1>/g)].filter(match => classTokens(match[2]).includes('set-opt'));
  atLeast('set-opt elements', everyOpt, 27);
  assert.equal(holdingOnlyText.length, everyOpt.length, 'every set-opt element holds only text, so rule 1 reads all of them');
  atLeast('details.set-more', classElements(indexHtml, 'set-more').filter(match => match[1] === 'details'), 7);
  atLeast('string literals in admin.js', scriptLiterals(adminJs), 3000);
});

test('the seeded bad page reports exactly its four hits', () => {
  const page = read('./fixtures/lint/disclosures-bad.html');
  const hits = lintHits('disclosures-bad.html', page);
  assert.deepEqual(hits.map(({ rule, lineText }) => [rule, lineText]), [
    [1, '<span class="set-opt">optional</span>'],
    [2, '<p>Optional. Adds a thing.</p>'],
    [3, '<span class="set-opt">optional</span>'],
    [4, '<details class="set-more"><summary>More</summary>'],
  ].sort((a, b) => a[0] - b[0]));
});

test('a range or a unit in a set-opt element is not a hit, and a bare fold title is', () => {
  const clean = '<div><span class="set-opt">1 to 10</span><span class="set-opt">songs an hour</span><span class="set-opt">GB</span></div>\n<details class="set-more"><summary>More options</summary></details>';
  assert.deepEqual(lintHits('x.html', clean), []);
  const bare = ['More', 'Advanced', 'Options', 'Settings', ''].map(word => `<details class="set-fold"><summary>${word}</summary></details>`).join('\n');
  assert.equal(lintHits('x.html', bare).filter(found => found.rule === 4).length, 5);
});

// ---- the Folds block ---------------------------------------------------------------------------

function sliceBetween(source, from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} and ${to} are in admin.js, in that order`);
  return source.slice(start, end + to.length);
}

const foldsBlock = sliceBetween(adminJs, '// ── Folds', '// ── end Folds');

// A page of nested folds and spots. Every change to a fold's `open` queues a `toggle` task, run by
// flush(); the animation frame the code asks for runs in frames().
function foldWorld({ healthReport = null } = {}) {
  const tasks = [];
  const frameCallbacks = [];
  const log = [];
  const listeners = [];
  const spots = new Map();
  const document = {
    addEventListener: (type, handler, capture) => listeners.push({ type, handler, capture }),
    querySelector: selector => spots.get(/^\[data-spot="([^"]+)"\]$/.exec(selector)?.[1]) ?? null,
  };
  const fire = target => listeners.filter(entry => entry.type === 'toggle').forEach(entry => entry.handler({ target }));

  function node(tag, name, parent, attributes = {}) {
    const element = {
      tagName: tag.toUpperCase(), name, parentElement: parent, dataset: {},
      matches: selector => (selector === 'details' ? element.tagName === 'DETAILS'
        : selector === 'section[data-pane="health"]' ? element.tagName === 'SECTION' && attributes['data-pane'] === 'health' : false),
      closest(selector) {
        for (let at = element; at; at = at.parentElement) if (at.matches(selector)) return at;
        return null;
      },
      querySelector: () => element.focusTarget ?? null,
      scrollIntoView: () => log.push(`scroll ${name}`),
    };
    return element;
  }
  function fold(name, { parent = null, open = false, userToggled = false } = {}) {
    const element = node('details', name, parent);
    let isOpen = open;
    if (userToggled) element.dataset.userToggled = '1';
    Object.defineProperty(element, 'open', {
      get: () => isOpen,
      set: value => {
        if (Boolean(value) === isOpen) return;
        isOpen = Boolean(value);
        log.push(`${isOpen ? 'open' : 'close'} ${name}`);
        tasks.push(() => fire(element));
      },
    });
    return element;
  }
  function asSpot(element) {
    element.focusTarget = { focus: () => log.push(`focus ${element.name}`) };
    spots.set(element.name, element);
    return element;
  }
  const spot = (id, { parent = null } = {}) => asSpot(node('div', id, parent));
  const section = attributes => node('section', attributes['data-pane'], null, attributes);

  const context = {
    document, healthReport,
    window: { matchMedia: () => ({ matches: false }) },
    requestAnimationFrame: callback => frameCallbacks.push(callback),
  };
  vm.createContext(context);
  vm.runInContext(foldsBlock, context);
  return {
    context, log, listeners, fold, spot, asSpot, section,
    flush: () => { while (tasks.length) tasks.shift()(); },
    frames: () => { while (frameCallbacks.length) frameCallbacks.shift()(); },
    // The person clicks the fold's summary: the change is theirs, and reaches the page as a toggle.
    person(element) { element.open = !element.open; },
    pending: () => vm.runInContext('healthPendingSpot', context),
  };
}

test('one capture listener on the document reports toggles', () => {
  const world = foldWorld();
  const toggles = world.listeners.filter(entry => entry.type === 'toggle');
  assert.equal(toggles.length, 1);
  assert.equal(toggles[0].capture, true);
});

test('openFoldOnce opens a closed fold when asked, never closes, and never reopens after a person', () => {
  const world = foldWorld();
  const closed = world.fold('closed');
  world.context.openFoldOnce(closed, false);
  assert.equal(closed.open, false, 'not asked to open');
  world.context.openFoldOnce(closed, true);
  assert.equal(closed.open, true);
  world.flush();
  assert.ok(!('userToggled' in closed.dataset), "the code's own open is not a person's toggle");

  const open = world.fold('open', { open: true });
  world.context.openFoldOnce(open, false);
  assert.equal(open.open, true, 'a false condition never closes a fold');

  const theirs = world.fold('theirs', { open: true });
  world.person(theirs);
  world.flush();
  assert.equal(theirs.open, false);
  assert.equal(theirs.dataset.userToggled, '1', 'a person closing a fold marks it');
  world.context.openFoldOnce(theirs, true);
  assert.equal(theirs.open, false, 'a fold a person closed stays closed for openFoldOnce');
});

test('closeFoldOnce closes a code-opened fold and leaves a person-toggled one alone', () => {
  const world = foldWorld();
  const opened = world.fold('opened');
  world.context.openFoldOnce(opened, true);
  world.flush();
  world.context.closeFoldOnce(opened);
  world.flush();
  assert.equal(opened.open, false);
  assert.ok(!('userToggled' in opened.dataset), "the code's own close is not a person's toggle");

  const theirs = world.fold('theirs');
  world.person(theirs);
  world.flush();
  assert.equal(theirs.open, true);
  world.context.closeFoldOnce(theirs);
  assert.equal(theirs.open, true, 'a fold a person opened is not closed by code');

  const shut = world.fold('shut');
  world.context.closeFoldOnce(shut);
  assert.deepEqual(world.log.filter(line => line.endsWith('shut')), [], 'a closed fold is not touched');
});

test('showSpot opens every closed fold around the spot before it focuses, and the opens are not a person\'s', () => {
  const world = foldWorld();
  const outer = world.fold('outer');
  const inner = world.fold('inner', { parent: outer });
  const middle = world.fold('already', { parent: inner, open: true });
  world.spot('row', { parent: middle });
  world.context.showSpot('row');
  assert.deepEqual(world.log, ['open inner', 'open outer'], 'both closed folds open at once, the open one is left');
  world.frames();
  assert.deepEqual(world.log.slice(2), ['scroll row', 'focus row'], 'the frame scrolls and focuses after the folds are open');
  world.flush();
  assert.ok(!('userToggled' in outer.dataset) && !('userToggled' in inner.dataset), 'the queued toggles were consumed as code opens');
  world.person(inner);
  world.flush();
  assert.equal(inner.dataset.userToggled, '1', 'the next toggle is a person\'s');
});

test('showSpot opens a fold the person closed, leaves its mark as it was, and openFoldOnce still skips it', () => {
  const world = foldWorld();
  const mine = world.fold('mine', { userToggled: true });
  world.spot('row', { parent: mine });
  world.context.showSpot('row');
  assert.equal(mine.open, true);
  world.flush();
  assert.equal(mine.dataset.userToggled, '1');
  world.person(mine);
  world.flush();
  assert.equal(mine.open, false);
  world.context.openFoldOnce(mine, true);
  assert.equal(mine.open, false, 'a later automatic open still does nothing');
});

test('showSpot opens a fold that is itself the spot, and does nothing for an unknown spot', () => {
  const world = foldWorld();
  const itself = world.fold('itself');
  world.asSpot(itself);
  world.context.showSpot('nothing-here');
  assert.deepEqual(world.log, [], 'an unknown spot touches nothing');
  world.context.showSpot('itself');
  assert.equal(itself.open, true, 'a spot that is a closed fold opens');
});

test('showSpot inside the health pane with no report sets healthPendingSpot, and only then', () => {
  const none = foldWorld({ healthReport: null });
  assert.equal(none.pending(), null, 'nothing is pending before any link');
  none.spot('recently-removed', { parent: none.section({ 'data-pane': 'health' }) });
  none.context.showSpot('recently-removed');
  assert.equal(none.pending(), 'recently-removed');

  const drawn = foldWorld({ healthReport: { checks: [] } });
  drawn.spot('tag-check', { parent: drawn.section({ 'data-pane': 'health' }) });
  drawn.context.showSpot('tag-check');
  assert.equal(drawn.pending(), null, 'a report on screen needs no pending spot');

  const elsewhere = foldWorld({ healthReport: null });
  elsewhere.spot('public-address', { parent: elsewhere.section({ 'data-pane': 'status' }) });
  elsewhere.context.showSpot('public-address');
  assert.equal(elsewhere.pending(), null, 'a spot outside the health pane is never pending');
});

test('the setup checklist fold follows the helpers, so its first code open is not taken for a person\'s', () => {
  assert.match(adminJs, /if \(missing\.length > 0\) openFoldOnce\(wrap, true\);\s*else closeFoldOnce\(wrap\);/);
});

test('the fold styles are in admin.css', () => {
  assert.match(adminCss, /\.set-fold > summary \{/);
  assert.match(adminCss, /\.set-fold-t \{/);
  assert.match(adminCss, /\.set-fold-d \{/);
  assert.match(adminCss, /\.set-card details\.set-more > \.set-row\.sub:not\(\[hidden\]\)/);
});
