// Runs `syncAlbumHeartsWarning` and the list sync that calls it, and reads the warning's markup.
//
//   node --test "wwwroot/admin/tests/*.test.mjs"

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

const read = name => readFileSync(new URL(`../${name}`, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const source = read('admin.js');
const html = read('index.html');

function fn(name) {
  const start = source.search(new RegExp(`^(async )?function ${name}\\(`, 'm'));
  assert.ok(start >= 0, `function ${name} is in admin.js`);
  const end = source.indexOf('\n}\n', start);
  assert.ok(end > start, `function ${name} ends`);
  return source.slice(start, end + 3);
}

class FakeEvent {
  constructor(type) { this.type = type; }
}

function world({ steps, on, lidarr = {} }) {
  const warning = { hidden: true };
  const toggle = { checked: on };
  const help = { hidden: true, textContent: '' };
  const byId = {
    'album-on-song-warning': warning,
    'f-download-album-on-song-star': toggle,
    'f-heart-download-sources': { value: '', dispatchEvent() { return true; } },
    'heart-source-order-help': help,
  };
  const api = new Function('document', 'steps', 'Event', 'currentSettings', `
    let heartSourceSteps = steps;
    ${fn('lidarrKeepsAlbums')}
    ${fn('syncAlbumHeartsWarning')}
    ${fn('syncHeartSourceInput')}
    return { syncAlbumHeartsWarning, syncHeartSourceInput };
  `)({ getElementById: id => byId[id] ?? null }, steps, FakeEvent, { Lidarr: lidarr });
  return { ...api, warning, toggle, steps, help };
}

const step = (Source, AlbumEnabled, SongEnabled = true) => ({ Source, SongEnabled, AlbumEnabled });

test('the warning shows only while the switch is on and no row takes album hearts', () => {
  const none = [step('Soulseek', false), step('Mornye', false), step('YouTube', false), step('Lidarr', false)];
  const some = [step('Soulseek', false), step('Mornye', false), step('YouTube', false), step('Lidarr', true)];

  const shown = world({ steps: none, on: true });
  shown.syncAlbumHeartsWarning();
  assert.equal(shown.warning.hidden, false);

  const taken = world({ steps: some, on: true });
  taken.syncAlbumHeartsWarning();
  assert.equal(taken.warning.hidden, true);

  const off = world({ steps: none, on: false });
  off.syncAlbumHeartsWarning();
  assert.equal(off.warning.hidden, true);

  const offAndTaken = world({ steps: some, on: false });
  offAndTaken.syncAlbumHeartsWarning();
  assert.equal(offAndTaken.warning.hidden, true);
});

test('a source a person turns album hearts on for, or the switch itself, flips the warning', () => {
  const w = world({ steps: [step('Soulseek', false), step('YouTube', false)], on: true });
  w.syncAlbumHeartsWarning();
  assert.equal(w.warning.hidden, false);

  w.steps[1].AlbumEnabled = true;
  w.syncHeartSourceInput();
  assert.equal(w.warning.hidden, true, 'the list sync re-checks it');

  w.steps[1].AlbumEnabled = false;
  w.syncHeartSourceInput();
  assert.equal(w.warning.hidden, false);

  w.toggle.checked = false;
  w.syncAlbumHeartsWarning();
  assert.equal(w.warning.hidden, true, 'the switch turned off hides it');
});

test('an unknown source row that takes album hearts counts as a source on screen', () => {
  const w = world({ steps: [step('Soulseek', false), { ...step('Napster', true), unknown: true }], on: true });
  w.syncAlbumHeartsWarning();
  assert.equal(w.warning.hidden, true);
});

test('the warning is a status line under the switch, hidden at first, and the page re-checks it at load, undo and the switch', () => {
  const warning = '<div class="set-info-d field-warn album-warning" id="album-on-song-warning" role="status" hidden>No source takes album hearts. Turn on Album hearts for a source above.</div>';
  assert.equal(html.split(warning).length - 1, 1, 'the warning is in index.html once, word for word');
  const at = html.indexOf(warning);
  const input = html.indexOf('id="f-download-album-on-song-star"');
  assert.ok(input > at, 'the warning sits above the switch of its own row');
  assert.equal(html.lastIndexOf('<div class="set-row', at), html.lastIndexOf('<div class="set-row', input), 'both are in one row');
  assert.doesNotMatch(html, /at least one needs album hearts on/);

  assert.ok(fn('loadSettings').includes('syncAlbumHeartsWarning();'));
  assert.ok(fn('revertForm').includes('syncAlbumHeartsWarning();'));
  assert.ok(fn('syncHeartSourceInput').includes('syncAlbumHeartsWarning();'));
  assert.ok(source.includes("document.getElementById('f-download-album-on-song-star')?.addEventListener('change', syncAlbumHeartsWarning);"));
});

test('with hearted albums left to Lidarr, Lidarr gets the album and nothing is warned about', () => {
  const lidarr = { KeepsAlbums: true, BaseUrl: 'http://lidarr:8686', ApiKey: 'k' };
  const shown = world({ steps: [step('YouTube', false)], on: true, lidarr });
  shown.syncAlbumHeartsWarning();
  assert.equal(shown.warning.hidden, true);
  const unset = world({ steps: [step('YouTube', false)], on: true, lidarr: { KeepsAlbums: true } });
  unset.syncAlbumHeartsWarning();
  assert.equal(unset.warning.hidden, false);

  const allOff = world({
    steps: [step('Soulseek', false, false), step('YouTube', false, false)],
    on: true,
    lidarr,
  });
  allOff.syncHeartSourceInput();
  assert.equal(allOff.warning.hidden, true);
  assert.equal(allOff.help.hidden, true);
});
