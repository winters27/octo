// Area 3's error words: every fallback DESIGN-3 names is in the code, no area 3 code puts a
// status number into words, and "Try it on a song" says what failed in words, run against fakes
// of its page and of the request.
//
//   node --test octo/wwwroot/admin/tests/area3_errors.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { stringLiterals, stripComments } from './lib/source_text.mjs';
import { area3Slices } from './lib/area3_ranges.mjs';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const admin = read('../admin.js');
const crashes = read('../crashes.js');

const TRY_IT_FAILED = "Couldn't try it. Check the path or the name, then try again.";

// DESIGN-3 sections 5.3, 6.3, 8.1, 8.4, 8.5, 8.6 and 9, and 3-h's own site.
const FALLBACKS = {
  'admin.js': [
    'Octo could not load the preset. Try again.',
    'Octo could not start it. Try again.',
    'Octo could not stop it. Try again.',
    'Octo could not do that. Try again.',
    'Octo could not load the history. Try again.',
    'Octo could not load the questions. Try again.',
    'Octo could not load the ratings. Try again.',
    'Octo could not allow this download. Try again.',
    'Octo could not start the scan. Try again.',
    'Octo could not read the library check. Try again.',
    'Octo could not change the library check. Try again.',
    'Octo could not read the YouTube check. Try again.',
    'Octo could not change the YouTube check. Try again.',
    'Octo could not read the tag check. Try again.',
    'Octo could not change the tag check. Try again.',
    'Octo could not read the trash. Try Refresh.',
    'Octo could not put this song back. Try again.',
    'Octo could not read settings.json. Try Reload from disk.',
    'Octo could not save settings.json. Try again.',
    'Octo could not read the values in use. Try again.',
    'Octo could not change settings.json. Try again.',
    'Octo could not read your library. Try Refresh.',
    'Octo could not queue these songs. Try again.',
    'Octo could not take these songs back. Try again.',
    'Octo could not clear the finished songs. Try again.',
    'Octo could not start the update. Try again.',
    TRY_IT_FAILED,
  ],
  'crashes.js': [
    'Octo could not load the log. Try Refresh.',
    'Octo could not load the crashes. Try Refresh.',
  ],
};

function slice(from, to) {
  const start = admin.indexOf(from);
  const end = admin.indexOf(to, start + from.length);
  assert.ok(start > 0 && end > start, `${from.trim()} is in admin.js`);
  return admin.slice(start, end);
}

const errorsBlock = slice('\n// ── Errors\n', '\n// ── end Errors\n');
const tryItBlock = slice('// "Try it on a song": the whole identification on a library file or on a name, never written.', 'async function parityFetch(');

// An answer of the request: a status, and a JSON body or none.
function reply(status, body) {
  const text = body === undefined ? '' : JSON.stringify(body);
  const response = {
    ok: status >= 200 && status < 300,
    status,
    headers: { get: name => (name.toLowerCase() === 'content-type' && body !== undefined ? 'application/json' : null) },
    text: async () => text,
    json: async () => JSON.parse(text),
  };
  response.clone = () => response;
  return response;
}

// Runs the Try it button's handler against a fake page and the given answer of the request.
async function tryIt(answer) {
  const element = value => ({ value, textContent: '', innerHTML: '', hidden: true, disabled: false });
  const ids = {
    'tags-preview-path': element('/music/Artist/Album/01 - Song.flac'),
    'tags-preview-artist': element(''),
    'tags-preview-title': element(''),
    'tags-preview-album': element(''),
    'tags-preview-status': element(''),
    'tags-preview-out': element(''),
  };
  let click = null;
  ids['tags-preview-run'] = { ...element(''), addEventListener: (type, fn) => { if (type === 'click') click = fn; } };
  const context = {
    console: { warn() {}, log() {}, error() {} },
    window: { addEventListener() {} },
    document: { getElementById: id => ids[id] ?? null },
  };
  vm.createContext(context);
  vm.runInContext(errorsBlock, context);
  context.genreBackfillFetch = async () => answer();
  context.renderTagReport = report => `report of ${report.releaseTitle}`;
  vm.runInContext(tryItBlock, context);
  assert.equal(typeof click, 'function', 'the Try it button has a click handler');
  await click();
  return { status: ids['tags-preview-status'], out: ids['tags-preview-out'], button: ids['tags-preview-run'], context };
}

test('every fallback the design names is in the code', () => {
  for (const [file, fallbacks] of Object.entries(FALLBACKS)) {
    const texts = new Set(stringLiterals(stripComments(file === 'admin.js' ? admin : crashes)).map(item => item.text));
    assert.deepEqual(fallbacks.filter(words => !texts.has(words)), [], `fallbacks missing from ${file}`);
  }
});

test('no area 3 code puts a status number into words', () => {
  const hits = [];
  for (const { name, text } of [...area3Slices(admin), { name: 'crashes.js', text: crashes }]) {
    for (const item of stringLiterals(stripComments(text))) {
      if (/HTTP\s*\{\}|\(error \{\}\)/.test(item.text)) hits.push(`${name}: ${item.raw}`);
    }
  }
  assert.deepEqual(hits, []);
});

test('Try it says its fallback when the server answers 500 with no words', async () => {
  const { status, out, button } = await tryIt(() => reply(500));
  assert.equal(status.textContent, TRY_IT_FAILED);
  assert.equal(status.hidden, false);
  assert.equal(out.hidden, true);
  assert.equal(button.disabled, false);
});

test("Try it shows the server's own words when they are for people", async () => {
  const words = 'Nothing in the music folder is at that path.';
  const { status } = await tryIt(() => reply(400, { error: words }));
  assert.equal(status.textContent, words);
});

test('Try it shows its fallback in place of engine text', async () => {
  const { status } = await tryIt(() => reply(400, { error: 'reqwest::Error { kind: Request, source: hyper::Error(Connect) }' }));
  assert.equal(status.textContent, TRY_IT_FAILED);
});

test("Try it says Octo didn't answer when the request got no answer", async () => {
  const { status, context } = await tryIt(() => { throw Object.assign(new Error('fetch failed'), { noAnswer: true }); });
  assert.equal(status.textContent, vm.runInContext('NO_ANSWER', context));
});

test('Try it draws the report and hides the status line when it works', async () => {
  const { status, out } = await tryIt(() => reply(200, { releaseTitle: 'Mezzanine' }));
  assert.equal(out.innerHTML, 'report of Mezzanine');
  assert.equal(out.hidden, false);
  assert.equal(status.hidden, true);
});

test("the request check on Try it's own fields is marked as no error words", () => {
  const line = admin.split('\n').find(text => text.includes('!(body.artist && body.title)'));
  assert.ok(line, 'the Try it field check is in admin.js');
  assert.match(line, /\/\/ error-words: request field$/);
});
