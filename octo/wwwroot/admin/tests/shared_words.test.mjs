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
    [SYSTEM, 'ACOUST_ID_CONNECT_BEFORE', "Octo listens to each download to make sure it's the right song. Connect a free AcoustID account before January 1, 2027 to keep that check on."],
    [SYSTEM, 'ACOUST_ID_CONNECT_AFTER', "Octo can't check downloads by their sound until you connect a free AcoustID account."],
    ['controllers/admin/connection_checks.rs', 'NAVIDROME_UNREACHABLE', "Nothing answered at this address. If Navidrome runs in Octo's docker-compose, use http://navidrome:4533. Otherwise use the server's network address, such as http://192.168.1.10:4533."],
    [SYSTEM, 'SOULSEEK_TURNED_ON', 'Turned on. Restart Octo to apply.'],
    [SYSTEM, 'SOULSEEK_TURNED_OFF', 'Turned off. Restart Octo to apply.'],
  ];
  for (const [file, name, words] of expected) {
    assert.equal(rustConstant(file, name), words, name);
  }
});
