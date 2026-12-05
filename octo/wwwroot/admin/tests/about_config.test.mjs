// The Settings file's Values in use table and editor (admin.js and admin.css): names and values
// break only between their parts, every row says where its value comes from, the settings file
// keeps its lines whole, and the help's code sits tight to the punctuation after it.
//
//   node --test octo/wwwroot/admin/tests/about_config.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const css = readFileSync(new URL('../admin.css', import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const sourcesAnswer = JSON.parse(readFileSync(new URL('./fixtures/contract/config-sources.json', import.meta.url), 'utf8'));

function block(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} is in admin.js`);
  return source.slice(start, end);
}

// A marked block of admin.js, from its `// ── <name>` line to its `// ── end <name>` line.
const marked = name => block(`// ── ${name}\n`, `// ── end ${name}\n`);

const errors = marked('Errors');
const escape = block('function escapeHtml(s) {', 'function relTime(iso) {');
const words = marked('Config words');
const table = marked('Values in use');

// A plain settings.json row of the fixture: from the file, not pinned, not a secret.
const plainRow = sourcesAnswer.keys.find(row => row.Source === 'file' && row.SameAsDefault === false && !row.Pinned && !row.IsSecret);

// The Values in use script run against a fake page and a config-sources answer holding `keys`.
async function rows(keys) {
  const added = [];
  const configTable = {
    classList: { toggle() {} },
    querySelectorAll: () => [],
    appendChild: row => added.push(row),
  };
  const context = {
    console: { warn() {} },
    document: {
      getElementById: id => (id === 'config-table' ? configTable : null),
      createElement: () => ({ className: '', innerHTML: '' }),
    },
    currentSettings: { _meta: { Install: 'docker' } },
    rawDirty: false,
  };
  vm.createContext(context);
  vm.runInContext(errors, context);
  context.api = async () => ({ ok: true, status: 200, json: async () => ({ ...sourcesAnswer, keys, pinned: [], fileSource: 'file', version: 'v1' }) });
  context.stateBlock = (_, message) => message;
  vm.runInContext(`${escape}\n${words}\n${table}`, context);
  await context.loadConfigSources();
  return { added: added.filter(row => row.className === 'config-row'), configBreaks: context.configBreaks };
}

// The last CSS rule written for `selector` alone, as text.
function rule(selector) {
  const at = css.lastIndexOf(`\n${selector} {`);
  assert.ok(at >= 0, `${selector} is in admin.css`);
  return css.slice(at, css.indexOf('}', at));
}

test('a setting name breaks after its colon, and between camelCase words only in a part too long for a line', async () => {
  const { configBreaks } = await rows([]);
  assert.equal(
    configBreaks('Soulseek:SharedFoldersAreConfiguredElsewhereKey'),
    'Soulseek:<wbr>Shared<wbr>Folders<wbr>Are<wbr>Configured<wbr>Elsewhere<wbr>Key',
  );
  assert.equal(configBreaks('Server:PublicBaseUrl'), 'Server:<wbr>PublicBaseUrl');
  assert.equal(configBreaks('LastFm.DiscoveryStations'), 'LastFm.<wbr>DiscoveryStations');
});

test('a value breaks after a slash, dot or colon between two parts, never after a leading one or inside "://"', async () => {
  const { configBreaks } = await rows([]);
  assert.equal(configBreaks('http://navidrome.lan:4533'), 'http://navidrome.<wbr>lan:<wbr>4533');
  assert.equal(configBreaks('/music/library/long'), '/music/<wbr>library/<wbr>long');
  assert.equal(configBreaks('.env'), '.env');
  assert.equal(configBreaks('(saved, not shown)'), '(saved, not shown)');
  assert.equal(configBreaks('winters27/octo'), 'winters27/<wbr>octo');
  assert.equal(configBreaks('true'), 'true');
  assert.equal(configBreaks('a<b> & "c"'), 'a&lt;b&gt; &amp; &quot;c&quot;', 'still escaped');
});

test('the Values in use table marks the break points of every name and value, and says where each comes from', async () => {
  assert.ok(plainRow, 'config-sources.json holds a plain settings.json row');
  const { added } = await rows([
    { ...plainRow, Key: 'Library:Path', Value: '/music/library/with/a/long/folder', IsSecret: false },
    { ...plainRow, Key: 'Soulseek:SharedFoldersElsewhere', Value: '', IsSecret: false },
  ]);
  assert.equal(added.length, 2);
  assert.match(added[0].innerHTML, /<span class="key">Library:<wbr>Path<\/span>/);
  assert.match(added[0].innerHTML, /<span class="value">\/music\/<wbr>library\/<wbr>with\/<wbr>a\/<wbr>long\/<wbr>folder<\/span>/);
  assert.match(added[0].innerHTML, /<span class="from config-from">settings\.json<\/span>/);
  assert.match(added[1].innerHTML, /<span class="key">Soulseek:<wbr>Shared<wbr>Folders<wbr>Elsewhere<\/span>/);
  assert.match(added[1].innerHTML, /<span class="value empty">Not set<\/span>/);
  assert.doesNotMatch(added[1].innerHTML, /\(unset\)/);
});

test('the Values in use table breaks inside a part only when it is wider than its column', () => {
  const said = rule('#config-table .config-row :is(.key, .value)');
  assert.match(said, /word-break: normal/);
  assert.match(said, /overflow-wrap: anywhere/);
});

test('the settings file keeps each line whole and scrolls sideways', () => {
  const said = rule('#raw-editor');
  assert.match(said, /white-space: pre;/);
  assert.match(said, /overflow-wrap: normal/);
  assert.match(said, /overflow-x: auto/);
});

test("the settings file's help keeps names whole and tight to the comma after them", () => {
  const said = rule('#raw-form .field-help :is(p, li) > code');
  assert.match(said, /padding: 1px 4px; margin-inline: -2px;/);
  assert.match(said, /overflow-wrap: normal/);
});
