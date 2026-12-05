// Reads admin.js's Better quality block and the lossy pane of index.html: the page says
// compressed and FLAC, and none of its words say "lossless" or "quarantine".
//
//   node --test octo/wwwroot/admin/tests/lossy_words.test.mjs

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { stringLiterals } from './lib/source_text.mjs';
import { lossyBlock, lossyPage, lossyPane } from './lib/lossy_page.mjs';

test('no word in the Better quality block or pane says lossless or quarantine', () => {
  const literals = stringLiterals(lossyBlock());
  assert.ok(literals.length >= 60, `the block's strings were read (${literals.length})`);
  const bad = literals.filter(item => /lossless|quarantin/i.test(item.text));
  assert.deepEqual(bad.map(item => item.text), []);
  assert.doesNotMatch(lossyPane(), /lossless|quarantin/i);
});

test('the header, empty list, stage and confirm say compressed, FLAC and full quality', () => {
  const pane = lossyPane();
  assert.ok(pane.includes('<p>MP3s and other compressed songs in your library. Pick some, and Octo looks for a FLAC copy of each.</p>'));
  const texts = stringLiterals(lossyBlock()).map(item => item.text);
  assert.ok(texts.includes('Every song in your library is already FLAC or another full-quality format.'));
  assert.ok(texts.some(text => text.startsWith('Octo looks for a FLAC copy of each on {}.{} Each original stays in Octo\'s trash until its replacement passes the checks.')), 'confirm words');
  const { run } = lossyPage();
  assert.equal(run('stageWords.Verifying'), 'Checking it is the same song and really full quality');
});

test('the total line counts compressed songs and those from YouTube', () => {
  const { run } = lossyPage();
  assert.equal(run('lossyTotalWords(1, 0)'), '1 compressed song.');
  assert.equal(run('lossyTotalWords(12, 3)'), '12 compressed songs, 3 of them from YouTube.');
  assert.equal(run('lossyTotalWords(1204, 310)'), `${(1204).toLocaleString()} compressed songs, ${(310).toLocaleString()} of them from YouTube.`);
});

test('How it works points at Downloads at once on the Soulseek page', () => {
  assert.ok(lossyPane().includes('<a class="link-button" href="#soulseek/downloads-at-once">Downloads at once</a>'));
});
