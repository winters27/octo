// Family page (card 1-g): the entry, the page's sections, Turn off through the dashboard's dialog, and the Family state.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const adminJs = fs.readFileSync(path.join(here, '..', 'admin.js'), 'utf8').replace(/\r\n/g, '\n');
const indexHtml = fs.readFileSync(path.join(here, '..', 'index.html'), 'utf8').replace(/\r\n/g, '\n');
const familyJs = fs.readFileSync(path.join(here, '..', '..', 'family', 'family.js'), 'utf8').replace(/\r\n/g, '\n');

function block(name) {
  const start = adminJs.indexOf(`// ── ${name}\n`);
  const end = adminJs.indexOf(`// ── end ${name}`);
  assert.ok(start >= 0 && end > start, `the ${name} block exists`);
  return adminJs.slice(start, end);
}

// A page tree small enough to read: every element keeps its tag, attributes, children and listeners.
class Node {
  constructor(tag) { this.tag = tag; this.attrs = {}; this.children = []; this.className = ''; this.listeners = {}; this.hidden = false; this.value = ''; }
  setAttribute(key, value) { this.attrs[key] = value; if (key === 'hidden') this.hidden = true; if (key === 'value') this.value = value; }
  append(...kids) { this.children.push(...kids); }
  replaceChildren(...kids) { this.children = kids; }
  addEventListener(type, fn) { this.listeners[type] = fn; }
  focus() {}
  get textContent() { return this.children.map(kid => (typeof kid === 'string' ? kid : kid.textContent)).join(''); }
  set textContent(text) { this.children = [String(text)]; }
}
function walk(node, visit) {
  if (typeof node === 'string') return;
  visit(node);
  node.children.forEach(kid => walk(kid, visit));
}
function find(root, test) {
  const found = [];
  walk(root, node => { if (test(node)) found.push(node); });
  return found;
}
const buttons = (root, label) => find(root, node => node.tag === 'button' && node.textContent === label);
const classed = (root, name) => find(root, node => node.className.split(' ').includes(name));
const reply = (status, body) => ({ ok: status < 400, status, json: async () => body, clone() { return this; } });

const sample = (extra = {}) => ({
  enabled: true,
  members: [
    { displayName: 'Ann', username: 'ann', role: 'Member', suspended: false, joined: true, devices: 2 },
    { displayName: 'Bo', username: 'bo', role: 'Kid', suspended: true, joined: false, devices: 0 },
  ],
  devices: 2,
  pendingRequests: 1,
  liveStreams: 0,
  owner: 'Brandon',
  links: 'Link',
  membersPlace: { mode: 'NextToMusic', path: '/music/.octo-family', linkMode: 'Copy', message: 'Mount both folders on one drive.' },
  publicUrl: '',
  suggestedPublicUrl: 'https://music.example.com',
  familyPage: '/family/',
  membersPath: '/members',
  ...extra,
});

function world({ settings = {}, answers = {}, confirmAnswer = true } = {}) {
  const sections = new Node('div');
  const alertRows = [new Node('div'), new Node('div')];
  const els = { 'family-sections': sections };
  const calls = { api: [], confirm: [], status: 0, fetch: 0 };
  const ctx = vm.createContext({
    console: { warn() {}, log() {} },
    document: {
      getElementById: id => els[id] ?? null,
      createElement: tag => new Node(tag),
      querySelectorAll: selector => (selector === '[data-family-alert]' ? alertRows : []),
      addEventListener() {},
    },
    window: { open: () => null },
    currentSettings: settings,
    askConfirm: async (...args) => { calls.confirm.push(args); return confirmAnswer; },
    refreshStatus: () => { calls.status += 1; },
  });
  vm.runInContext(block('Errors'), ctx);
  vm.runInContext(block('Family'), ctx);
  ctx.api = async (url, options) => {
    calls.api.push({ url, options });
    const answer = answers[`${options?.method || 'GET'} ${url}`];
    const next = typeof answer === 'function' ? answer() : answer;
    if (next instanceof Error) throw next;
    return next;
  };
  return { ctx, els, calls, sections, alertRows };
}

