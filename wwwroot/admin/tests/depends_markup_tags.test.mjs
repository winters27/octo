// Reads index.html and admin.css, and runs renderGenreMappings from admin.js (from `let genreRules = [];`
// to `function readGenreMappingRows(`): the genre settings hold while Clean up genres is off, and
// Loudness time limit holds while Measure loudness is off.
//   node --test wwwroot/admin/tests/depends_markup_tags.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const read = name => readFileSync(new URL(name, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const html = read('../index.html');
const css = read('../admin.css');
const source = read('../admin.js');

function tagsPane() {
  const start = html.indexOf('<section data-pane="tags">');
  const end = html.indexOf('</section>', start);
  assert.ok(start > 0 && end > start, 'the Tags & genres pane is in index.html');
  return html.slice(start, end);
}

const count = (text, needle) => text.split(needle).length - 1;
const withAttrs = (tag, attrs) => new RegExp(`<${tag}${attrs.map(a => `(?=[^>]*\\b${a})`).join('')}[^>]*>`);

test('the genre settings sit in one set-group that depends on Clean up genres', () => {
  const pane = tagsPane();
  const parent = pane.search(withAttrs('input', ['id="f-genre-enabled"', 'name="Genre\\.Enabled"']));
  const opener = '<div class="set-group" data-depends-on="f-genre-enabled">';
  const group = pane.indexOf(opener);
  assert.ok(parent > 0 && group > parent, 'the switch comes first, then the group');
  assert.equal(count(html, 'data-depends-on="f-genre-enabled"'), 1);

  const inside = pane.slice(group, pane.indexOf('</form>', group));
  for (const name of ['Genre.MaxGenres', 'Genre.OnEmpty', 'Genre.UnknownLabel', 'Genre.Fallback', 'Genre.Blocklist', 'Genre.Mappings']) {
    assert.ok(inside.includes(`name="${name}"`), `${name} is held with the group`);
  }
  assert.ok(!inside.includes('name="Genre.Enabled"'), 'the parent switch is outside its own group');
  for (const id of ['genre-preset-broad', 'genre-add-custom']) {
    assert.match(inside, withAttrs('button', [`id="${id}"`, 'data-held-too']), `${id} is held too`);
  }
  assert.equal(count(inside, '<div'), count(inside, '</div>'), 'the group closes before the form does');
});

test('Loudness time limit depends on Measure loudness, inside More settings', () => {
  const pane = tagsPane();
  assert.match(pane, withAttrs('input', ['id="f-replaygain"', 'name="Metadata\\.ReplayGain"']));
  const row = pane.match(/<div class="set-row"[^>]*data-depends-on="f-replaygain"[^>]*>[\s\S]*?name="([^"]+)"/);
  assert.equal(row?.[1], 'Metadata.ReplayGainTimeoutSeconds');

  const fold = pane.match(/<details class="set-more">\s*<summary>More settings<\/summary>([\s\S]*?)<\/details>/);
  assert.ok(fold, 'Release matching has a More settings fold');
  for (const name of ['Metadata.PreferredCountries', 'Metadata.ReleaseDetailsLookup', 'Metadata.ReplayGainTimeoutSeconds']) {
    assert.ok(fold[1].includes(`name="${name}"`), `${name} is in More settings`);
  }
  assert.ok(!fold[1].includes('name="Metadata.ReplayGain"'), 'Measure loudness stays visible');
});

test('every moved setting appears once', () => {
  for (const name of [
    'Metadata.PreferredCountries', 'Metadata.ReleaseDetailsLookup', 'Metadata.ReplayGain', 'Metadata.ReplayGainTimeoutSeconds',
    'Metadata.Language', 'Genre.Enabled', 'Genre.MaxGenres', 'Genre.Mappings', 'Metadata.WriteLyricsBesideAllSongs',
  ]) {
    assert.equal(count(html, `name="${name}"`), 1, name);
  }
});

test('rows inside a set-group keep the hairline between them', () => {
  assert.ok(css.includes('.set-group > :not([hidden]):not([type="hidden"]) ~ :not([type="hidden"]) { border-top: 1px solid var(--hairline); }'));
});

test('renderGenreMappings holds new rows again and marks their remove buttons', () => {
  const start = source.indexOf('let genreRules = [];');
  const end = source.indexOf('function readGenreMappingRows(', start);
  assert.ok(start > 0 && end > start, 'the genre rules block is in admin.js');
  const calls = [];
  const list = { innerHTML: '' };
  const context = {
    document: { getElementById: id => (id === 'genre-mapping-list' ? list : null) },
    icon: () => '<svg></svg>',
    syncGenreMappingsInput: () => calls.push('input'),
    syncDependents: () => calls.push('dependents'),
  };
  vm.createContext(context);
  const { renderGenreMappings } = vm.runInContext(`${source.slice(start, end)}\n;({ renderGenreMappings })`, context);
  renderGenreMappings([{ Pattern: 'hip hop', Genre: 'Hip-Hop' }, { Pattern: 'rap', Genre: 'Hip-Hop' }]);
  assert.deepEqual(calls, ['input', 'dependents'], 'syncDependents runs last');
  const removes = list.innerHTML.match(/<button[^>]*data-genre-remove[^>]*>/g) ?? [];
  assert.equal(removes.length, 2);
  assert.ok(removes.every(tag => /\bdata-held-too\b/.test(tag)), 'each remove button is held with the group');
});

test('Names in their own language is one switch that says what it leaves alone', () => {
  const pane = tagsPane();
  assert.equal(count(html, 'name="Metadata.OwnLanguageNames"'), 1);
  const row = pane.slice(pane.indexOf('Names in their own language'), pane.indexOf('name="Metadata.OwnLanguageNames"'));
  for (const promise of ['Albums and artists already in your library keep their names', 'no file you have is renamed']) {
    assert.ok(row.includes(promise), promise);
  }
});

test('Switch rows align to their heading line, coarse hints reach 40px, and tags keywords include own language', () => {
  const css = readFileSync(new URL('../admin.css', import.meta.url), 'utf8');
  const js = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
  assert.match(css, /\.set-card\s+\.set-row:has\(>\s*\.switch\)\s*\{\s*align-items:\s*flex-start;\s*\}/);
  assert.match(css, /\.set-card\s+\.set-row\s*>\s*\.switch\s*\{\s*margin-top:\s*-1px;\s*\}/);
  assert.match(css, /\.set-card\s+\.set-row:has\(>\s*\.switch\)\s*>\s*\.set-saved\s*\{[^}]*top:\s*calc\(var\(--s-l\)\s*\+\s*25px\)/);
  assert.match(css, /\.hint-toggle\s*\{[^}]*position:\s*relative;/);
  assert.match(css, /\.hint-toggle::after\s*\{\s*content:\s*"";\s*position:\s*absolute;\s*inset:\s*-11px\s+-8px;\s*\}/);
  assert.match(css, /\.sw-track\s*\{[^}]*inset\s+0\s+0\s+0\s+1px\s+rgba\(255,\s*255,\s*255,\s*0\.16\)/);
  assert.match(js, /tags:\s*'[^']*own language script chinese japanese korean'/);
});
