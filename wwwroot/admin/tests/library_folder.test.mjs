// Library folder page (card 1-f): the three status lines, "Save songs in", "More options" and the layout words.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';

import { parseHtml } from './lib/mini_dom.mjs';

const here = path.dirname(fileURLToPath(import.meta.url));
const adminJs = fs.readFileSync(path.join(here, '..', 'admin.js'), 'utf8').replace(/\r\n/g, '\n');
const indexHtml = fs.readFileSync(path.join(here, '..', 'index.html'), 'utf8').replace(/\r\n/g, '\n');

function block(name) {
  const start = adminJs.indexOf(`// ── ${name}\n`);
  const end = adminJs.indexOf(`// ── end ${name}`);
  assert.ok(start >= 0 && end > start, `the ${name} block exists`);
  return adminJs.slice(start, end);
}

function pane(name) {
  const at = indexHtml.indexOf(`<section data-pane="${name}"`);
  assert.ok(at >= 0, `pane ${name}`);
  const next = indexHtml.indexOf('<section data-pane=', at + 10);
  return indexHtml.slice(at, next < 0 ? undefined : next);
}

const el = (props = {}) => Object.assign({
  hidden: false, value: '', textContent: '', innerHTML: '', className: '', dataset: {}, disabled: false, open: false, checked: false, listeners: {},
  addEventListener(type, fn) { this.listeners[type] = fn; },
  dispatchEvent(event) { this.events = [...(this.events || []), event.type]; },
}, props);

// A page with the Errors, Folds and Library folder blocks of admin.js and fakes for the rest.
function world(elements = {}) {
  const els = new Map(Object.entries(elements));
  const ctx = vm.createContext({
    console: { warn() {}, log() {} },
    document: { getElementById: id => els.get(id) ?? null, addEventListener() {} },
    Event: class { constructor(type) { this.type = type; } },
    esc: s => String(s ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c])),
  });
  vm.runInContext(block('Errors'), ctx);
  vm.runInContext(block('Folds'), ctx);
  vm.runInContext(block('Library folder'), ctx);
  return { ctx, els };
}

