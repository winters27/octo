// The Last.fm page's key sentence comes from one constant in admin.js, the banner that used to
// say "Last.fm is off" is gone from the page, and the setup guide names Last.fm Pro.
//
//   node --test octo/wwwroot/admin/tests/

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const read = name => readFileSync(new URL(`../${name}`, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const html = read('index.html');
const js = read('admin.js');

function loadSettingsSource() {
  const start = js.indexOf('async function loadSettings(');
  const end = js.indexOf('\n}\n', start);
  assert.ok(start > 0 && end > start, 'loadSettings is in admin.js');
  return js.slice(start, end);
}

test('the page holds an empty span for the key sentence, and the constant fills it', () => {
  assert.match(html, /<p><span id="lastfm-key-words"><\/span> <a href="https:\/\/www\.last\.fm\/api\/account\/create"/);

  const start = js.indexOf('const LASTFM_KEY_WORDS = ');
  const end = js.indexOf('const ACOUSTID_CONNECT_WORDS = {', start);
  assert.ok(start > 0 && end > start, 'LASTFM_KEY_WORDS is in admin.js');
  const span = { textContent: '' };
  const context = { document: { getElementById: id => (id === 'lastfm-key-words' ? span : null) } };
  vm.createContext(context);
  vm.runInContext(js.slice(start, end), context);
  assert.equal(span.textContent, vm.runInContext('LASTFM_KEY_WORDS', context));
  assert.match(span.textContent, /Last\.fm Pro/);

  span.textContent = '';
  vm.runInContext('fillLastFmKeyWords()', context);
  assert.equal(span.textContent, vm.runInContext('LASTFM_KEY_WORDS', context), 'the function fills it again');
  assert.match(loadSettingsSource(), /\n {2}fillLastFmKeyWords\(\);\n/, 'the settings load fills it');
});

test('the Last.fm is off banner and its function are gone', () => {
  assert.doesNotMatch(html, /discovery-off-banner/);
  assert.doesNotMatch(js, /discovery-off-banner|updateDiscoveryBanner/);
});

test('the setup guide says a key needs Last.fm Pro, and the shared secret line does not promise radio needs it', () => {
  assert.match(html, /Signed in to Last\.fm on an account with Last\.fm Pro, open <a href="https:\/\/www\.last\.fm\/api\/account\/create"/);
  assert.match(js, /missing: \['warn', 'Add it to scrobble\. Radio uses the key alone\.'\]/);
});
