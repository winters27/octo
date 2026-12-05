// The Lyrics card's two switches: both sit in the one Lyrics form, and a form filled from the
// settings document and saved untouched posts both as they were shown, so an older install whose
// document shows Lyrics for downloads on keeps it on. Runs the form fill and collectPatch blocks of
// admin.js against fake inputs.
//
//   node --test octo/wwwroot/admin/tests/lyrics_switches.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');

function slice(text, from, to) {
  const start = text.indexOf(from);
  const end = text.indexOf(to, start);
  assert.ok(start >= 0 && end > start, `${from} is there`);
  return text.slice(start, end);
}

const lyricsForm = slice(html, '<form data-section="lyrics"', '</form>');
const fill = slice(source, '// Populate every <input>/<select> whose name="Section.Key" matches.', 'syncPlaybackSourceControl();');
const collect = slice(source, 'function collectPatch(form)', 'function saveForm(form)');

function checkbox(name) {
  return { name, type: 'checkbox', checked: false, disabled: false, tagName: 'INPUT', dataset: {} };
}

test('the Lyrics form holds both switches under their names', () => {
  assert.match(lyricsForm, /name="Metadata\.LyricsBesideDownloads"/);
  assert.match(lyricsForm, /name="Metadata\.FetchLyrics"/);
  assert.match(lyricsForm, />Lyrics for downloads</);
  assert.match(lyricsForm, />Lyrics as songs play</);
});

test('an untouched Lyrics form saves both switches as the document showed them', () => {
  for (const [beside, live] of [[true, true], [true, false], [false, true], [false, false]]) {
    const inputs = [checkbox('Metadata.LyricsBesideDownloads'), checkbox('Metadata.FetchLyrics')];
    const context = {
      currentSettings: { Metadata: { LyricsBesideDownloads: beside, FetchLyrics: live } },
      document: { querySelectorAll: () => inputs },
      isFieldDirty: () => false,
    };
    vm.createContext(context);
    vm.runInContext(fill, context);
    vm.runInContext(`${collect}\nglobalThis.saved = collectPatch(document);`, context);
    assert.deepEqual(
      JSON.parse(JSON.stringify(context.saved.patch)),
      { Metadata: { LyricsBesideDownloads: beside, FetchLyrics: live } },
      `beside=${beside} live=${live}`,
    );
  }
});