const reply = (status, body) => ({ ok: status < 400, status, json: async () => body, clone() { return this; } });
const states = html => [...html.matchAll(/status-dot (\w+)"/g)].map(match => match[1]);

test('the Library page: dotted status, "Save songs in", the held folder row and "More options"', () => {
  const page = pane('library');
  assert.match(page, /<p class="set-desc">Where new songs are saved\.<\/p>/);
  assert.match(page, /<div class="set-info-t">Where songs go<\/div>/);
  assert.match(page, /<div class="dot-lines" id="library-status" aria-live="polite"><\/div>/);
  const picker = page.slice(page.indexOf('id="library-pick-row"'), page.indexOf('id="f-library-path"'));
  assert.doesNotMatch(picker, /set-info-more/);
  assert.match(page, /<div class="seg" data-seg-for="f-save-songs-in">/);
  assert.match(page, /<option value="navidrome">Navidrome's folder<\/option>\s*<option value="chosen">A folder I choose<\/option>/);
  assert.doesNotMatch(page.slice(page.indexOf('id="f-save-songs-in"'), page.indexOf('</select>', page.indexOf('id="f-save-songs-in"'))), /name=/);
  assert.match(page, /<input type="checkbox" id="f-autodetect-path" name="Subsonic\.AutoDetectDownloadPath" hidden \/>/);
  assert.match(page, /<div class="set-row stack" id="library-folder-row" data-depends-on="f-save-songs-in" data-depends-when="chosen" data-depends-hide>/);
  assert.match(page, /id="f-download-path" name="Library\.DownloadPath" data-restart="true" data-restart-label="Download folder"/);
  assert.match(page, /A folder inside Octo\. <code>\/music<\/code> to begin with\./);
  assert.doesNotMatch(page.slice(0, page.indexOf('id="file-layout-form"')), /set-opt|fallback/);
  const fold = page.slice(page.indexOf('<details class="set-more" id="library-more-options">'), page.indexOf('</details>', page.indexOf('id="library-more-options"')));
  assert.match(fold, /<summary>More options<\/summary>/);
  assert.match(fold, /Download locally first/);
  assert.match(fold, /id="f-local-staging" name="Subsonic\.UseLocalStaging"/);
  assert.match(fold, /Songs finish downloading here, then move\./);
});

test('File layout no longer holds the staging switch and says "song"', () => {
  const page = pane('library');
  const layout = page.slice(page.indexOf('id="file-layout-form"'));
  assert.doesNotMatch(layout, /f-local-staging|Use local staging/);
  assert.match(layout, /then its song format\./);
  assert.doesNotMatch(layout, /then its track format/);
});

test('the segments and the hidden checkbox follow each other', () => {
  const control = el({ value: 'navidrome' });
  const follow = el({ checked: false });
  const { ctx } = world({ 'f-save-songs-in': control, 'f-autodetect-path': follow });
  ctx.syncSaveSongsInControl();
  assert.equal(control.value, 'chosen');
  follow.checked = true;
  ctx.syncSaveSongsInControl();
  assert.equal(control.value, 'navidrome');
  control.listeners.change({ target: { value: 'chosen' } });
  assert.equal(follow.checked, false);
  assert.deepEqual(follow.events, ['input']);
  control.listeners.change({ target: { value: 'navidrome' } });
  assert.equal(follow.checked, true);
});

test('Undo and the settings load both put the segment back from the checkbox', () => {
  const revert = adminJs.slice(adminJs.indexOf('function revertForm(form) {'));
  assert.match(revert.slice(0, revert.indexOf('\n}\n')), /\n  syncPlaybackSourceControl\(\);\n  syncSaveSongsInControl\(\);\n  updateStreamSettings\(\);/);
  const load = adminJs.slice(adminJs.indexOf('async function loadSettings() {'));
  assert.match(load.slice(0, load.indexOf('\n}\n')), /\n  syncPlaybackSourceControl\(\);\n  syncSaveSongsInControl\(\);\n  syncLibraryOptionsFold\(\);\n  syncMornyeNotifyRow\(\);/);
  assert.match(adminJs, /if \(\['subsonic', 'library'\]\.includes\(form\.dataset\.section\)\) refreshLibraryStatus\(\);/);
});

test('"More options" opens by itself only while local staging is on, and stays as the person left it', () => {
  const run = ({ on, toggled = false }) => {
    const fold = el({ dataset: toggled ? { userToggled: 'true' } : {} });
    const { ctx } = world({ 'library-more-options': fold, 'f-local-staging': el({ checked: on }) });
    ctx.syncLibraryOptionsFold();
    return fold.open;
  };
  assert.equal(run({ on: false }), false);
  assert.equal(run({ on: true }), true);
  assert.equal(run({ on: true, toggled: true }), false);
});

test('the status lines: Navidrome\'s folder, where songs are saved, and admin access', () => {
  const { ctx } = world();
  const all = ctx.libraryStatusLines({ navidromeReports: '/music', visibleToOcto: true, autoDetect: true, effectiveDownloadPath: '/music', writable: true, rescanAuthenticated: true });
  assert.deepEqual(states(all), ['ok', 'ok']);
  assert.match(all, /Navidrome keeps your music in <code>\/music<\/code>\. Octo can see it\./);
  assert.match(all, /New songs are saved to <code>\/music<\/code>\./);
  assert.doesNotMatch(all, /admin account/);

  const bad = ctx.libraryStatusLines({ navidromeReports: '/data/music', visibleToOcto: false, autoDetect: true, effectiveDownloadPath: '/music', writable: false, rescanAuthenticated: false });
  assert.deepEqual(states(bad), ['bad', 'bad', 'warn']);
  assert.match(bad, /Navidrome keeps your music in <code>\/data\/music<\/code>\. Octo can't see it\./);
  assert.match(bad, /class="set-info-more" id="library-unseen-more">In Docker, give Octo's container the same folder at the same path\. Or choose A folder I choose below\./);
  assert.match(bad, /Octo can't write to <code>\/music<\/code>\./);
  assert.match(bad, /Navidrome may not notice new songs until Octo has an admin account\. <button type="button" class="link-button" data-open-tab="subsonic\/navidrome-admin">Add one on Music server<\/button>/);

  const waiting = ctx.libraryStatusLines({ navidromeReports: '', autoDetect: true, effectiveDownloadPath: '/music', writable: true, rescanAuthenticated: true });
  assert.deepEqual(states(waiting), ['pending', 'ok']);
  assert.match(waiting, /Waiting for Navidrome to say where its music is\./);

  const chosen = ctx.libraryStatusLines({ navidromeReports: '', autoDetect: false, effectiveDownloadPath: '/music', writable: true, rescanAuthenticated: true });
  assert.deepEqual(states(chosen), ['ok']);
});

test('the status lines in Octo mode: where the music is, and nothing about Navidrome', () => {
  const { ctx } = world();
  const base = { serverMode: 'octo', navidromeReports: null, autoDetect: true, effectiveDownloadPath: '/music', visibleToOcto: true, writable: true, rescanAuthenticated: true };
  const well = ctx.libraryStatusLines(base);
  assert.deepEqual(states(well), ['ok', 'ok']);
  assert.match(well, /Octo plays the music in <code>\/music<\/code>\./);
  const locked = ctx.libraryStatusLines({ ...base, writable: false });
  assert.deepEqual(states(locked), ['ok', 'bad']);
  assert.match(locked, /Octo can't write to <code>\/music<\/code>, so new songs can't be saved\./);
  const gone = ctx.libraryStatusLines({ ...base, visibleToOcto: false, writable: false });
  assert.deepEqual(states(gone), ['bad']);
  assert.match(gone, /Octo can't find your music folder, <code>\/music<\/code>\./);
  for (const html of [well, locked, gone]) assert.doesNotMatch(html, /Navidrome/);
});

test('in Octo mode nothing shown on the Library page names Navidrome, and every field stays in its form', () => {
  const doc = parseHtml(`<body>${pane('library')}</section></body>`);
  const box = { window: {} };
  vm.createContext(box);
  vm.runInContext(fs.readFileSync(path.join(here, '..', 'server-mode.js'), 'utf8'), box);
  const fields = () => [...doc.querySelectorAll('[name]')].map(field => field.getAttribute('name'));
  const before = fields();
  const shown = el => {
    if (el.hidden && el.id !== 'library-status-row') return '';
    if (el.hasAttribute('data-manage-hidden')) return '';
    return [...el.childNodes].map(node => (node.nodeType === 3 ? node.data : shown(node))).join(' ');
  };
  const words = () => shown(doc.querySelector('section')).replace(/Available once Octo serves[^.]*\.[^.]*\./, '');

  assert.match(words(), /Navidrome keeps serving your music/);
  box.window.OctoServerMode.applyManagePanes(doc, 'octo');
  assert.doesNotMatch(words(), /Navidrome|Keep Octo's own index/);
  assert.match(words(), /Octo plays the songs in it and saves new ones there/);
  assert.deepEqual(fields(), before, 'a save still sends every stored value');
  const row = doc.getElementById('library-folder-row');
  assert.equal(row.getAttribute('data-depends-when'), 'chosen|navidrome', 'the folder can be changed whatever was chosen in Navidrome mode');

  box.window.OctoServerMode.applyManagePanes(doc, 'navidrome');
  assert.match(words(), /Navidrome keeps serving your music/);
  assert.equal(row.getAttribute('data-depends-when'), 'chosen');
});

test('a path with markup is shown as text', () => {
  const { ctx } = world();
  const html = ctx.libraryStatusLines({ navidromeReports: '<b>x</b>', visibleToOcto: true, effectiveDownloadPath: '/a&b', writable: true, rescanAuthenticated: true });
  assert.doesNotMatch(html, /<b>x/);
  assert.match(html, /&lt;b&gt;x&lt;\/b&gt;/);
  assert.match(html, /\/a&amp;b/);
});

test('refreshLibraryStatus draws the lines, builds the hints and shows the row', async () => {
  const start = adminJs.indexOf('async function refreshLibraryStatus() {');
  const source = adminJs.slice(start, adminJs.indexOf('\nready.then(refreshLibraryStatus);', start));
  const row = el({ hidden: true });
  const out = el();
  const calls = [];
  const { ctx } = world({ 'library-status-row': row, 'library-status': out });
  ctx.buildHints = () => calls.push('hints');
  ctx.renderSetupChecklist = () => {};
  ctx.renderNavidromeAdminLine = () => calls.push('admin line');
  ctx.markCleanIfWasClean = () => {};
  vm.runInContext('let effectiveLibraryPath = ""; let lastLibraryStatus = null;', ctx);
  vm.runInContext(source, ctx);
  ctx.api = async () => reply(200, { navidromeReports: '/music', visibleToOcto: true, effectiveDownloadPath: '/music', writable: true, rescanAuthenticated: false, libraries: [] });
  await ctx.refreshLibraryStatus();
  assert.equal(row.hidden, false);
  assert.deepEqual(states(out.innerHTML), ['ok', 'ok', 'warn']);
  assert.deepEqual(calls, ['admin line', 'hints']);
});

test('the layout fallbacks name songs, and the example read stays silent through failure()', () => {
  const start = adminJs.indexOf('const layoutFieldWords = {');
  const words = vm.runInNewContext(`(${adminJs.slice(start + 'const layoutFieldWords = '.length, adminJs.indexOf('\n};', start) + 2)})`);
  assert.equal(words.FolderTemplateSingles.fallback, 'singles are filed like songs on an album');
  assert.equal(words.FolderTemplateCompilations.fallback, 'songs on a compilation are filed like songs on an album');
  Object.values(words).forEach(entry => assert.doesNotMatch(entry.fallback, /track/i));
  const preview = adminJs.slice(adminJs.indexOf('async function loadLayoutPreview('), adminJs.indexOf('async function loadLayoutPreview(') + 1800);
  assert.match(preview, /if \(!response\.ok\) throw await failure\(response, ''\);/);
  assert.doesNotMatch(preview, /HTTP \$\{/);
});

test('the folder browser shows one plain sentence when the list fails', async () => {
  const start = adminJs.indexOf('async function openBrowse(path) {');
  const source = adminJs.slice(start, adminJs.indexOf('\n}\n', start) + 3);
  const run = async answer => {
    const result = el();
    const { ctx } = world({ 'browse-result': result, 'f-download-path': el() });
    ctx.browseFetch = async () => { if (answer instanceof Error) throw answer; return answer; };
    ctx.renderBrowse = () => { result.textContent = 'listed'; };
    vm.runInContext(source, ctx);
    await ctx.openBrowse('/music');
    return result.textContent;
  };
  assert.equal(await run(reply(200, {})), 'listed');
  assert.equal(await run(reply(500, { error: 'Octo cannot open that folder.' })), 'Octo cannot open that folder.');
  assert.equal(await run(reply(500, { error: 'HTTP 500' })), "Couldn't list the folders. Try again in a moment.");
  const gone = new Error('Failed to fetch');
  gone.noAnswer = true;
  assert.equal(await run(gone), "Octo didn't answer. If it's restarting, wait a moment and try again.");
  assert.equal(await run(new Error('boom')), "Couldn't list the folders. Try again in a moment.");
});
