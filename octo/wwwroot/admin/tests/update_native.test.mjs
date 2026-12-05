// Runs the dashboard's update card (`renderUpdate` in admin.js) against `/api/admin/update`
// answers from a Docker install and from a native one (Octo run from a release's Linux files).
//
//   node --test octo/wwwroot/admin/tests/update_native.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');

function block(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} is in admin.js`);
  return source.slice(start, end);
}

const escape = block('function escapeHtml(s)', '\n}\n') + '\n}\n';
const globals = block('let updateInfo = null;', '// Release notes are Markdown');
const helpers = block('function updateRunActive(', '// Opens About');
const card = block('// A long path breaks once', 'async function loadUpdate(');
// The Errors block: renderUpdate words a failed check through its serverWords.
const errors = block('// ── Errors\n', '// ── end Errors\n');

const IDS = [
  'update-line', 'update-now', 'update-helper-old', 'update-helper-old-where', 'update-reinstall-command',
  'update-notes', 'update-check', 'update-steps', 'update-log', 'update-manual', 'update-manual-where',
  'update-native-steps', 'update-native-all', 'update-command-row', 'update-command', 'update-image-line',
  'update-helper-hint', 'update-native-fine', 'update-image-command', 'update-banner', 'update-banner-text',
  'update-banner-go',
];

// The words of some markup, tags dropped and entities read back.
const text = html => html.replace(/<[^>]*>/g, '').replace(/&lt;/g, '<').replace(/&gt;/g, '>').replace(/&amp;/g, '&');

function element() {
  const classes = new Set();
  return {
    hidden: false,
    disabled: false,
    innerHTML: '',
    textContent: '',
    classList: { add: c => classes.add(c), remove: c => classes.delete(c), contains: c => classes.has(c) },
  };
}

const COMMAND = [
  'cd "$(mktemp -d)" &&',
  'base=https://github.com/winters27/octo/releases/download/2026.11.20 &&',
  'curl -fLO "$base/octo-2026.11.20-linux-amd64.tar.gz" &&',
  'curl -fLO "$base/octo-yt-dlp-shim-2026.11.20.tar.gz" &&',
  'curl -fLO "$base/SHA256SUMS" &&',
  'sha256sum -c --ignore-missing SHA256SUMS &&',
  'tar -xzf octo-2026.11.20-linux-amd64.tar.gz &&',
  'tar -xzf octo-yt-dlp-shim-2026.11.20.tar.gz &&',
  'rm -rf /opt/octo.previous &&',
  'mv /opt/octo /opt/octo.previous &&',
  'mv octo-2026.11.20-linux-amd64 /opt/octo &&',
  'cp octo-yt-dlp-shim-2026.11.20/*.py /opt/octo-yt-dlp-shim/ &&',
  'cp octo-yt-dlp-shim-2026.11.20/requirements.txt /opt/octo-yt-dlp-shim/ &&',
  'cd /opt/octo-yt-dlp-shim &&',
  'venv/bin/pip install -r requirements.txt &&',
  'systemctl restart octo-yt-dlp-shim octo',
].join('\n');

// The answer as update.rs writes it, a newer release out and no helper on the host.
function answer(extra = {}) {
  return {
    enabled: true,
    repo: 'winters27/octo',
    running: '2026.11.16',
    latest: { tag: '2026.11.20', name: '2026.11.20', notes: '', url: 'https://github.com/winters27/octo/releases/tag/2026.11.20' },
    newer: [{ tag: '2026.11.20' }],
    updateAvailable: true,
    standing: 'behind',
    checkedUtc: null,
    error: null,
    helper: { installed: false },
    reinstallCommand: 'scripts/updater/install-updater.sh',
    pending: false,
    pendingId: null,
    unanswered: null,
    run: null,
    command: 'git fetch --tags && git checkout --detach 2026.11.20 && (docker compose pull octo yt-dlp-shim octo-sonic || docker compose --profile source build octo-source yt-dlp-shim-source octo-sonic-source) && docker compose up -d',
    imageCommand: 'docker compose pull octo yt-dlp-shim octo-sonic && docker compose up -d octo yt-dlp-shim octo-sonic',
    install: 'docker',
    ...extra,
  };
}

const NATIVE = {
  dir: '/opt/octo',
  arch: 'amd64',
  cpu: 'x86_64',
  shimDir: '/opt/octo-yt-dlp-shim',
  keeps: '/var/lib/octo',
  files: ['octo-2026.11.20-linux-amd64.tar.gz', 'octo-yt-dlp-shim-2026.11.20.tar.gz', 'SHA256SUMS'],
  download: 'https://github.com/winters27/octo/releases/download/2026.11.20/',
  command: COMMAND,
};

function render(info, before) {
  const byId = Object.fromEntries(IDS.map(id => [id, element()]));
  const context = {
    console: { warn() {} },
    document: { getElementById: id => byId[id] ?? null, querySelector: () => null },
    localStorage: { getItem: () => null },
    relTime: () => 'just now',
    requestAnimationFrame: () => 0,
  };
  vm.createContext(context);
  vm.runInContext(errors + escape + globals + helpers + card, context);
  // A page that showed the other variant first, so nothing it set is left behind.
  if (before) vm.runInContext(`updateInfo = ${JSON.stringify(before)}; renderUpdate();`, context);
  vm.runInContext(`updateInfo = ${JSON.stringify(info)}; renderUpdate();`, context);
  return byId;
}

test('a Docker install sees the docker compose commands, as before', () => {
  const el = render(answer(), answer({ install: 'native', native: NATIVE }));
  assert.equal(el['update-line'].textContent, 'Octo 2026.11.20 is out.');
  assert.equal(el['update-manual'].hidden, false);
  assert.equal(el['update-manual-where'].textContent, 'To update, run this in your Octo folder:');
  assert.match(text(el['update-command'].innerHTML), /^git fetch --tags && git checkout --detach 2026\.11\.20 && \(docker compose pull/);
  assert.equal(el['update-command'].classList.contains('is-script'), false);
  assert.equal(el['update-command-row'].hidden, false);
  assert.equal(el['update-image-line'].hidden, false);
  assert.equal(text(el['update-image-command'].innerHTML), answer().imageCommand);
  assert.equal(el['update-helper-hint'].hidden, false);
  assert.equal(el['update-native-steps'].hidden, true);
  assert.equal(el['update-native-all'].hidden, true);
  assert.equal(el['update-native-fine'].hidden, true);
  assert.equal(el['update-banner-go'].textContent, 'How to update');
});

test('a native install sees the five native steps and their command, never docker compose', () => {
  const el = render(answer({ install: 'native', native: NATIVE }), answer());
  // The version facts are the same as for Docker.
  assert.equal(el['update-line'].textContent, 'Octo 2026.11.20 is out.');
  assert.equal(el['update-manual'].hidden, false);
  assert.equal(
    text(el['update-manual-where'].innerHTML),
    'This Octo runs without Docker, from /opt/octo. To update it to 2026.11.20, as root on this server:',
  );
  const steps = el['update-native-steps'];
  assert.equal(steps.hidden, false);
  const items = steps.innerHTML.match(/<li>.*?<\/li>/g);
  assert.equal(items.length, 5);
  assert.equal(text(items[0]), 'From the release, download octo-2026.11.20-linux-amd64.tar.gz (Octo for this x86-64 server), octo-yt-dlp-shim-2026.11.20.tar.gz and SHA256SUMS.');
  assert.match(items[0], /^<li>From <a href="https:\/\/github\.com\/winters27\/octo\/releases\/tag\/2026\.11\.20"/);
  assert.match(text(items[1]), /Check them: sha256sum -c --ignore-missing SHA256SUMS/);
  assert.match(text(items[2]), /Replace \/opt\/octo with the new Octo folder \(the old one stays as \/opt\/octo\.previous\)/);
  assert.equal(text(items[3]), "Add Octo's memory setting, so memory it frees goes back to the system: the small systemd file /etc/systemd/system/octo.service.d/memory.conf, then systemctl daemon-reload.");
  assert.match(text(items[4]), /Restart both: systemctl restart octo-yt-dlp-shim octo/);
  // The memory path breaks once, right after system/, so neither part is a stub.
  assert.match(items[3], /<code><span class="nobr">\/etc\/systemd\/system\/<\/span><wbr><span class="nobr">octo\.service\.d\/memory\.conf<\/span><\/code>/);
  assert.equal(items[3].match(/<wbr>/g).length, 1);
  assert.equal(el['update-native-all'].hidden, false);
  assert.equal(el['update-command-row'].hidden, false);
  assert.equal(el['update-command'].textContent, COMMAND);
  assert.equal(el['update-command'].classList.contains('is-script'), true);
  assert.doesNotMatch(el['update-command'].textContent, /docker/);
  assert.equal(el['update-image-line'].hidden, true);
  assert.equal(el['update-helper-hint'].hidden, true);
  assert.equal(el['update-native-fine'].hidden, false);
  assert.match(text(el['update-native-fine'].innerHTML), /^Settings and everything Octo keeps in \/var\/lib\/octo stay as they are\./);
  assert.equal(el['update-now'].hidden, true);
  assert.equal(el['update-banner-go'].textContent, 'How to update');
});

test('a native install with a helper file on its host is still never offered Update now', () => {
  const el = render(answer({ install: 'native', native: NATIVE, helper: { installed: true, version: '2', mode: 'git', outdated: false } }));
  assert.equal(el['update-now'].hidden, true);
  assert.equal(el['update-helper-old'].hidden, true);
  assert.equal(el['update-manual'].hidden, false);
  assert.equal(el['update-banner-go'].textContent, 'How to update');
});

test('a native install on a CPU with no release build says so and shows no command', () => {
  const native = { ...NATIVE, arch: null, cpu: 'riscv64', files: [], download: null, command: null };
  const el = render(answer({ install: 'native', native }));
  assert.equal(
    text(el['update-manual-where'].innerHTML),
    'This Octo runs without Docker, from /opt/octo. Releases carry no build for its CPU (riscv64), so update it the way you built it.',
  );
  assert.equal(el['update-native-steps'].hidden, true);
  assert.equal(el['update-native-all'].hidden, true);
  assert.equal(el['update-command-row'].hidden, true);
  assert.equal(el['update-native-fine'].hidden, true);
});

test('with automatic checks off, Check for updates stays on the card and says it looks once', () => {
  const el = render(answer({ enabled: false, updateAvailable: false, askedByHand: false }));
  assert.equal(el['update-check'].hidden, false);
  assert.equal(el['update-check'].disabled, false);
  assert.equal(el['update-line'].textContent, 'Automatic checks are off. Check for updates looks once.');
  assert.equal(el['update-now'].hidden, true);
});
