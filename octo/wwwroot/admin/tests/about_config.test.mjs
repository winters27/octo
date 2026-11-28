// The About page's Config sources table and Raw config card (admin.js and admin.css): names and
// values break only between their parts, the settings file keeps its lines whole, and the help's
// code sits tight to the punctuation after it.
//
//   node --test octo/wwwroot/admin/tests/about_config.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
const css = readFileSync(new URL('../admin.css', import.meta.url), 'utf8');

function block(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} is in admin.js`);
  return source.slice(start, end);
}

const escape = block('function escapeHtml(s)', '\n}\n') + '\n}\n';
const table = block("const configTable = document.getElementById('config-table');", '// Raw config, Config sources and radio status');

// The Config sources script run against a fake page and the given `/api/admin/config-sources` answer.
async function rows(keys) {
  const added = [];
  const configTable = {
    querySelectorAll: () => [],
    querySelector: () => null,
    appendChild: row => added.push(row),
  };
  const context = {
    document: {
      getElementById: id => (id === 'config-table' ? configTable : null),
      createElement: () => ({ className: '', innerHTML: '' }),
    },
    api: async () => ({ ok: true, json: async () => ({ keys }) }),
    stateBlock: (_, message) => message,
  };
  vm.createContext(context);
  vm.runInContext(`${escape}\n${table}\nthis.configBreaks = configBreaks;\nthis.loadConfigSources = loadConfigSources;`, context);
  await context.loadConfigSources();
  return { added, configBreaks: context.configBreaks };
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

test('the Values in use table marks the break points of every name and value it shows', async () => {
  const { added } = await rows([
    { Key: 'Library:Path', Value: '/music/library/with/a/long/folder', IsSecret: false },
    { Key: 'Soulseek:SharedFoldersElsewhere', Value: '', IsSecret: false },
  ]);
  assert.equal(added.length, 2);
  assert.match(added[0].innerHTML, /<span class="key">Library:<wbr>Path<\/span>/);
  assert.match(added[0].innerHTML, /<span class="value">\/music\/<wbr>library\/<wbr>with\/<wbr>a\/<wbr>long\/<wbr>folder<\/span>/);
  assert.match(added[1].innerHTML, /<span class="key">Soulseek:<wbr>Shared<wbr>Folders<wbr>Elsewhere<\/span>/);
  assert.match(added[1].innerHTML, /<span class="value empty">\(unset\)<\/span>/);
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
