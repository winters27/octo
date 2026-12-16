// Notifications page (card 1-h): Send test in the card's bar, the dotted answers, the events order and the Family rows.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const adminJs = fs.readFileSync(path.join(here, '..', 'admin.js'), 'utf8').replace(/\r\n/g, '\n');
const indexHtml = fs.readFileSync(path.join(here, '..', 'index.html'), 'utf8').replace(/\r\n/g, '\n');
const fixture = name => JSON.parse(fs.readFileSync(path.join(here, 'fixtures', 'contract', name), 'utf8'));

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
  hidden: false, value: '', textContent: '', innerHTML: '', className: '', dataset: {}, disabled: false, open: false, listeners: {},
  addEventListener(type, fn) { this.listeners[type] = fn; },
}, props);
const reply = (status, body) => ({ ok: status < 400, status, json: async () => body, clone() { return this; } });
const plain = value => JSON.parse(JSON.stringify(value));

// A page with the Errors, Folds, Family and Notifications blocks of admin.js, and fakes for the rest.
function world({ unsaved = false, values = {}, settings = {} } = {}) {
  const els = {
    'notify-transports-form': el({ classList: { contains: name => name === 'unsaved' && unsaved } }),
    'f-ntfy-url': el({ value: values.url ?? '' }),
    'f-ntfy-token': el({ value: values.token ?? '' }),
    'f-discord-webhook': el({ value: values.discord ?? '' }),
    'notify-test-row': el({ hidden: true }),
    'notify-test-result': el(),
    'ntfy-sign-in-fold': el(),
  };
  const alertRows = [el({ hidden: true })];
  const calls = { api: [], status: [], saved: 0, clean: 0 };
  const ctx = vm.createContext({
    console: { warn() {}, log() {} },
    document: {
      getElementById: id => els[id] ?? null,
      querySelectorAll: selector => (selector === '[data-family-alert]' ? alertRows : []),
      addEventListener() {},
    },
    currentSettings: settings,
    esc: s => String(s ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c])),
    saveStatus: (form, message, kind) => calls.status.push([message, kind]),
    saveForm: () => { calls.saved += 1; },
    markClean: () => { calls.clean += 1; },
    familyEl: () => null,
  });
  vm.runInContext(block('Errors'), ctx);
  vm.runInContext(block('Folds'), ctx);
  vm.runInContext(block('Family'), ctx);
  vm.runInContext(block('Notifications'), ctx);
  ctx.answer = null;
  ctx.api = async (url, options) => {
    calls.api.push({ url, options });
    if (ctx.answer instanceof Error) throw ctx.answer;
    return ctx.answer;
  };
  return { ctx, els, calls, alertRows };
}

