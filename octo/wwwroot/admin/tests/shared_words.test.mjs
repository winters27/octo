// Section 4's shared strings: each Rust constant exists and says its words. The JS copies'
// comparisons are added by the cards that set them (2-c, 2-d and the restart note's card).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

const rustSource = file =>
  readFileSync(new URL(`../../../../crates/octo/src/${file}`, import.meta.url), 'utf8');

// One `const NAME: &str = "...";` (also the two-line shape cargo fmt writes), unescaped.
function constantIn(source, name) {
  const pattern = new RegExp(`(?:pub(?:\\(crate\\))? )?const ${name}: &str =\\s*"((?:[^"\\\\]|\\\\.)*)";`);
  const found = source.match(pattern);
  assert.ok(found, `const ${name} is missing`);
  return found[1].replace(/\\(["\\])/g, '$1');
}

const rustConstant = (file, name) => constantIn(rustSource(file), name);

test('the reader takes both shapes and unescapes quotes and backslashes', () => {
  const sample = 'pub const A: &str =\n    "say \\"hi\\" \\\\ there";\nconst B: &str = "b";\npub(crate) const C: &str = "c";\n';
  assert.equal(constantIn(sample, 'A'), 'say "hi" \\ there');
  assert.equal(constantIn(sample, 'B'), 'b');
  assert.equal(constantIn(sample, 'C'), 'c');
  assert.throws(() => constantIn(sample, 'D'));
});

const SYSTEM = 'controllers/admin/system.rs';

test('each shared Rust constant says its words', () => {
  const expected = [
    [SYSTEM, 'LASTFM_KEY_WORDS', 'A working key adds Last.fm to radio, artist mixes and search, and lets Octo scrobble. Since December 1, 2026 a key needs Last.fm Pro.'],
    [SYSTEM, 'LAST_FM_REFUSED', 'Last.fm refused this key. Since December 1, 2026 a key needs Last.fm Pro.'],
    [SYSTEM, 'ACOUST_ID_CONNECT_BEFORE', "Octo checks each download's sound on its own. Connect a free AcoustID account before January 1, 2027 to keep naming the exact recording."],
    [SYSTEM, 'ACOUST_ID_CONNECT_AFTER', "Octo checks each download's sound on its own. Connect a free AcoustID account to name the exact recording."],
    ['controllers/admin/connection_checks.rs', 'NAVIDROME_UNREACHABLE', "Nothing answered at this address. If Navidrome runs in Octo's docker-compose, use http://navidrome:4533. Otherwise use the server's network address, such as http://192.168.1.10:4533."],
    [SYSTEM, 'SOULSEEK_TURNED_ON', 'Turned on. Restart Octo to apply.'],
    [SYSTEM, 'SOULSEEK_TURNED_OFF', 'Turned off. Restart Octo to apply.'],
  ];
  for (const [file, name, words] of expected) {
    assert.equal(rustConstant(file, name), words, name);
  }
});

import { readFileSync as soulseekWordsRead } from 'node:fs';
import soulseekWordsAssert from 'node:assert/strict';
import { test as soulseekWordsTest } from 'node:test';
import soulseekWordsVm from 'node:vm';

const soulseekWordsJs = soulseekWordsRead(new URL('../admin.js', import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const soulseekWordsRust = soulseekWordsRead(
  new URL('../../../../crates/octo/src/controllers/admin/system.rs', import.meta.url),
  'utf8',
).replace(/\r\n/g, '\n');

function soulseekWordsRustConst(name) {
  const found = new RegExp(String.raw`(?:pub(?:\(crate\))? )?const ${name}: &str =\s*"((?:[^"\\]|\\.)*)";`).exec(soulseekWordsRust);
  soulseekWordsAssert.ok(found, `${name} is in system.rs`);
  return found[1].replace(/\\(["\\])/g, '$1');
}

function soulseekWordsJsCopy() {
  const start = soulseekWordsJs.indexOf('const SOULSEEK_RESTART_WORDS = {');
  const end = soulseekWordsJs.indexOf('\n};', start);
  soulseekWordsAssert.ok(start > 0 && end > start, 'SOULSEEK_RESTART_WORDS is in admin.js');
  return soulseekWordsVm.runInNewContext(`${soulseekWordsJs.slice(start, end + 3)}\nSOULSEEK_RESTART_WORDS`);
}

soulseekWordsTest('SOULSEEK_RESTART_WORDS.on and .off equal the Rust constants', () => {
  const copy = soulseekWordsJsCopy();
  soulseekWordsAssert.equal(copy.on, soulseekWordsRustConst('SOULSEEK_TURNED_ON'));
  soulseekWordsAssert.equal(copy.off, soulseekWordsRustConst('SOULSEEK_TURNED_OFF'));
  soulseekWordsAssert.equal(copy.on, 'Turned on. Restart Octo to apply.');
  soulseekWordsAssert.equal(copy.off, 'Turned off. Restart Octo to apply.');
});

// ── The AcoustID connect words on the Download checks page ──
import assert2c from 'node:assert/strict';
import { readFileSync as readFile2c } from 'node:fs';
import { test as test2c } from 'node:test';
import vm2c from 'node:vm';

test2c('the dashboard shows the same two AcoustID connect lines as the server sends', () => {
  const source = readFile2c(new URL('../admin.js', import.meta.url), 'utf8').replace(/\r\n/g, '\n');
  const start = source.indexOf('const ACOUSTID_CONNECT_WORDS = {');
  const end = source.indexOf('\n};', start);
  assert2c.ok(start > 0 && end > start, 'ACOUSTID_CONNECT_WORDS is in admin.js');
  const words = JSON.parse(JSON.stringify(vm2c.runInNewContext(`${source.slice(start, end + 3)}\nACOUSTID_CONNECT_WORDS;`)));

  const rust = readFile2c(new URL('../../../../crates/octo/src/controllers/admin/system.rs', import.meta.url), 'utf8');
  const constant = name => {
    const found = new RegExp(String.raw`(?:pub(?:\(crate\))? )?const ${name}: &str =\s*"((?:[^"\\]|\\.)*)";`).exec(rust);
    assert2c.ok(found, `${name} is in system.rs`);
    return found[1].replace(/\\(["\\])/g, '$1');
  };

  const before = "Octo checks each download's sound on its own. Connect a free AcoustID account before January 1, 2027 to keep naming the exact recording.";
  const after = "Octo checks each download's sound on its own. Connect a free AcoustID account to name the exact recording.";
  assert2c.equal(words.before, constant('ACOUST_ID_CONNECT_BEFORE'));
  assert2c.equal(words.after, constant('ACOUST_ID_CONNECT_AFTER'));
  assert2c.equal(words.before, before);
  assert2c.equal(words.after, after);
});

import { readFileSync as lastfmWordsRead } from 'node:fs';
import lastfmWordsAssert from 'node:assert/strict';
import { test as lastfmWordsTest } from 'node:test';
import lastfmWordsVm from 'node:vm';

const lastfmWordsJs = lastfmWordsRead(new URL('../admin.js', import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const lastfmWordsRust = lastfmWordsRead(
  new URL('../../../../crates/octo/src/controllers/admin/system.rs', import.meta.url),
  'utf8',
).replace(/\r\n/g, '\n');

lastfmWordsTest('LASTFM_KEY_WORDS equals the Rust constant', () => {
  const found = /(?:pub(?:\(crate\))? )?const LASTFM_KEY_WORDS: &str =\s*"((?:[^"\\]|\\.)*)";/.exec(lastfmWordsRust);
  lastfmWordsAssert.ok(found, 'LASTFM_KEY_WORDS is in system.rs');
  const rust = found[1].replace(/\\(["\\])/g, '$1');
  const start = lastfmWordsJs.indexOf('const LASTFM_KEY_WORDS = ');
  const end = lastfmWordsJs.indexOf('\n', start);
  lastfmWordsAssert.ok(start > 0 && end > start, 'LASTFM_KEY_WORDS is in admin.js');
  const copy = lastfmWordsVm.runInNewContext(`${lastfmWordsJs.slice(start, end)}\nLASTFM_KEY_WORDS`);
  lastfmWordsAssert.equal(copy, rust);
  lastfmWordsAssert.equal(copy, 'A working key adds Last.fm to radio, artist mixes and search, and lets Octo scrobble. Since December 1, 2026 a key needs Last.fm Pro.');
});
