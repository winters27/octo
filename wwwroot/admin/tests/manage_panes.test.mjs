// The admin's manage panes in Octo mode (server-mode.js, index.html):
//   node --test octo/wwwroot/admin/tests/manage_panes.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const here = rel => new URL(rel, import.meta.url);
const read = rel => readFileSync(here(rel), 'utf8');
const source = read('../server-mode.js');
const indexHtml = read('../index.html');

const sandbox = { window: {} };
vm.createContext(sandbox);
vm.runInContext(source, sandbox);
const M = sandbox.window.OctoServerMode;

// Values made in the vm carry its own prototypes; a JSON round trip makes them plain here.
const plain = value => JSON.parse(JSON.stringify(value));

const KEPT_IDS = ['lossy-results', 'lossy-cancel', 'lossy-clear', 'lossy-status', 'health-fetched-form', 'sp-caps-list', 'sp-cap-form'];
const ROUTES = ['#/attention', '#/attention/better-copy', '#/trash', '#/smart/new'];

function makeEl(id) {
  const attrs = new Map();
  const el = {
    id,
    hidden: false,
    parentNode: null,
    children: [],
    setAttribute(name, value) { attrs.set(name, String(value)); },
    removeAttribute(name) { attrs.delete(name); },
    hasAttribute(name) { return attrs.has(name); },
    getAttribute(name) { return attrs.has(name) ? attrs.get(name) : null; },
    appendChild(child) {
      if (child.parentNode) child.parentNode.children = child.parentNode.children.filter(c => c !== child);
      child.parentNode = el;
      el.children.push(child);
      return child;
    },
  };
  return el;
}

function makeDoc() {
  const paneIds = Object.values(M.MANAGE_PANES).flatMap(pane => [...pane.hide, ...pane.show]);
  const ids = new Set([...paneIds, ...KEPT_IDS, 'sp-caps-home', 'users-caps-slot', 'sp-caps-section']);
  const map = new Map([...ids].map(id => [id, makeEl(id)]));
  map.get('sp-caps-home').appendChild(map.get('sp-caps-section'));
  for (const pane of Object.values(M.MANAGE_PANES)) {
    for (const id of pane.show) map.get(id).hidden = true;
  }
  const links = [];
  return {
    map,
    links,
    getElementById: id => map.get(id) || null,
    querySelectorAll: selector => (selector === '[data-manage-open]' ? links : []),
  };
}

test('Octo mode hides the per-item lists, shows the player cards and moves the caps to Users', () => {
  const doc = makeDoc();
  M.applyManagePanes(doc, 'Octo');
  for (const pane of Object.values(M.MANAGE_PANES)) {
    for (const id of pane.hide) assert.equal(doc.map.get(id).hasAttribute('data-manage-hidden'), true, id);
    for (const id of pane.show) assert.equal(doc.map.get(id).hidden, false, id);
  }
  assert.equal(doc.map.get('sp-caps-section').parentNode, doc.map.get('users-caps-slot'));
  for (const id of KEPT_IDS) {
    assert.equal(doc.map.get(id).hasAttribute('data-manage-hidden'), false, `${id} stays`);
  }
});

test('the job list, its buttons, the lookup and the caps are never in a hide list', () => {
  const hidden = Object.values(M.MANAGE_PANES).flatMap(pane => [...pane.hide]);
  for (const id of KEPT_IDS) assert.equal(hidden.includes(id), false, id);
});

test('Navidrome mode puts every part back and the caps home', () => {
  const doc = makeDoc();
  M.applyManagePanes(doc, 'Octo');
  M.applyManagePanes(doc, 'Navidrome');
  for (const pane of Object.values(M.MANAGE_PANES)) {
    for (const id of pane.hide) assert.equal(doc.map.get(id).hasAttribute('data-manage-hidden'), false, id);
    for (const id of pane.show) assert.equal(doc.map.get(id).hidden, true, id);
  }
  assert.equal(doc.map.get('sp-caps-section').parentNode, doc.map.get('sp-caps-home'));
  M.applyManagePanes(doc, null);
  assert.equal(doc.map.get('sp-caps-section').parentNode, doc.map.get('sp-caps-home'), 'no mode is Navidrome');
});