test('the Family entry and page are in the page, with the old card gone and the two alert switches still here', () => {
  assert.match(indexHtml, /<button class="sidebar-nav-item" data-tab="family" id="family-nav">/);
  assert.match(indexHtml, /<section data-pane="family" id="family-pane">/);
  assert.match(indexHtml, /<div id="family-sections" aria-live="polite">/);
  assert.doesNotMatch(indexHtml, /id="family-card"/);
  assert.match(indexHtml, /<div class="info-card" id="family-notices" hidden>/);
  assert.match(indexHtml, /id="f-family-notify-requests"/);
  assert.match(indexHtml, /id="f-family-notify-devices"/);
});

test('the entry hides on a 404 and nowhere else; a 401 or no answer asks again', async () => {
  const run = async answers => {
    const nav = new Node('button');
    const pane = new Node('section');
    const ctx = vm.createContext({ console: { warn() {} }, document: { getElementById: id => ({ 'family-nav': nav, 'family-pane': pane })[id] } });
    let asked = 0;
    ctx.fetch = async () => {
      const next = answers[Math.min(asked, answers.length - 1)];
      asked += 1;
      if (next instanceof Error) throw next;
      return { status: next, ok: next < 400 };
    };
    vm.runInContext(block('Family'), ctx);
    const first = await ctx.detectFamily();
    const second = await ctx.detectFamily();
    return { first, second, asked, nav, pane };
  };
  const missing = await run([404]);
  assert.equal(missing.first, 404);
  assert.equal(missing.nav.hidden, true);
  assert.equal(missing.pane.hidden, true);
  assert.equal(missing.asked, 1);
  const refused = await run([403]);
  assert.equal(refused.first, 403);
  assert.equal(refused.nav.hidden, false);
  assert.equal(refused.asked, 1);
  const signedOut = await run([401, 200]);
  assert.equal(signedOut.nav.hidden, false);
  assert.equal(signedOut.asked, 2);
  const silent = await run([new Error('offline'), 200]);
  assert.equal(silent.first, 0);
  assert.equal(silent.nav.hidden, false);
  assert.equal(silent.asked, 2);
});

