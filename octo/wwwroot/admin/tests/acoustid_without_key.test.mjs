// What the dashboard says without an AcoustID key: the "Needs an AcoustID account" labels beside
// Tag from MusicBrainz and Name files from the match follow the status's acoustIdUsable, the downloads
// card shows a line's re-check note under it, and a status draw hands the flag to the labels.
// Runs the page's blocks of admin.js against fakes.
//
//   node --test octo/wwwroot/admin/tests/acoustid_without_key.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');

function slice(text, from, to) {
  const start = text.indexOf(from);
  const end = text.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} is there`);
  return text.slice(start, end);
}

const needsBlock = slice(source, 'function renderAcoustIdNeeds(usable)', '// The downloads card: what');
const checksBlock = slice(source, 'function renderDownloadChecks(lines)', '// A button replaced between its press');
const drawBlock = slice(source, 'function drawStatus(data)', '// "Octo was updated":');

const escapeHtml = s => String(s ?? '').replace(/[&<>"']/g, c =>
  ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));

test('the two labels show while AcoustID cannot answer, and stay hidden otherwise', () => {
  const labels = [{ hidden: true }, { hidden: true }];
  const context = {
    document: { querySelectorAll: selector => (selector === '[data-needs-acoustid]' ? labels : []) },
  };
  vm.createContext(context);
  vm.runInContext(needsBlock, context);
  context.renderAcoustIdNeeds(false);
  assert.deepEqual(labels.map(label => label.hidden), [false, false]);
  context.renderAcoustIdNeeds(true);
  assert.deepEqual(labels.map(label => label.hidden), [true, true]);
  context.renderAcoustIdNeeds(false);
  context.renderAcoustIdNeeds(undefined);
  assert.deepEqual(labels.map(label => label.hidden), [true, true], 'an older server that does not say hides them');
});

test('the labels sit in the Tag from MusicBrainz and Name files from the match rows, and nowhere else', () => {
  const label = '<span class="set-opt" data-needs-acoustid hidden>Needs an AcoustID account</span></div>';
  assert.ok(html.includes(`Tag from MusicBrainz ${label}`));
  assert.ok(html.includes(`Name files from the match ${label}`));
  assert.equal(html.match(/data-needs-acoustid/g).length, 2);
});

test('the Verify downloads help says what an account adds', () => {
  assert.ok(html.includes("Without an AcoustID account, Octo still checks each download's sound against the catalog's clip of the song."));
});

test('a downloads card line shows its note under its title, and a line without one shows none', () => {
  const list = { innerHTML: '', dataset: {}, addEventListener() {} };
  const wrap = { hidden: true };
  const context = {
    document: { getElementById: id => ({ 'download-checks': wrap, 'download-checks-list': list }[id] ?? null), querySelectorAll: () => [] },
    escapeHtml,
    icon: name => `<i class="${name}"></i>`,
    pressGuard: () => true,
  };
  vm.createContext(context);
  vm.runInContext(checksBlock, context);
  const note = 'When you connect, Octo re-checks the songs it downloaded without one.';
  context.renderDownloadChecks([{ id: 'builtInKeyRefused', text: "AcoustID refused Octo's own key.", warning: true, connect: true, note }]);
  assert.ok(list.innerHTML.includes(`</div><div class="set-info-d">${note}</div></div>`), 'the note follows the title inside the same info block');
  assert.ok(list.innerHTML.includes('i-warning-circle'));
  assert.ok(list.innerHTML.includes('data-acoustid="connect"'));
  context.renderDownloadChecks([{ id: 'acoustIdHolds', text: "AcoustID isn't answering, so hearts wait for it.", warning: false }]);
  assert.ok(list.innerHTML.includes('i-info'));
  assert.ok(!list.innerHTML.includes('set-info-d'));
});

test('drawing a status read hands acoustIdUsable to the labels', () => {
  const seen = [];
  const context = {
    statusShowsFailure: true,
    lastStatus: null,
    statusCards: () => [],
    setStatusCard() {},
    renderLidarrFollows() {},
    renderDownloadChecks() {},
    renderSourceUse() {},
    syncHeartSourcePaused() {},
    renderAcoustIdKeyHelp() {},
    renderAcoustIdNeeds: usable => seen.push(usable),
    renderAcoustIdLink() {},
    setCrashesBadge() {},
    setStatusBadge() {},
    statusLastChecked: null,
    renderSetupChecklist() {},
    renderOctoAddresses() {},
    renderUpdatedLine() {},
    syncFetchedEmpty() {},
    detectFamily() {},
  };
  vm.createContext(context);
  vm.runInContext(drawBlock, context);
  context.drawStatus({ octo: { ok: true }, services: {}, downloads: [], acoustIdBuiltInKey: true, acoustIdUsable: false });
  assert.deepEqual(seen, [false]);
});
