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
  assert.match(indexHtml, /id="nav-music-server-icon"/);
  assert.match(adminJs, /syncServerModeSettings/);
  assert.match(adminJs, /OctoServerMode\?\.applyStatusMode/);
  assert.match(adminJs, /applyStatusMode\(document,\s*data\.startupMode \|\| data\.serverMode\)/);
  assert.match(adminJs, /item\.id === 'octo-scan'/);
  assert.match(adminJs, /syncStatusScanPolling/);
  assert.match(adminJs, /if \(!currentSettings\.Server\) currentSettings\.Server = \{\};/);
});

test('applyStatusMode swaps Status card mark, sidebar Music server icon, and Music server page header icon between Octo octopus and Navidrome', () => {
  const adminCss = read('../admin.css');
  const mark = { innerHTML: '<svg class="icon brand" aria-hidden="true"><use href="#b-navidrome"/></svg>' };
  const title = { textContent: 'Navidrome' };
  const foot = { textContent: 'Your music library' };
  const navIcon = { innerHTML: '<svg class="icon brand" aria-hidden="true"><use href="#b-navidrome"/></svg>' };
  const pageIcon = { innerHTML: '<svg class="icon brand" aria-hidden="true"><use href="#b-navidrome"/></svg>' };
  const lead = { innerHTML: '' };
  const fine = { textContent: '' };
  const doc = {
    querySelector: sel => {
      if (sel === '.status-card[data-svc="navidrome"]') {
        return {
          querySelector: sub => (
            sub === '.status-card-mark'
              ? mark
              : sub === '.status-card-title'
                ? title
                : sub === '.status-card-foot'
                  ? foot
                  : null
          ),
        };
      }
      if (sel === '.sidebar-nav-item[data-tab="subsonic"]') {
        return {
          querySelector: sub => (sub === '.sidebar-nav-icon' ? navIcon : null),
        };
      }
      if (sel === 'section[data-pane="subsonic"] .page-header .page-icon') {
        return pageIcon;
      }
      return null;
    },
    getElementById: id => ({
      'nav-music-server-icon': navIcon,
      'point-at-octo-lead': lead,
      'point-at-octo-fine': fine,
    }[id] || null),
  };

  M.applyStatusMode(doc, 'octo');
  assert.match(mark.innerHTML, /src="\/Assets\/octo_logo\.png"/);
  assert.match(mark.innerHTML, /class="icon brand octo-mode-icon"/);
  assert.match(navIcon.innerHTML, /src="\/Assets\/octo_logo\.png"/);
  assert.match(navIcon.innerHTML, /class="icon brand octo-mode-icon"/);
  assert.match(pageIcon.innerHTML, /src="\/Assets\/octo_logo\.png"/);
  assert.match(pageIcon.innerHTML, /class="icon brand octo-mode-icon"/);
  assert.equal(title.textContent, 'Octo library');

  M.applyStatusMode(doc, 'navidrome');
  assert.match(mark.innerHTML, /href="#b-navidrome"/);
  assert.doesNotMatch(mark.innerHTML, /octo_logo\.png/);
  assert.match(navIcon.innerHTML, /href="#b-navidrome"/);
  assert.doesNotMatch(navIcon.innerHTML, /octo_logo\.png/);
  assert.match(pageIcon.innerHTML, /href="#b-navidrome"/);
  assert.doesNotMatch(pageIcon.innerHTML, /octo_logo\.png/);
  assert.equal(title.textContent, 'Navidrome');

  assert.match(adminCss, /\.octo-mode-icon\s*\{[^}]*width:\s*18px;[^}]*height:\s*18px;/);
  assert.match(adminCss, /\.sidebar-nav-icon\s+\.octo-mode-icon\s*\{[^}]*width:\s*22px;[^}]*height:\s*22px;/);
  assert.match(adminCss, /\.page-icon\s+\.octo-mode-icon\s*\{[^}]*width:\s*22px;[^}]*height:\s*22px;/);
  assert.match(adminCss, /\.status-card-mark\s+\.octo-mode-icon\s*\{[^}]*width:\s*20px;[^}]*height:\s*20px;/);
  assert.match(adminCss, /:not\(\.sidebar-nav-icon\)/);

  const fnStart = adminJs.indexOf('function decoratePageHeaders()');
  const fnEnd = adminJs.indexOf('function buildHints()', fnStart);
  const decorateSrc = adminJs.slice(fnStart, fnEnd);
  assert.match(decorateSrc, /item\.querySelector\('svg\.icon, img\.icon'\)/);
  assert.match(decorateSrc, /item\.querySelector\('span:not\(\.sidebar-nav-badge\):not\(\.nav-flag\):not\(\.sidebar-nav-icon\)'\)/);
});
