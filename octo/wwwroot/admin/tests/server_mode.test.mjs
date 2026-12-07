// Octo vs Navidrome mode UI helpers (server-mode.js, index.html, admin.js).
//
//   node --test octo/wwwroot/admin/tests/server_mode.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const here = rel => new URL(rel, import.meta.url);
const read = rel => readFileSync(here(rel), 'utf8');
const source = read('../server-mode.js');
const indexHtml = read('../index.html');
const adminJs = read('../admin.js');

const sandbox = { window: {} };
vm.createContext(sandbox);
vm.runInContext(source, sandbox);
const M = sandbox.window.OctoServerMode;

test('normalizeMode handles case variations and defaults safely to navidrome', () => {
  assert.equal(M.normalizeMode('Octo'), 'octo');
  assert.equal(M.normalizeMode('octo'), 'octo');
  assert.equal(M.normalizeMode('Navidrome'), 'navidrome');
  assert.equal(M.normalizeMode(''), 'navidrome');
  assert.equal(M.normalizeMode(null), 'navidrome');
});

test('applyStatusMode switches Status card and Point-at-Octo callout between Navidrome and Octo mode', () => {
  const title = { textContent: 'Navidrome' };
  const foot = { textContent: 'Your music library' };
  const lead = { innerHTML: '' };
  const fine = { textContent: '' };
  const doc = {
    querySelector: sel => (sel === '.status-card[data-svc="navidrome"]' ? {
      querySelector: sub => (sub === '.status-card-title' ? title : sub === '.status-card-foot' ? foot : null),
    } : null),
    getElementById: id => ({ 'point-at-octo-lead': lead, 'point-at-octo-fine': fine }[id] || null),
  };

  M.applyStatusMode(doc, 'octo');
  assert.equal(title.textContent, 'Octo library');
  assert.equal(foot.textContent, 'Built-in OpenSubsonic server');
  assert.match(lead.innerHTML, /OpenSubsonic/);
  assert.match(fine.textContent, /Users page/);

  M.applyStatusMode(doc, 'navidrome');
  assert.equal(title.textContent, 'Navidrome');
  assert.equal(foot.textContent, 'Your music library');
  assert.match(lead.innerHTML, /rather than to Navidrome/);
});

test('applyMusicServerPane hides Navidrome connection fields and reveals built-in Octo card in Octo mode', () => {
  const subtitle = { textContent: '' };
  const navSection = { hidden: false };
  const octoCard = { hidden: true };
  const doc = {
    getElementById: id => ({
      'music-server-subtitle': subtitle,
      'navidrome-connection-section': navSection,
      'octo-mode-server-section': octoCard,
    }[id] || null),
  };

  M.applyMusicServerPane(doc, 'Octo');
  assert.equal(navSection.hidden, true);
  assert.equal(octoCard.hidden, false);
  assert.match(subtitle.textContent, /no external music server required/);

  M.applyMusicServerPane(doc, 'Navidrome');
  assert.equal(navSection.hidden, false);
  assert.equal(octoCard.hidden, true);
  assert.match(subtitle.textContent, /Navidrome server/);
});

test('setupChecklistMusicRow uses Octo library detail in Octo mode and Navidrome detail in Navidrome mode', () => {
  const pending = { state: 'pending', detail: 'Checking…' };
  assert.deepEqual({ ...M.setupChecklistMusicRow('octo', null, pending) }, pending);
  assert.deepEqual(
    { ...M.setupChecklistMusicRow('octo', { ok: true, detail: 'Serving 1,200 songs across 90 albums' }, pending) },
    { state: 'ok', detail: 'Serving 1,200 songs across 90 albums' }
  );
  assert.deepEqual(
    { ...M.setupChecklistMusicRow('navidrome', { ok: true, detail: '200 OK' }, pending) },
    { state: 'ok', detail: 'Navidrome answers.' }
  );
  assert.deepEqual(
    { ...M.setupChecklistMusicRow('octo', { ok: false, detail: 'Music folder missing' }, pending) },
    { state: 'bad', detail: 'Music folder missing' }
  );
});

test('admin HTML and admin.js wire Server.Mode segmented control and server-mode.js cleanly', () => {
  assert.match(indexHtml, /src="\/admin\/server-mode\.js"/);
  assert.match(indexHtml, /name="Server\.Mode"/);
  assert.match(indexHtml, /id="octo-mode-server-section"/);
  assert.match(indexHtml, /id="navidrome-connection-section"/);
  assert.match(adminJs, /syncServerModeSettings/);
  assert.match(adminJs, /OctoServerMode\?\.applyStatusMode/);
});
