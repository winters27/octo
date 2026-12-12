// What opening each pane loads. The loader lines of activateTab are read out of admin.js and run
// with every loader replaced by a recorder, so the test names the pane and sees which calls fire,
// and in what order.
//
//   node --test wwwroot/admin/tests/pane_loaders.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { atLeast } from './lib/source_text.mjs';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');

function sliceFunction(header) {
  const start = source.indexOf(header);
  const end = source.indexOf('\n}\n', start);
  assert.ok(start > 0 && end > start, `${header} is in admin.js`);
  return source.slice(start, end + 3);
}

const LOADER_LINE = /^\s*if \(.*\bname === .*typeof \w+ === 'function'.*\) \w+\(\);\s*$/;
const loaderLines = sliceFunction('function activateTab(').split('\n').filter(line => LOADER_LINE.test(line));
const loaderNames = [...new Set(loaderLines.flatMap(line => [...line.matchAll(/typeof (\w+) === 'function'/g)].map(found => found[1])))];

// The loaders that fire for a pane, in order, when only `defined` exist.
function opened(pane, defined) {
  const calls = [];
  const context = { name: pane };
  for (const loader of defined) context[loader] = () => calls.push(loader);
  vm.createContext(context);
  vm.runInContext(loaderLines.join('\n'), context);
  return calls;
}

const EXPECTED = {
  radio: ['loadRadioStatus', 'loadMusicGraph', 'loadSonic', 'loadRadioOutcomes'],
  lastfm: ['loadLastFmScrobbling', 'loadLastFmAccount'],
  mixes: ['loadRadioKeyState'],
  listenbrainz: ['loadListenBrainzListeners'],
  soulseek: ['refreshStatus', 'loadSharing'],
  spotiflac: ['refreshStatus', 'syncAsianScriptsHold', 'loadMornyeNow'],
  lidarr: ['refreshStatus'],
  checks: ['loadAcoustIdLink'],
  search: ['loadOutsideMusicSource'],
};

test('the loader lines are found and name the loaders they guard', () => {
  atLeast('loader lines in activateTab', loaderLines, 15);
  atLeast('loader names in activateTab', loaderNames, 15);
  for (const loader of Object.values(EXPECTED).flat()) assert.ok(loaderNames.includes(loader), `${loader} is guarded in activateTab`);
});

test('each pane loads what its page shows, and Radio no longer waits on Last.fm', () => {
  for (const [pane, loaders] of Object.entries(EXPECTED)) {
    assert.deepEqual(opened(pane, loaderNames), loaders, `opening ${pane}`);
  }
});

test('a loader a later card has not written yet is skipped, not called', () => {
  for (const pane of Object.keys(EXPECTED)) {
    assert.deepEqual(opened(pane, []), [], `opening ${pane} with no loader defined`);
  }
});

test('settings loading no longer reads the radio status for every page', () => {
  assert.equal(/\bloadRadioStatus\(\)/.test(sliceFunction('async function loadSettings()')), false);
});