const states = html => [...html.matchAll(/status-dot (\w+)"/g)].map(match => match[1]);

test('the header has no Send test and no result box, and the Where messages go card has its own form id and test row', () => {
  const page = pane('notifications');
  assert.doesNotMatch(page, /btn-test-notification|test-notification-result/);
  assert.match(page, /<form data-section="notifications-transports" class="set-card" id="notify-transports-form">/);
  assert.match(page, /<div class="set-row stack" id="notify-test-row" hidden>\s*<div class="dot-lines" id="notify-test-result" role="status" aria-live="polite"><\/div>/);
  assert.match(page, /Pick a hard-to-guess topic name \(anyone who knows it can read the messages\), subscribe to it in the <a href="https:\/\/ntfy\.sh\/" target="_blank" rel="noopener">ntfy app<\/a>, and paste the same URL here\./);
  const fold = page.slice(page.indexOf('<details class="set-more" id="ntfy-sign-in-fold">'), page.indexOf('</details>', page.indexOf('id="ntfy-sign-in-fold"')));
  assert.match(fold, /<summary>ntfy server with sign-in<\/summary>/);
  assert.match(fold, /id="f-ntfy-token" name="Notifications\.NtfyToken"/);
  assert.match(fold, /Only for an ntfy server that needs a sign-in\. Sent as an access token\./);
  assert.doesNotMatch(page, /set-opt/);
});

test('the save bar of the Where messages go card has Send test, and no other form does', () => {
  const start = adminJs.indexOf('function ensureSaveBar(form) {');
  const source = adminJs.slice(start, adminJs.indexOf('\n}\n', start) + 3);
  const run = id => {
    let added = null;
    const ctx = vm.createContext({
      currentSettings: {},
      icon: () => '',
      document: { createElement: () => ({ querySelector: () => ({ addEventListener() {}, focus() {} }), set innerHTML(v) { added = v; } }) },
      revertForm() {},
    });
    vm.runInContext(source, ctx);
    ctx.ensureSaveBar({ id, querySelector: () => null, appendChild() {} });
    return added;
  };
  assert.match(run('notify-transports-form'), /id="notify-send-test"[^]*<span>Send test<\/span>/);
  assert.doesNotMatch(run('notify-events-form'), /notify-send-test/);
  assert.doesNotMatch(run('lidarr-connection-form'), /notify-send-test/);
});

test('Send test posts what is typed, a blank pair and the placeholder included, and never saves', async () => {
  const typed = world({ unsaved: true, values: { url: 'https://ntfy.sh/octo-9f3', token: '••••••••', discord: '' } });
  typed.ctx.answer = reply(200, fixture('test-notification.json'));
  const button = el();
  await typed.ctx.sendNotificationTest(button);
  assert.equal(typed.calls.api[0].url, '/api/admin/test-notification');
  assert.equal(typed.calls.api[0].options.method, 'POST');
  assert.deepEqual(JSON.parse(typed.calls.api[0].options.body), { ntfyUrl: 'https://ntfy.sh/octo-9f3', ntfyToken: '••••••••', discordWebhookUrl: '' });
  assert.equal(button.disabled, false);
  assert.equal(typed.calls.saved, 0);
  assert.equal(typed.calls.clean, 0);
  const blank = world();
  blank.ctx.answer = reply(200, { words: 'Add an ntfy topic or a Discord webhook first.', results: [] });
  await blank.ctx.sendNotificationTest(el());
  assert.deepEqual(JSON.parse(blank.calls.api[0].options.body), { ntfyUrl: '', ntfyToken: '', discordWebhookUrl: '' });
  assert.match(blank.els['notify-test-result'].innerHTML, /Add an ntfy topic or a Discord webhook first\./);
  assert.equal(blank.els['notify-test-row'].hidden, false);
});

test('the answer draws its top line and one dotted line per place, from the fixture', async () => {
  const answer = fixture('test-notification.json');
  const page = world();
  page.ctx.answer = reply(200, answer);
  await page.ctx.sendNotificationTest(el());
  const html = page.els['notify-test-result'].innerHTML;
  assert.deepEqual(states(html), answer.results.map(item => (item.ok ? 'ok' : item.configured === false ? 'off' : 'bad')));
  answer.results.forEach(item => assert.ok(html.includes(page.ctx.esc(item.words)), item.words));
  assert.equal(page.els['notify-test-row'].hidden, false);
  const failing = world();
  failing.ctx.answer = reply(200, { words: null, results: [{ sink: 'ntfy', configured: true, ok: false, detail: 'refused', words: 'ntfy has no such topic. Check the address.' }] });
  await failing.ctx.sendNotificationTest(el());
  assert.deepEqual(states(failing.els['notify-test-result'].innerHTML), ['bad']);
});

test('"This tested what you typed. Save to keep it." shows only for an unsaved card with a pass', async () => {
  const line = 'This tested what you typed. Save to keep it.';
  const run = async (unsaved, ok) => {
    const page = world({ unsaved });
    page.ctx.answer = reply(200, { words: null, results: [{ sink: 'ntfy', configured: true, ok, detail: '', words: 'ntfy: x' }] });
    await page.ctx.sendNotificationTest(el());
    return page.els['notify-test-result'].innerHTML.includes(line);
  };
  assert.equal(await run(true, true), true);
  assert.equal(await run(true, false), false);
  assert.equal(await run(false, true), false);
});

test('a refusal shows the server\'s words in the bar and clears the answer; silence and engine text use the fixed ones', async () => {
  const run = async answer => {
    const page = world();
    page.els['notify-test-result'].innerHTML = '<div>old</div>';
    page.ctx.answer = answer;
    await page.ctx.sendNotificationTest(el());
    return { status: page.calls.status.at(-1), html: page.els['notify-test-result'].innerHTML, hidden: page.els['notify-test-row'].hidden };
  };
  const refused = await run(reply(400, { error: 'Retype the whole ntfy access token.' }));
  assert.deepEqual(refused.status, ['Retype the whole ntfy access token.', 'error']);
  assert.equal(refused.html, '');
  assert.equal(refused.hidden, true);
  const engine = await run(reply(500, { error: 'HTTP 500' }));
  assert.deepEqual(engine.status, ["Couldn't send the test. Try again in a moment.", 'error']);
  const gone = new Error('Failed to fetch');
  gone.noAnswer = true;
  assert.equal((await run(gone)).status[0], "Octo didn't answer. If it's restarting, wait a moment and try again.");
});

test('the events are in order, and the rarer ones sit in the More events fold', () => {
  const page = pane('notifications');
  const events = page.slice(page.indexOf('<form data-section="notifications-events"'));
  const ids = [...events.matchAll(/id="(f-notify-[a-z-]+)"/g)].map(match => match[1]);
  assert.deepEqual(ids, ['f-notify-failed', 'f-notify-completed', 'f-notify-album', 'f-notify-family-requests', 'f-notify-family-devices', 'f-notify-family-left', 'f-notify-started', 'f-notify-fallback', 'f-notify-mornye-check']);
  const foldAt = events.indexOf('<details class="set-more" id="notify-more-events">');
  assert.match(events.slice(foldAt), /<summary>More events<\/summary>/);
  const inFold = [...events.slice(foldAt).matchAll(/id="(f-notify-[a-z-]+)"/g)].map(match => match[1]);
  assert.deepEqual(inFold, ['f-notify-started', 'f-notify-fallback', 'f-notify-mornye-check']);
  assert.match(events, /Every download source failed, so nothing was saved\./);
  assert.match(events, /One message per album: the songs fetched and how many are FLAC\./);
  assert.match(events, /A song someone played had no FLAC copy, so it played from YouTube\./);
  assert.match(events, /Only while Songs you don't own play from is A FLAC download, on Streams &amp; hearts\./);
  assert.match(events, /Mornye paused its downloads until you pass its check\. One message, not one per song\./);
  assert.match(events, /It links to the Mornye page when Octo's outside address is set on Music server\./);
  assert.doesNotMatch(events.replace(/<[^>]*>/g, ' '), /On by default|Lossless fallback|lossless/i);
  assert.match(events, /<div class="set-group" data-spot="family-alerts" data-family-alert hidden>\s*<div class="set-group-label">Family<\/div>/);
  assert.match(events, /name="Notifications\.NotifyFamilyRequests"/);
  assert.match(events, /name="Notifications\.NotifyFamilyDevices"/);
  assert.match(events, /name="Notifications\.NotifyFamilyLeft"/);
  assert.match(events, /When a member leaves the family from their app or the Family page\./);
  assert.match(events, /Members get their own messages on topics they choose\./);
  assert.doesNotMatch(events.slice(events.indexOf('data-family-alert')), /id="f-notify-family-[a-z]+"[^>]*disabled/);
});

test('the Family rows follow Family on a reload and in the session, and keep their switches usable', () => {
  const off = world({ settings: { Family: { Enabled: false } } });
  off.ctx.syncNotificationsPage();
  assert.equal(off.alertRows[0].hidden, true);
  const absent = world({ settings: {} });
  absent.ctx.syncNotificationsPage();
  assert.equal(absent.alertRows[0].hidden, true);
  const on = world({ settings: { Family: { Enabled: true } } });
  on.ctx.syncNotificationsPage();
  assert.equal(on.alertRows[0].hidden, false);
  absent.ctx.setFamilyEnabled(true);
  assert.equal(absent.alertRows[0].hidden, false);
  assert.deepEqual(plain(absent.ctx.currentSettings.Family), { Enabled: true });
  absent.ctx.setFamilyEnabled(false);
  assert.equal(absent.alertRows[0].hidden, true);
});

test('the ntfy sign-in fold opens when a token is saved, and stays as the person left it', () => {
  const run = ({ token, toggled = false }) => {
    const page = world({ settings: { Notifications: { NtfyToken: token } } });
    page.els['ntfy-sign-in-fold'].dataset = toggled ? { userToggled: 'true' } : {};
    page.ctx.syncNotificationsPage();
    return page.els['ntfy-sign-in-fold'].open;
  };
  assert.equal(run({ token: '' }), false);
  assert.equal(run({ token: '••••••••' }), true);
  assert.equal(run({ token: '••••••••', toggled: true }), false);
});

test('loadSettings runs the page sync after the Mornye row', () => {
  const load = adminJs.slice(adminJs.indexOf('async function loadSettings() {'));
  assert.match(load.slice(0, load.indexOf('\n}\n')), /\n  syncMornyeNotifyRow\(\);\n  syncNotificationsPage\(\);\n  updateStreamSettings\(\);/);
});