test('Family on: head, four numbers, owner, members\' music, members, outside address and alerts', async () => {
  const { ctx, sections } = world({ settings: {}, answers: { 'GET /api/admin/family': reply(200, sample()) } });
  await ctx.loadFamily();
  const text = sections.textContent;
  assert.match(text, /Family is on/);
  assert.deepEqual(classed(sections, 'family-stat-l').map(node => node.textContent), ['Members', 'Devices', 'Requests waiting', 'Playing now']);
  assert.deepEqual(classed(sections, 'family-stat-n').map(node => node.textContent), ['2', '2', '1', '0']);
  assert.match(text, /Owner: Brandon\./);
  assert.match(text, /Members' music: \/music\/\.octo-family\. Each song is copied for each member, which uses extra space\. How to fix/);
  assert.match(text, /Members, requests and devices are managed on the Family page, which also works away from home\./);
  assert.equal(buttons(sections, 'Turn off').length, 1);
  assert.equal(find(sections, node => node.tag === 'a' && node.textContent === 'Open Family').length, 1);
  assert.match(text, /Members\s*Ann \(ann\)/);
  assert.deepEqual(classed(sections, 'family-chip').map(node => node.textContent), ['Member', 'Kid', 'Paused', "Hasn't joined yet"]);
  assert.match(text, /2 devices/);
  assert.match(text, /0 devices/);
  assert.match(text, /Set your outside address\. Without it, invite links and device codes only work on your home network\./);
  const setIt = buttons(sections, 'Set it on Music server');
  assert.equal(setIt.length, 1);
  assert.equal(setIt[0].attrs['data-open-tab'], 'subsonic/public-address');
  assert.match(text, /\(your reverse proxy uses https:\/\/music\.example\.com\)/);
});

test('members\' music linked, a set outside address, no owner yet, and no members', async () => {
  const data = sample({
    members: [], owner: '', publicUrl: 'https://music.example.com',
    membersPlace: { mode: 'NextToMusic', path: '/music/.octo-family', linkMode: 'Link' },
  });
  const { ctx, sections } = world({ answers: { 'GET /api/admin/family': reply(200, data) } });
  await ctx.loadFamily();
  const text = sections.textContent;
  assert.match(text, /Members' music: \/music\/\.octo-family\. One copy per song\./);
  assert.equal(buttons(sections, 'How to fix').length, 0);
  assert.match(text, /Owner: none yet\. An admin becomes the owner by turning Family on from this page\./);
  assert.match(text, /Invite links and device codes work away from home at https:\/\/music\.example\.com\./);
  assert.equal(buttons(sections, 'Set it on Music server').length, 0);
  assert.doesNotMatch(text, /Hasn't joined yet/);
  assert.equal(find(sections, node => node.tag === 'h3' && node.textContent === 'Members').length, 0);
});

test('Family off: the place choice, the dot-folder warning, and no Members or Away sections', async () => {
  const data = sample({ enabled: false, navidromeSkipsDotFolders: false });
  const { ctx, sections } = world({ answers: { 'GET /api/admin/family': reply(200, data) } });
  await ctx.loadFamily();
  const text = sections.textContent;
  assert.match(text, /Family is off/);
  assert.equal(buttons(sections, 'Turn on Family').length, 1);
  assert.match(text, /Next to your music \(recommended\)/);
  assert.match(text, /Somewhere else/);
  assert.match(text, /This Navidrome reads folders whose names start with a dot/);
  assert.equal(find(sections, node => node.tag === 'h3').map(node => node.textContent).join('|'), 'Family');
});

test('Turn off asks through the dashboard dialog, and cancel sends nothing', async () => {
  const data = sample();
  const run = async confirmAnswer => {
    const settings = {};
    let on = true;
    const answers = {
      'GET /api/admin/family': () => reply(200, { ...data, enabled: on }),
      'POST /api/admin/family/enable': () => { on = false; return reply(200, { message: 'Family is off.', links: 'Link' }); },
    };
    const page = world({ settings, answers, confirmAnswer });
    await page.ctx.loadFamily();
    await buttons(page.sections, 'Turn off')[0].listeners.click();
    return { ...page, settings: page.ctx.currentSettings };
  };
  const cancelled = await run(false);
  assert.deepEqual(JSON.parse(JSON.stringify(cancelled.calls.confirm)), [['Turn Family off?', "Ann, Bo can't sign in or listen until Family is on again.", 'Turn off Family', true]]);
  assert.equal(cancelled.calls.api.filter(call => call.url === '/api/admin/family/enable').length, 0);
  assert.equal(cancelled.settings.Family.Enabled, true);
  const accepted = await run(true);
  const posted = accepted.calls.api.find(call => call.url === '/api/admin/family/enable');
  assert.deepEqual(JSON.parse(posted.options.body), { enabled: false });
  assert.equal(accepted.settings.Family.Enabled, false);
  assert.equal(accepted.calls.status, 1);
  assert.doesNotMatch(adminJs.slice(adminJs.indexOf('// ── Family\n'), adminJs.indexOf('// ── end Family')), /[^\w.]confirm\(/);
});

test('with nobody in the family the dialog says so', async () => {
  const data = sample({ members: [] });
  const { ctx, sections, calls } = world({ answers: { 'GET /api/admin/family': reply(200, data) } });
  await ctx.loadFamily();
  await buttons(sections, 'Turn off')[0].listeners.click();
  assert.equal(calls.confirm[0][1], 'No one is in the family yet.');
});

test('the Family state is created when the settings answer had none, and the alert rows follow it', async () => {
  const { ctx, alertRows } = world({ settings: {}, answers: { 'GET /api/admin/family': reply(200, sample()) } });
  assert.equal(ctx.currentSettings.Family, undefined);
  ctx.syncFamilyAlertRows();
  assert.deepEqual(alertRows.map(row => row.hidden), [true, true]);
  await ctx.loadFamily();
  assert.equal(ctx.currentSettings.Family.Enabled, true);
  assert.deepEqual(alertRows.map(row => row.hidden), [false, false]);
  ctx.setFamilyEnabled(false);
  assert.deepEqual(alertRows.map(row => row.hidden), [true, true]);
  ctx.currentSettings = { Family: { Enabled: true, Other: 7 } };
  ctx.setFamilyEnabled(false);
  assert.equal(ctx.currentSettings.Family.Other, 7);
});

test('a refusal shows the server\'s sentence; engine text and silence show the fixed ones', async () => {
  const run = async answer => {
    const { ctx, sections } = world({ answers: { 'GET /api/admin/family': answer } });
    await ctx.loadFamily();
    return sections.textContent;
  };
  assert.equal(await run(reply(403, { error: 'This page is for the server owner.' })), 'This page is for the server owner.');
  assert.equal(await run(reply(500, { error: 'HTTP 500' })), "Couldn't read the family settings. Reload the page to try again.");
  const gone = new Error('Failed to fetch');
  gone.noAnswer = true;
  assert.equal(await run(gone), "Octo didn't answer. If it's restarting, wait a moment and try again.");
});

test('turning Family on shows the server\'s sentence, or the fixed one, in the result line', async () => {
  const run = async answer => {
    const answers = { 'GET /api/admin/family': () => reply(200, sample({ enabled: false })), 'POST /api/admin/family/enable': answer };
    const { ctx, sections } = world({ answers });
    await ctx.loadFamily();
    await buttons(sections, 'Turn on Family')[0].listeners.click();
    return classed(sections, 'notice-error').map(node => node.textContent);
  };
  assert.deepEqual(await run(reply(400, { error: 'Octo cannot write to /members.' })), ['Octo cannot write to /members.']);
  assert.deepEqual(await run(reply(500, { error: 'os error 13' })), ["Couldn't change Family. Try again in a moment."]);
});

test('the two Family alert switches still fill from the answer and save through their own route until they move', async () => {
  const page = world({ answers: {
    'GET /api/admin/family': reply(200, sample({ notifyRequests: true, notifyDevices: false })),
    'PUT /api/admin/family/notifications': reply(200, {}),
  } });
  const notices = new Node('div');
  const requests = new Node('input');
  const devices = new Node('input');
  page.els['family-notices'] = notices;
  page.els['f-family-notify-requests'] = requests;
  page.els['f-family-notify-devices'] = devices;
  await page.ctx.loadFamily();
  assert.equal(notices.hidden, false);
  assert.equal(requests.checked, true);
  assert.equal(devices.checked, false);
  devices.checked = true;
  await devices.onchange();
  const put = page.calls.api.at(-1);
  assert.equal(put.url, '/api/admin/family/notifications');
  assert.equal(put.options.method, 'PUT');
  assert.deepEqual(JSON.parse(put.options.body), { devices: true });
});

test('the Family page points at Music server for the outside address', () => {
  assert.match(familyJs, /var OUTSIDE_ADDRESS = '\/admin\/#subsonic\/public-address';/);
  assert.doesNotMatch(familyJs, /STATUS_ADDRESS|Status page|#status\/public-address/);
  assert.equal(familyJs.split('Set it on Music server').length - 1, 3);
  assert.equal(familyJs.split('Change it on Music server').length - 1, 1);
  assert.equal(familyJs.split('href: OUTSIDE_ADDRESS').length - 1, 4);
});
