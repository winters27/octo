// Where settings.json lives, in the words for each install (the Config words block of admin.js),
// and the two places that show them: the Settings file's Where card and About's Settings fact.
//
//   node --test octo/wwwroot/admin/tests/config_where.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const read = name => readFileSync(new URL(`../${name}`, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const source = read('admin.js');
const html = read('index.html');

function between(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start + from.length);
  assert.ok(start > 0 && end > start, `${from} is in admin.js`);
  return source.slice(start, end);
}

const WORDS = between('// ── Config words\n', '// ── end Config words\n');
const DOCKER = 'Saved in the folder mapped to /app/config in your docker-compose.yml (./octo-config unless you changed it).';
const PLAIN = 'Saved in settings.json.';

function world(meta) {
  const ids = {
    'raw-config-path': { textContent: PLAIN },
    'meta-config-path': { textContent: PLAIN },
    'config-env-rank': { innerHTML: 'Environment variables.' },
  };
  const context = { document: { getElementById: id => ids[id] ?? null }, currentSettings: { _meta: meta } };
  vm.createContext(context);
  vm.runInContext(WORDS, context);
  return { context, ids };
}

test('configWhereWords gives the docker, native and other sentences', () => {
  const { context } = world();
  assert.equal(context.configWhereWords({ Install: 'docker', ConfigFilePath: '/app/config/settings.json' }), DOCKER);
  assert.equal(context.configWhereWords({ Install: 'native', ConfigFilePath: '/var/lib/octo/settings.json' }), 'Saved at /var/lib/octo/settings.json.');
  assert.equal(context.configWhereWords({ Install: 'other', ConfigFilePath: '/srv/octo/settings.json' }), 'Saved at /srv/octo/settings.json.');
  assert.equal(context.configWhereWords(undefined), '');
});

test('fillConfigWhere fills the Where card and About from currentSettings._meta', () => {
  const native = world({ Install: 'native', ConfigFilePath: '/var/lib/octo/settings.json' });
  native.context.fillConfigWhere();
  assert.equal(native.ids['raw-config-path'].textContent, 'Saved at /var/lib/octo/settings.json.');
  assert.equal(native.ids['meta-config-path'].textContent, 'Saved at /var/lib/octo/settings.json.');
  assert.equal(native.ids['config-env-rank'].innerHTML, 'Environment variables.');

  const docker = world({ Install: 'docker', ConfigFilePath: '/app/config/settings.json' });
  docker.context.fillConfigWhere();
  assert.equal(docker.ids['raw-config-path'].textContent, DOCKER);
  assert.equal(docker.ids['meta-config-path'].textContent, DOCKER);
  assert.equal(docker.ids['config-env-rank'].innerHTML, 'Environment variables, from <code>docker-compose.yml</code> or <code>.env</code>.');

  const unknown = world(undefined);
  unknown.context.fillConfigWhere();
  assert.equal(unknown.ids['raw-config-path'].textContent, PLAIN, 'no install and no path keep the plain words');
  assert.equal(unknown.ids['meta-config-path'].textContent, PLAIN);
});

test('loadSettings fills them, and the page holds no fixed Docker path', () => {
  const load = between('async function loadSettings() {', "const version = document.getElementById('meta-version');");
  assert.ok(load.includes('  fillConfigWhere();\n'));
  assert.ok(!source.includes('cfgPath.textContent'));
  assert.match(html, /<p id="raw-config-path">Saved in settings\.json\.<\/p>/);
  assert.match(html, /<div class="set-info-d" id="meta-config-path">Saved in settings\.json\.<\/div>\s*<\/div>\s*<button type="button" class="btn btn-ghost btn-sm" data-open-tab="raw\/edit">Settings file<\/button>/);
  assert.doesNotMatch(html, /<code id="(raw|meta)-config-path">/);
  assert.doesNotMatch(html, /waits for <strong>Restart<\/strong>/);
  assert.match(html, /title="Restart Octo so settings marked Restart take effect\."/);
  assert.match(html, /data-open-tab="raw\/edit">Settings file<\/button>\.<\/span>/, 'the invalid-file banner opens the Edit view');
});