test('the helpers take any document without throwing', () => {
  assert.doesNotThrow(() => M.applyManagePanes(null, 'Octo'));
  assert.doesNotThrow(() => M.applyManagePanes({}, 'Octo'));
  assert.doesNotThrow(() => M.applyManagePanes({ getElementById: () => null }, 'Octo'));
  assert.doesNotThrow(() => M.applyManagePanes({ getElementById: () => ({}) }, 'Octo'));
  assert.doesNotThrow(() => M.applyManageLinks(null, '/player/'));
  assert.doesNotThrow(() => M.applyManageLinks({}, '/player/'));
  assert.doesNotThrow(() => M.applyManageLinks({ querySelectorAll: () => [{}] }, '/player/'));
});

test('which sections hide, and where activity cards go', () => {
  assert.equal(M.manageHides('Octo', 'health'), true);
  assert.equal(M.manageHides('octo', 'trash'), true);
  assert.equal(M.manageHides('Octo', 'tidy'), false);
  assert.equal(M.manageHides('Octo', '__proto__'), false);
  assert.equal(M.manageHides('Navidrome', 'health'), false);
  assert.equal(M.manageHides(null, 'lossy'), false);
  assert.equal(M.activityPlayerRoute('Octo', 'health'), '#/attention');
  assert.equal(M.activityPlayerRoute('Octo', 'lossy'), '#/attention/better-copy');
  assert.equal(M.activityPlayerRoute('Octo', 'tags'), null);
  assert.equal(M.activityPlayerRoute('Navidrome', 'health'), null);
  assert.equal(M.activityPlayerRoute('Octo', undefined), null);
});

test('player links name the player address and one of its routes', () => {
  assert.equal(M.managePlayerHref('/player/', '#/trash'), '/player/#/trash');
  assert.equal(
    M.managePlayerHref('http://192.168.1.5:5275/player/', '#/attention/better-copy'),
    'http://192.168.1.5:5275/player/#/attention/better-copy',
  );
  assert.equal(M.managePlayerHref('https://music.example.com/player', '#/smart/new'), 'https://music.example.com/player/#/smart/new');
  assert.equal(M.managePlayerHref('', '#/attention'), '/player/#/attention');
  assert.equal(M.managePlayerHref(null, 'javascript:alert(1)'), '/player/#/');
  assert.equal(M.managePlayerHref('/player/#/old', '#/trash'), '/player/#/trash');

  const link = route => {
    const attrs = new Map([['data-manage-open', route]]);
    return { attrs, getAttribute: name => attrs.get(name) ?? null, setAttribute: (name, value) => attrs.set(name, value) };
  };
  const doc = makeDoc();
  doc.links.push(link('#/trash'), link('#/'));
  M.applyManageLinks(doc, 'http://192.168.1.5:5275/player/');
  assert.deepEqual(plain(doc.links.map(l => l.attrs.get('href'))), [
    'http://192.168.1.5:5275/player/#/trash',
    'http://192.168.1.5:5275/player/#/',
  ]);
});

test('index.html carries every id once, the cards start hidden and the links name their routes', () => {
  const ids = [
    ...Object.values(M.MANAGE_PANES).flatMap(pane => [...pane.hide, ...pane.show]),
    'sp-caps-section', 'sp-caps-home', 'users-caps-slot', 'sp-kept-note', 'health-keep-rated-form',
    'library-actions-warn-trash',
  ];
  for (const id of ids) {
    const count = indexHtml.split(`id="${id}"`).length - 1;
    assert.equal(count, 1, `${id} appears once`);
  }
  for (const pane of Object.values(M.MANAGE_PANES)) {
    for (const id of pane.show) {
      assert.match(indexHtml, new RegExp(`id="${id}"[^>]*\\shidden[\\s>]`), `${id} starts hidden`);
    }
  }
  for (const route of ROUTES) {
    assert.ok(indexHtml.includes(`data-manage-open="${route}" href="/player/${route}"`), route);
  }
  assert.match(indexHtml, /name="LibraryActions\.KeepRatedCopies"/);
  assert.match(indexHtml, /<a href="\/player\/" data-manage-open="#\/">Open the web player<\/a>/);
  assert.ok(indexHtml.indexOf('src="/admin/server-mode.js"') < indexHtml.indexOf('src="/admin/admin.js"'));
});
