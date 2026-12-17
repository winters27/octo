// Outside music on the Family pages: what a plan promises, the plan words beside the plan picker,
// the note beside "A heart on a song from outside the library", the Saved page under Off, the
// notice on Requests to approve, and the mode read from /me at start. Runs family.js's own
// functions on a small page.
//
//   node --test wwwroot/admin/tests/outside_music_family.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { words } from './lib/family_words.mjs';
import { parseHtml } from './lib/mini_dom.mjs';

const family = readFileSync(new URL('../../family/family.js', import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const { i18n: EN } = await words('en');

function inner(head, end = '\n  }\n') {
  const start = family.indexOf(head);
  const stop = family.indexOf(end, start + head.length);
  assert.ok(start > 0 && stop > start, `${head} is in family.js`);
  return family.slice(start, stop + end.length);
}

const SHARED = [
  inner('var PRESETS = {', '\n  };\n'),
  inner('var VIEWS_INFO = {', '\n  };\n'),
  inner('var OUTSIDE_WORDS = {', '\n  };\n'),
  inner('function outsideWords(kind) {'),
  inner('function outsideNote(kind) {'),
  inner('function presetWords(preset) {'),
  inner('function planLines(a) {'),
].join('\n');

const LISTENER = 'Saves songs from outside the library and asks for copies, up to 10 a week.';

function page(mode, fakes = {}) {
  const doc = parseHtml('<body></body>');
  const append = (node, kid) => {
    if (kid === null || kid === undefined || kid === false) return;
    if (Array.isArray(kid)) kid.forEach(each => append(node, each));
    else node.append(typeof kid === 'number' ? String(kid) : kid);
  };
  const el = (tag, props, ...kids) => {
    const node = doc.createElement(tag);
    for (const [key, value] of Object.entries(props ?? {})) {
      if (value === null || value === undefined || value === false) continue;
      if (key === 'class') node.className = value;
      else if (key.startsWith('on') && typeof value === 'function') node.addEventListener(key.slice(2), value);
      else node.setAttribute(key, value === true ? '' : String(value));
    }
    kids.forEach(kid => append(node, kid));
    return node;
  };
  const context = {
    el,
    F: { append, clear: node => { node.replaceChildren(); return node; }, toast() {}, errorOf: () => '', t: EN.t, plural: EN.plural, num: n => EN.num(Number(n) || 0) },
    session: { outsideMusic: mode, manager: true, role: 'Owner', abilities: { addToLibrary: 'SaveOnly' } },
    location: { hash: '' },
    pageHeader: (icon, title, desc) => el('header', null, el('h1', null, title), el('p', null, desc)),
    card: (title, desc, side, ...kids) => el('section', { class: 'card' }, ...kids),
    empty: (icon, text) => el('div', { class: 'fam-empty' }, el('p', null, text)),
    ...fakes,
  };
  vm.createContext(context);
  vm.runInContext(SHARED, context);
  return { context, main: doc.createElement('main'), run: code => vm.runInContext(code, context) };
}

const plan = { away: true, awayCap: 0, streamCap: 0, devicesAtOnce: 0, offlineCopies: true, downloadFiles: true, share: true, familyPlaylistsEdit: true, cleanOnly: false };
const lines = (mode, abilities) => [...page(mode).context.planLines({ ...plan, ...abilities }).querySelectorAll('li')];

test('a plan promises only what the mode lets a heart do', () => {
  const [off] = lines('Off', { addToLibrary: 'SaveOnly' });
  assert.equal(off.textContent, 'Songs found online are off on this server.');
  assert.equal(off.className, 'off');
  assert.equal(lines('StreamOnly', { addToLibrary: 'SaveOnly' })[0].textContent, 'A heart on a song from outside the library saves it to play any time.');
  for (const mode of ['StreamAndSave', undefined]) {
    assert.equal(lines(mode, { addToLibrary: 'Request', requestQuality: 'Best', autoApprove: false })[0].textContent,
      'A heart on a song from outside the library saves it, and you can ask for a copy.', String(mode));
  }
  assert.equal(lines('Off', { addToLibrary: 'SaveOnly' }).some(li => /ask for|adds it/.test(li.textContent)), false, 'nothing is promised under Off');
});

test('the plan picker adds what the mode changes, and nothing under Stream and save', () => {
  assert.equal(page('StreamAndSave').context.presetWords('Listener'), LISTENER);
  assert.equal(page(undefined).context.presetWords('Listener'), LISTENER);
  assert.equal(page('StreamOnly').context.presetWords('Listener'), `${LISTENER} While Outside music is Stream only, hearts save songs found online as links.`);
  assert.equal(page('Off').context.presetWords('Listener'), `${LISTENER} While Outside music is off, songs found online don’t show.`);
  assert.equal(page('StreamAndSave').context.presetWords('Nobody'), '');
  assert.equal(family.match(/PRESETS\[/g).length, 1, 'every plan line goes through presetWords');
  assert.equal(family.match(/presetWords\(/g).length, 5, 'both sheets, when drawn and when a plan is picked');
});

test('the member sheet notes the mode under A heart on a song from outside the library', () => {
  const stream = page('StreamOnly').context.outsideNote('editor');
  assert.equal(stream.className, 'set-held-note');
  assert.equal(stream.textContent, 'Outside music is Stream only, so hearts save songs found online as links. This choice applies again under Stream and save.');
  assert.equal(page('Off').context.outsideNote('editor').textContent, 'Outside music is off, so songs found online don’t show on this server. This choice applies again under Stream and save.');
  assert.equal(page('StreamAndSave').context.outsideNote('editor'), null);
  assert.ok(family.includes("if (f.key === 'addToLibrary') F.append(row.querySelector('.set-info'), outsideNote('editor'));"));
});

async function savedPage(mode, abilities = { addToLibrary: 'SaveOnly' }) {
  const p = page(mode, {
    api: async () => ({ ok: true, data: { songs: [{ id: 'ext-deezer-song-9', title: 'Saved one', artist: 'Artist' }], albums: [] } }),
    failed() {},
    cover: () => null,
    askSheet() {},
  });
  p.context.session.abilities = abilities;
  p.run(inner('async function viewSaved(main) {'));
  await p.context.viewSaved(p.main);
  return p.main;
}

test('under Off the Saved page lists nothing and says why; otherwise it lists as before', async () => {
  const off = await savedPage('Off');
  assert.equal(off.querySelectorAll('li').length, 0);
  assert.equal(off.querySelector('.fam-empty').textContent, 'Saved songs found online are hidden while outside music is off. They show here again once it is on.');
  assert.equal(off.querySelector('header p').textContent, 'Songs and albums you hearted from outside the library.');
  const streaming = await savedPage('StreamOnly');
  assert.equal(streaming.querySelectorAll('li').length, 1);
  assert.equal(streaming.querySelector('header p').textContent, 'Songs and albums you hearted from outside the library. They play from where Octo found them.');
  const saving = await savedPage('StreamAndSave', { addToLibrary: 'Request' });
  assert.equal(saving.querySelector('header p').textContent, 'Songs and albums you hearted from outside the library. They play from where Octo found them, and you can ask for a copy of your own.');
  assert.ok([...saving.querySelectorAll('button')].some(button => button.textContent === 'Ask for a copy'));
});

async function inbox(mode) {
  const p = page(mode, {
    api: async () => ({ ok: true, data: [] }),
    failed() {},
    requestRow() {},
    segmented: () => null,
  });
  p.run(inner('async function viewInbox(main) {'));
  await p.context.viewInbox(p.main);
  return p.main.querySelector('p.notice');
}

test("Requests to approve says why copies can't be approved while saves are off", async () => {
  const stream = await inbox('StreamOnly');
  assert.equal(stream.textContent, 'Outside music is Stream only, so copies can’t be approved now. Waiting requests stay here until it is Stream and save.');
  assert.equal(stream.getAttribute('role'), 'status');
  assert.equal((await inbox('Off')).textContent, 'Outside music is off, so copies can’t be approved now. Waiting requests stay here until it is Stream and save.');
  assert.equal(await inbox('StreamAndSave'), null);
  assert.equal(await inbox(undefined), null);
});

test('the page reads the mode from /me when it starts, and the overview keeps it fresh', async () => {
  const p = page(undefined, {
    api: async (method, path) => (path === '/session'
      ? { ok: true, status: 200, data: { familyEnabled: true, approver: false } }
      : { ok: true, status: 200, data: { abilities: { addToLibrary: 'SaveOnly' }, outsideMusic: 'StreamOnly' } }),
    route() {},
    renderSignIn() {},
  });
  p.context.session = null;
  p.run(inner('async function start() {'));
  await p.context.start();
  assert.equal(p.context.session.outsideMusic, 'StreamOnly');
  assert.equal(p.context.session.abilities.addToLibrary, 'SaveOnly');
  assert.ok(inner('async function viewOverview(main) {').includes('    session.outsideMusic = me.outsideMusic;\n'));
});

test('Requests this week says the server saves links, or that songs found online are off', () => {
  assert.equal(page('StreamOnly').context.outsideWords('requests'), 'This server saves songs found online as links, without copies.');
  assert.equal(page('Off').context.outsideWords('requests'), 'Songs found online are off on this server.');
  assert.equal(page('StreamAndSave').context.outsideWords('requests'), '');
  assert.ok(family.includes("a.addToLibrary === 'SaveOnly' ? outsideWords('requests') || F.t('family.overview.requests_save_only') : F.t('family.overview.requests_desc')"));
  assert.equal(EN.t('family.overview.requests_save_only'), 'Your plan saves songs without asking for copies.');
  assert.equal(EN.t('family.overview.requests_desc'), 'Copies you asked for.');
});

test('the words carry no em dash, and only the two modes that change something have any', () => {
  assert.equal(/—/.test(inner('var OUTSIDE_WORDS = {', '\n  };\n')), false);
  assert.deepEqual([...Object.keys(page('Off').context.OUTSIDE_WORDS)].sort(), ['Off', 'StreamOnly']);
});
