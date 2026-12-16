// What the Devices popover offers for each device, and the words it uses (connect-ui.js):
//   node --test octo/wwwroot/player/tests/connect-ui.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const sandbox = { window: {} };
vm.createContext(sandbox);
vm.runInContext(readFileSync(new URL('../connect-ui.js', import.meta.url), 'utf8'), sandbox);
const U = sandbox.window.OctoConnectUi;

const ctx = (extra = {}) => ({ selfId: 'me', activeId: null, selfPlaying: false, targetId: null, ...extra });

test('a device already playing is controlled, an idle one takes the music, and this browser takes it back', () => {
  assert.equal(U.rowChoice({ deviceId: 'pc', playing: true }, ctx({ activeId: 'pc' })).primary, 'control');
  const idle = U.rowChoice({ deviceId: 'tv', name: 'Living room', playing: false }, ctx({ activeId: 'pc' }));
  assert.equal(idle.primary, 'moveThere');
  assert.equal(idle.hint, 'Move playback to Living room');
  assert.equal(U.rowChoice({ deviceId: 'me' }, ctx({ activeId: 'pc' })).primary, 'moveHere');
  assert.equal(U.rowChoice({ deviceId: 'me' }, ctx({ targetId: 'pc' })).primary, 'moveHere');
  assert.equal(U.rowChoice({ deviceId: 'me' }, ctx({ activeId: 'me', selfPlaying: true })).primary, 'none');
});

test('a paused device with a song is controlled, and only an empty device takes the music', () => {
  const paused = { deviceId: 'pc', playing: false, current: { title: 'Song' } };
  assert.equal(U.rowChoice(paused, ctx({ activeId: 'pc' })).primary, 'control');
  assert.equal(U.rowChoice(paused, ctx({ activeId: 'pc', selfLoaded: true })).primary, 'choose');
  assert.equal(U.rowChoice({ deviceId: 'tv', playing: false }, ctx({ selfLoaded: true })).primary, 'moveThere');
  assert.doesNotMatch(U.moveWords('already_there', 'PC', 'Me'), /already playing/);
});

test('two devices playing at once ask which is meant; a reconnecting device offers nothing', () => {
  assert.equal(U.rowChoice({ deviceId: 'pc', playing: true }, ctx({ selfPlaying: true })).primary, 'choose');
  assert.equal(U.rowChoice({ deviceId: 'pc', online: false, playing: true }, ctx()).primary, 'none');
  assert.equal(U.rowChoice({ deviceId: 'pc', playing: true }, ctx({ targetId: 'pc' })).hint, 'Controlling');
});

test('the popover has four states: off, offline, alone and with devices', () => {
  const view = { selfDeviceId: 'me', activeDeviceId: 'pc', devices: [{ deviceId: 'me' }, { deviceId: 'pc', name: 'PC' }] };
  assert.equal(U.deviceState(view, { enabled: false }, 'online', 'B').kind, 'disabled');
  assert.equal(U.deviceState(view, { enabled: true }, 'offline', 'B').kind, 'offline');
  assert.equal(U.deviceState(view, { enabled: true }, 'connecting', 'B').connecting, true);
  assert.equal(U.deviceState({ ...view, devices: [{ deviceId: 'me' }] }, { enabled: true }, 'online', 'B').kind, 'alone');
  const full = U.deviceState(view, { enabled: true }, 'online', 'B');
  assert.equal(full.kind, 'devices');
  assert.equal(full.active.name, 'PC');
});

test('each answer to a move has its own plain words', () => {
  assert.equal(U.moveWords('target_unresponsive', 'Phone', 'PC'), "Phone didn't respond. It may be asleep or offline.");
  assert.equal(U.moveWords('all_tracks_local', 'Phone', 'PC'), "These songs are only on PC, so they can't play on Phone.");
  assert.match(U.moveWords('autoplay_blocked', 'Kitchen', 'PC'), /needs a click before it plays/);
  assert.equal(U.moveWords('something_new', 'Phone', 'PC'), "Playback couldn't move to Phone.");
  assert.equal(U.commandWords('stale_revision', 'PC'), 'Queue updated on PC. Try again.');
  assert.equal(U.commandWords('timeout', 'PC'), "PC didn't respond. It may be asleep or offline.");
  for (const code of ['target_unresponsive', 'target_offline', 'all_tracks_local', 'outside_music_disabled', 'radio_not_transferable', 'transfer_expired']) {
    assert.doesNotMatch(U.moveWords(code, 'A', 'B'), /[—–]/);
  }
});

test('a row says what plays there, paused or reconnecting', () => {
  assert.equal(U.subtitleOf({ online: false }), 'Reconnecting…');
  assert.equal(U.subtitleOf({ playing: true, current: { title: 'Song', artist: 'Band' } }), 'Song · Band');
  assert.equal(U.subtitleOf({ playing: false, current: { title: 'Song', artist: 'Band' } }), 'Paused · Song · Band');
  assert.equal(U.subtitleOf({ playing: true, current: { kind: 'radio', stationName: 'Jazz FM' } }), 'Jazz FM');
  assert.equal(U.subtitleOf({}), 'Idle');
});
