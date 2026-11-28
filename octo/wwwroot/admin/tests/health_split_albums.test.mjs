// Runs the split albums parts of a Library health page (the fix-all button of `healthFixes`, and
// the join plans and Join button from `healthLines` to `renderHealthPreview`) over answers the
// server could send.
//
//   node --test 'octo/wwwroot/admin/tests/*.test.mjs'

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');

function slice(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} is in admin.js`);
  return source.slice(start, end);
}

const fixesBlock = slice("// What a check offers: its fix-all button", '// Who can fix a check');
const plansBlock = slice('function healthLines(', 'function renderHealthPreview(');

function load(can = {}) {
  const context = {
    healthReport: { can },
    esc: text => String(text).replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;'),
    healthPlural: (n, word) => `${n} ${word}${n === 1 ? '' : 's'}`,
  };
  vm.createContext(context);
  vm.runInContext(
    `${fixesBlock}\n${plansBlock}\nglobalThis.fixes = healthFixes; globalThis.plans = healthAlbumPlans; globalThis.joinButton = healthJoinButton;`,
    context
  );
  return context;
}

const FOLDER = 'Your library server groups albums by folder. Songs in other folders keep showing apart after this join; to join them, put the album\'s songs in one folder or give them one MusicBrainz release id with a tag editor.';

function album(key, sheetLine) {
  return { key, heading: `${key}, shown as 2 albums`, reasons: [], words: 'Moves 1 song onto it.', diff: [], sheetLine };
}

test('no Fix all button when the server gives no label', () => {
  const page = load({ joinAlbums: true });
  assert.equal(page.fixes({ check: 'splitAlbums', fixAllLabel: null }).all, null);
  assert.equal(page.fixes({ check: 'splitAlbums', fixAllLabel: 'Join 1 album' }).all, 'Join 1 album');
});

test('the Join preview shows its album\'s line under its words, a step quieter', () => {
  const page = load();
  const shown = page.plans([album('Abbey Road', FOLDER)], { keys: ['Abbey Road'] });
  const words = shown.indexOf('Moves 1 song onto it.');
  const line = shown.indexOf(`<div class="set-info-d hw-hand">${FOLDER}</div>`);
  assert.ok(words > 0 && line > words, shown);
  assert.equal(page.plans([album('Abbey Road', null)], { keys: ['Abbey Road'] }).includes('hw-hand'), false);
});

test('the Fix all preview shows the line once, above its list', () => {
  const page = load();
  const shown = page.plans([album('Abbey Road', FOLDER), album('Let It Be', FOLDER), album('Help', null)], {});
  assert.equal(shown.split(FOLDER).length - 1, 1);
  assert.ok(shown.indexOf(FOLDER) < shown.indexOf('Abbey Road'), shown);
  assert.equal(page.plans([album('Help', null)], {}).includes('hw-hand'), false);
});

test('an album in two libraries has no Join button', () => {
  const page = load();
  const can = { joinAlbums: true };
  assert.equal(page.joinButton({ key: 'Kid A', crossLibrary: true }, can, ''), '');
  assert.match(page.joinButton({ key: 'Abbey Road', crossLibrary: false }, can, ''), /data-health-join="Abbey Road">Join this album/);
  assert.equal(page.joinButton({ key: 'Abbey Road' }, { joinAlbums: false }, ''), '');
});

const itemsBlock = slice('function healthItems(', 'function healthVersionSection(');
const previewBlock = slice('function renderHealthPreview(', '// Every copy of one set by name');

test('an album in two libraries is not said to be joined onto anything', () => {
  const context = {
    healthReport: { can: { joinAlbums: true } },
    healthShown: {},
    healthPage: () => 10,
    healthMore: () => '',
    healthSong: id => ({ id, title: `Song ${id}`, albumArtist: 'Artist', year: 2000 }),
    healthPlural: (n, word) => `${n} ${word}${n === 1 ? '' : 's'}`,
    esc: text => String(text),
    ...{ healthJoinButton: () => '' },
  };
  vm.createContext(context);
  vm.runInContext(`${itemsBlock}\nglobalThis.items = healthItems;`, context);
  const parts = [{ songs: ['a', 'b'] }, { songs: ['c'] }];
  const shown = (crossLibrary) => context.items({
    check: 'splitAlbums',
    albums: [{ key: 'k', heading: 'Fragile', summary: 'Apart.', parts, join: { words: 'Moves 1 song onto Fragile.' }, crossLibrary }],
  });
  const plain = shown(false);
  assert.match(plain, /Joined onto: /);
  assert.match(plain, /Moves 1 song onto Fragile\./);
  const cross = shown(true);
  assert.doesNotMatch(cross, /Joined onto/);
  assert.doesNotMatch(cross, /Moves 1 song/);
});

test('a preview with nothing to list leaves out the empty list and the meaning it does not have', () => {
  const holder = { innerHTML: '' };
  const context = {
    healthPreviewHolder: () => holder,
    healthPreviews: { splitAlbums: { data: { title: 'Join this album', meaning: null, canFix: false, why: 'Not joined.', albums: [], steps: [] }, request: {} } },
    healthPreviewButtons: () => '<button>Cancel</button>',
    healthAlbumPlans: () => '',
    healthLines: () => '',
    esc: text => String(text),
  };
  vm.createContext(context);
  vm.runInContext(`${openBlock}\n${previewBlock}\nglobalThis.render = renderHealthPreview;`, context);
  context.render('splitAlbums');
  assert.doesNotMatch(holder.innerHTML, /health-plans/);
  assert.equal(holder.innerHTML.match(/set-info-d/g), null, holder.innerHTML);
  context.healthPreviews.splitAlbums.data.meaning = 'Joins it.';
  context.healthPreviews.splitAlbums.data.albums = [{ heading: 'A' }];
  context.healthAlbumPlans = () => '<div class="health-plan">A</div>';
  context.render('splitAlbums');
  assert.match(holder.innerHTML, /<div class="set-info-d">Joins it\.<\/div>/);
  assert.match(holder.innerHTML, /<div class="health-plans"><div class="health-plan">A<\/div><\/div>/);
});

const openBlock = slice('// Opens or closes a check\'s preview holder', 'async function openHealthPreview(');

test('the by-hand row is hidden while its card\'s preview is open and shown again when it closes', () => {
  const hand = { hidden: false };
  const holder = { hidden: true, innerHTML: '', parentElement: { querySelector: selector => (selector === '.health-hand-row' ? hand : null) } };
  const context = { healthPreviews: { splitAlbums: {} }, healthPreviewHolder: () => holder };
  vm.createContext(context);
  vm.runInContext(`${openBlock}\nglobalThis.open = setHealthPreviewOpen; globalThis.close = closeHealthPreview;`, context);
  context.open(holder, true);
  assert.equal(holder.hidden, false);
  assert.equal(hand.hidden, true, 'hidden under an open preview');
  holder.innerHTML = 'a preview';
  context.close('splitAlbums');
  assert.equal(holder.hidden, true);
  assert.equal(hand.hidden, false, 'back when the preview is cancelled');
  assert.equal(holder.innerHTML, '');
  assert.equal(context.healthPreviews.splitAlbums, undefined);
  // A card with no by-hand row (nothing fixable to say it by hand) opens and closes as before.
  const bare = { hidden: true, innerHTML: '', parentElement: { querySelector: () => null } };
  context.open(bare, true);
  assert.equal(bare.hidden, false);
});

test('a preview that was open is still open, and the by-hand row still hidden, after the card is redrawn', () => {
  // A redraw rebuilds the card: the holder closed, the by-hand row showing, and the open
  // preview drawn into the holder again.
  const hand = { hidden: false };
  const holder = { hidden: true, innerHTML: '', parentElement: { querySelector: selector => (selector === '.health-hand-row' ? hand : null) } };
  const context = {
    healthPreviewHolder: () => holder,
    healthPreviews: { splitAlbums: { data: { title: 'Join this album', meaning: 'Joins it.', albums: [], steps: [] }, request: {} } },
    healthPreviewButtons: () => '<button>Cancel</button>',
    healthAlbumPlans: () => '',
    healthLines: () => '',
    esc: text => String(text),
  };
  vm.createContext(context);
  vm.runInContext(`${openBlock}\n${previewBlock}\nglobalThis.render = renderHealthPreview; globalThis.close = closeHealthPreview;`, context);
  context.render('splitAlbums');
  assert.equal(holder.hidden, false, 'the preview is shown');
  assert.match(holder.innerHTML, /Joins it\./);
  assert.equal(hand.hidden, true, 'and the by-hand row is out of the way');
  context.close('splitAlbums');
  assert.equal(hand.hidden, false);
});

const duplicatesBlock = slice('// One set of copies:', 'async function runHealthPreview(');

function duplicatesPreview() {
  const holder = { hidden: true, innerHTML: '', parentElement: null, querySelector: () => null };
  const set = {
    key: 'k', heading: 'Song', why: 'Same recording.', line: 'x', note: null, skipped: false,
    kept: null,
    diff: {
      copies: [{ kept: true, quality: 'FLAC' }, { kept: false, quality: 'MP3' }],
      rows: [{ label: 'Year', values: ['2000', null], after: '2000', changes: false }],
    },
    fills: [{ tag: 'year', words: 'Year 2000' }],
    differs: [{ label: 'Genre', tag: 'genre', values: [{ value: 'Rock' }, { value: 'Pop' }] }],
  };
  const context = {
    healthPreviewHolder: () => holder,
    healthPreviews: { duplicates: { data: { title: 'Fix', meaning: 'Keeps one.', canFix: true, go: 'Move 1 song', steps: [{}], sets: [set] }, request: {} } },
    healthPreviewButtons: () => '<div class="form-actions health-preview-actions"><button>Cancel</button><button data-health-go>Move</button></div>',
    healthLines: lines => lines.join(''),
    healthStaysAndGoes: () => '',
    icon: () => '',
    esc: text => String(text),
  };
  vm.createContext(context);
  vm.runInContext(`${openBlock}\n${previewBlock}\n${duplicatesBlock}\nglobalThis.render = renderHealthPreview; globalThis.fade = updateHealthPlansFade;`, context);
  context.render('duplicates');
  return { holder, context };
}

test('the choices a duplicates preview carries sit outside the scrolling plan list, above the buttons', () => {
  const { holder } = duplicatesPreview();
  const html = holder.innerHTML;
  // The plan list is the div opened at health-plans, closed where its own divs balance.
  const open = html.indexOf('<div class="health-plans">');
  let depth = 0;
  let close = -1;
  for (const tag of html.slice(open).matchAll(/<div\b|<\/div>/g)) {
    depth += tag[0] === '</div>' ? -1 : 1;
    if (depth === 0) { close = open + tag.index + tag[0].length; break; }
  }
  const plans = html.slice(open, close);
  assert.ok(open >= 0 && close > open, html);
  assert.match(plans, /health-diff/, 'the tag table scrolls with the plans');
  assert.doesNotMatch(plans, /Fill in from the other copies/);
  assert.doesNotMatch(plans, /data-health-fill-tag/);
  assert.doesNotMatch(plans, /Where the copies disagree/);
  const choices = html.indexOf('<div class="health-choices">');
  assert.ok(choices >= close, 'the choices come after the plan list');
  assert.ok(html.indexOf('Fill in from the other copies') > choices);
  assert.ok(html.indexOf('Where the copies disagree') > choices);
  assert.ok(html.indexOf('health-preview-actions') > html.indexOf('Where the copies disagree'), 'the choices come before Cancel and Move');
});

test('a plan list fades at the edge with more to see, by where it is scrolled, and not at all when it fits', () => {
  const { context } = duplicatesPreview();
  const classes = new Set();
  const plans = {
    scrollHeight: 900, clientHeight: 560, scrollTop: 0,
    classList: { toggle: (name, on) => (on ? classes.add(name) : classes.delete(name)) },
  };
  context.fade(plans);
  assert.deepEqual([...classes].sort(), ['fade-bottom']);
  plans.scrollTop = 100;
  context.fade(plans);
  assert.deepEqual([...classes].sort(), ['fade-bottom', 'fade-top']);
  plans.scrollTop = 340;
  context.fade(plans);
  assert.deepEqual([...classes].sort(), ['fade-top']);
  plans.scrollHeight = 500; plans.scrollTop = 0;
  context.fade(plans);
  assert.deepEqual([...classes], [], 'everything fits');
});
