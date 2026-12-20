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
  assert.equal(U.rowChoice(paused, ctx({ activeId: 'pc' })).hint, 'Control');
  assert.equal(U.rowChoice({ deviceId: 'tv', playing: false }, ctx()).primary, 'moveThere');
  assert.doesNotMatch(U.moveWords('already_there', 'PC', 'Me'), /already playing/);
});

test('two devices playing at once ask which is meant; a reconnecting device offers nothing', () => {
  assert.equal(U.rowChoice({ deviceId: 'pc', playing: true }, ctx({ selfPlaying: true })).primary, 'choose');
  assert.equal(U.rowChoice({ deviceId: 'pc', online: false, playing: true }, ctx()).primary, 'none');
  assert.equal(U.rowChoice({ deviceId: 'pc', playing: true }, ctx({ targetId: 'pc' })).hint, 'Controlling');
});

test('the two-button choice shows only while both this browser and the other device play', () => {
  const playing = { deviceId: 'pc', playing: true, current: { title: 'Song' } };
  const paused = { deviceId: 'pc', playing: false, current: { title: 'Song' } };
  assert.equal(U.rowChoice(playing, ctx({ activeId: 'pc', selfPlaying: true })).primary, 'choose');
  assert.equal(U.rowChoice(playing, ctx({ activeId: 'pc', selfPlaying: false })).primary, 'control');
  assert.equal(U.rowChoice(paused, ctx({ activeId: 'me', selfPlaying: true })).primary, 'control');
  assert.equal(U.rowChoice(paused, ctx({ activeId: 'pc', selfPlaying: false })).primary, 'control');
});

function uiHarness({ local = {}, devices = [], activeId = null, targetId = null, hidden = false } = {}) {
  const transfers = [];
  const toasts = [];
  const listeners = {};
  const doc = {
    hidden,
    activeElement: null,
    body: { classList: { toggle() {} } },
    getElementById: () => null,
    addEventListener: (name, fn) => { (listeners[name] ||= []).push(fn); },
  };
  const view = { selfDeviceId: 'me', activeDeviceId: activeId, devices: [{ deviceId: 'me', name: 'Me' }, ...devices] };
  let target = targetId;
  const remote = {
    targetId: () => target,
    device: () => view.devices.find(d => d.deviceId === target) || null,
    control: id => { target = id || null; },
    release: () => { target = null; },
    snapshot: () => null,
  };
  const connect = {
    getView: () => view,
    getStatus: () => 'online',
    transfer: async (to, opts) => { transfers.push({ to, from: opts.fromDeviceId }); return { ok: true }; },
  };
  const ui = U.createConnectUi({
    doc,
    connect,
    remote,
    identity: { name: 'Me' },
    getSettings: () => ({ enabled: true }),
    localSnapshot: () => ({ playing: false, ...local }),
    supported: () => true,
    signedIn: () => true,
    renderChrome() {},
    renderTick() {},
    toast: (text, kind, opts) => toasts.push({ text, kind, opts }),
    esc: s => String(s),
    timers: { setTimeout: () => 0, clearTimeout() {}, setInterval: () => 0, clearInterval() {} },
  });
  const show = () => { doc.hidden = false; for (const fn of listeners.visibilitychange || []) fn(); };
  return { ui, transfers, toasts, remote, doc, show };
}

test('moving music to a device sends this browser\'s music only while it plays here', async () => {
  const paused = uiHarness({ local: { track: { id: 'a' } }, activeId: 'pc', devices: [{ deviceId: 'pc', name: 'PC', playing: true }, { deviceId: 'tv', name: 'TV' }] });
  paused.ui.act('moveThere', 'tv');
  await Promise.resolve();
  assert.deepEqual(paused.transfers, [{ to: 'tv', from: 'pc' }]);

  const playing = uiHarness({ local: { playing: true, track: { id: 'a' } }, activeId: 'me', devices: [{ deviceId: 'pc', name: 'PC', playing: true }] });
  playing.ui.act('moveThere', 'pc');
  await Promise.resolve();
  assert.deepEqual(playing.transfers, [{ to: 'pc', from: 'me' }]);
});

test('when music moves away, this browser controls the device it went to and says so once it is looked at', () => {
  const h = uiHarness({ hidden: true, activeId: 'pc', devices: [{ deviceId: 'pc', name: 'PC', playing: true }] });
  h.ui.notice('Playback moved to PC', { kind: 'moved', byDeviceName: 'PC', byDeviceId: 'pc' });
  assert.equal(h.remote.targetId(), 'pc');
  assert.equal(h.toasts.length, 0, 'nothing shows while the tab is hidden');
  h.ui.bind();
  h.show();
  assert.equal(h.toasts.length, 1);
  assert.equal(h.toasts[0].text, 'Playback moved to PC');
  assert.equal(h.toasts[0].opts.mark, 'device');
});

test('a pause because another device started its own music does not take control of it', () => {
  const h = uiHarness({ activeId: 'pc', devices: [{ deviceId: 'pc', name: 'PC', playing: true }] });
  h.ui.notice('Paused here. PC started playing', { kind: 'elsewhere', byDeviceName: 'PC' });
  assert.equal(h.remote.targetId(), null);
  assert.equal(h.toasts[0].text, 'Paused here. PC started playing');
});

test('a move started here reports once and does not also say the music moved away', async () => {
  const h = uiHarness({ local: { playing: true }, activeId: 'me', devices: [{ deviceId: 'pc', name: 'PC' }] });
  h.ui.move('pc', 'me');
  h.ui.notice('Playback moved to PC', { kind: 'moved', byDeviceName: 'PC', byDeviceId: 'pc' });
  await new Promise(r => setTimeout(r, 0));
  assert.deepEqual(h.toasts.map(t => t.text), ['Playing on PC']);
  assert.equal(h.remote.targetId(), 'pc');
});

test('the volume slider names the device it changes and its level while controlling', () => {
  assert.deepEqual({ ...U.volumeWords('PC', 0.45) }, { label: 'PC volume', value: '45%', readout: 'PC · 45%' });
  assert.equal(U.volumeWords('PC', 0.45, true).readout, 'PC · Muted');
  assert.deepEqual({ ...U.volumeWords('', 0.8) }, { label: 'Volume', value: '80%', readout: '' });
});

test('every row that can act shows its action as a chip, with the device\'s own icon', () => {
  assert.deepEqual(Array.from(U.chipsFor({ primary: 'control', hint: 'Control' }), c => c[0]), ['control']);
  assert.deepEqual(Array.from(U.chipsFor({ primary: 'moveHere', hint: 'Move playback here' }), c => c[1]), ['Move playback here']);
  assert.deepEqual(Array.from(U.chipsFor({ primary: 'choose' }), c => [c[0], c[2]]), [['control', true], ['moveThere', false]]);
  assert.equal(U.chipsFor({ primary: 'none', hint: 'Playing here' }).length, 0);
  assert.equal(U.platformIcon('web'), 'pi-globe');
  assert.equal(U.platformIcon('desktop'), 'pi-monitor');
  assert.equal(U.platformIcon('android'), 'pi-phone');
  assert.equal(U.platformIcon('ios'), 'pi-phone');
  assert.equal(U.platformIcon('speaker'), 'pi-volume');
  assert.equal(U.platformIcon(undefined), 'pi-device');

  const h = uiHarness({ activeId: 'pc', devices: [{ deviceId: 'pc', name: 'PC', platform: 'desktop', playing: true, current: { title: 'Song' } }] });
  const html = h.ui.popoverHtml();
  assert.match(html, /<button[^>]*class="connect-chip"[^>]*data-connect-act="moveHere"[^>]*>Move playback here<\/button>/);
  assert.match(html, /<button[^>]*class="connect-chip"[^>]*data-connect-act="control"[^>]*data-device="pc"[^>]*>Control<\/button>/);
  assert.match(html, /#pi-globe/);
  assert.match(html, /#pi-monitor/);
  assert.match(html, /<span class="connect-row-name">Me<span class="connect-badge">This browser<\/span>/);
  assert.doesNotMatch(html, /<button[^>]*class="connect-row/);
});

test('queue notes for another device name it, carry the device mark and end without a period', () => {
  const there = U.onDeviceNote('PC', { track: { id: 'a' } });
  assert.equal(`Playing 4 songs next${there.end}`, 'Playing 4 songs next on PC');
  assert.equal(there.opts.mark, 'device');
  assert.equal(there.opts.showArt, false);
  assert.equal(there.opts.track, undefined, 'the device mark shows, not the song art');
  const here = U.onDeviceNote('', { track: { id: 'a' } });
  assert.equal(`Playing 4 songs next${here.end}`, 'Playing 4 songs next.');
  assert.equal(here.opts.mark, undefined);
});

test('the controlling strip\'s x says Stop controlling, and only the ask strip\'s x dismisses', () => {
  const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');
  assert.match(html, /id="connect-banner-release" aria-label="Stop controlling" title="Stop controlling"/);
  assert.match(html, /id="connect-autoplay-dismiss" aria-label="Dismiss"/);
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
  assert.equal(U.commandWords('input_off', 'Octo'), "Octo isn't on a speaker yet. Play the Octo input in Music Assistant.");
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

test('Play separately toggles in Devices popover and Settings in sync, moves from active device, and keeps bar Play local', async () => {
  let settings = { enabled: true, pauseWhenElsewhere: true };
  let stopReason = '';
  let status = 'online';
  const transfers = [];
  const settingsCheckbox = { checked: false, dataset: { connectSet: 'playSeparately' }, addEventListener(name, fn) { this.onChange = fn; } };
  const enabledCheckbox = { checked: true, dataset: { connectSet: 'enabled' }, addEventListener() {} };
  const nestedRows = [{ hidden: false }, { hidden: false }];
  const settingsGroup = {
    dataset: {},
    querySelector: sel => (sel.includes('playSeparately') ? settingsCheckbox : sel.includes('enabled') ? enabledCheckbox : null),
    querySelectorAll: sel => (sel === '[data-connect-set]' ? [enabledCheckbox, settingsCheckbox] : nestedRows),
  };
  let placeCalls = 0;
  const pop = { hidden: false, innerHTML: '', classList: { remove() {} }, contains: () => false, querySelectorAll: () => [], hasAttribute: () => true, setAttribute() {}, focus() {}, offsetTop: 0, offsetHeight: 100, style: {} };
  const doc = {
    hidden: false,
    activeElement: null,
    body: { classList: { toggle() {} } },
    getElementById: id => (id === 'connect-settings' ? settingsGroup : id === 'connect-popover' ? pop : null),
    addEventListener() {},
  };
  let pcPlaying = true;
  const view = {
    selfDeviceId: 'me',
    activeDeviceId: 'pc',
    get devices() {
      return [
        { deviceId: 'me', name: 'Me', playing: true, current: { title: 'Local' } },
        { deviceId: 'pc', name: 'PC <1>', platform: 'desktop', playing: pcPlaying, current: { title: 'Remote' } },
      ];
    },
  };
  const ui = U.createConnectUi({
    doc,
    connect: {
      getView: () => view,
      getStatus: () => status,
      getStopReason: () => stopReason,
      transfer: async (to, opts) => { transfers.push({ to, from: opts.fromDeviceId }); return { ok: true }; },
    },
    remote: { targetId: () => null, device: () => null, control() {}, release() {}, snapshot: () => null },
    identity: { name: 'Me', customName: '', fallbackName: 'Me' },
    getSettings: () => settings,
    setSettings: next => { settings = next; },
    localSnapshot: () => ({ playing: true, track: { id: 't1' } }),
    offers: { offer: () => ({ kind: 'playing', place: { current: { trackId: 't1' } } }), earlier: () => [], startingHere: () => false },
    supported: () => true,
    signedIn: () => true,
    renderChrome() {},
    renderTick() {},
    toast() {},
    esc: s => String(s).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;'),
    clampPopover: () => { placeCalls += 1; },
    timers: { setTimeout: () => 0, clearTimeout() {}, setInterval: () => 0, clearInterval: {} },
  });

  // Default OFF: popover shows unchecked menuitemcheckbox, no Separate badge, bar Play can take offer.
  const offHtml = ui.popoverHtml();
  assert.match(offHtml, /role="menuitemcheckbox" aria-checked="false"[^>]*data-connect-act="toggleSeparate"/);
  assert.doesNotMatch(offHtml, /is-separate/);
  assert.equal(ui.offerTakesBarPlay('t1'), true);
  assert.match(ui.settingsHtml(), /Play separately/);
  assert.match(ui.settingsHtml(), /data-connect-set="playSeparately"/);

  // Toggling in popover flips pauseWhenElsewhere to false, keeps popover open, syncs Settings checkbox,
  // shows Separate badge and escaped dual-playing header, and stops bar Play from hijacking local play.
  ui.open({ closest: () => null }, false);
  const placesBefore = placeCalls;
  ui.act('toggleSeparate');
  assert.equal(settings.pauseWhenElsewhere, false);
  assert.equal(pop.hidden, false, 'toggling Play separately keeps popover open');
  assert.equal(settingsCheckbox.checked, true, 'Settings switch stays synced live');
  assert.equal(placeCalls, placesBefore + 1, 'renderPopover re-clamps placement');
  assert.equal(ui.offerTakesBarPlay('t1'), false, 'bottom-bar Play plays locally while Play separately is ON');
  assert.match(pop.innerHTML, /aria-checked="true"[^>]*data-connect-act="toggleSeparate"/);
  assert.match(pop.innerHTML, /class="connect-badge is-separate">Separate<\/span>/);
  assert.match(pop.innerHTML, /Playing here · Also on PC &lt;1&gt;/);

  // If active device is paused while this browser plays separately, header says Playing here (not Also on PC),
  // and this browser gets the active checkmark while paused PC does not.
  pcPlaying = false;
  const pausedHtml = ui.popoverHtml();
  assert.match(pausedHtml, /<span class="connect-head-title">Playing here<\/span>/);
  assert.match(pausedHtml, /connect-row is-active" role="group" aria-label="Me"/);
  assert.doesNotMatch(pausedHtml, /connect-row is-active" role="group" aria-label="PC/);
  pcPlaying = true;

  // Clicking Move playback here while both this browser and PC are playing pulls from PC (never self -> self).
  ui.act('moveHere');
  await Promise.resolve();
  assert.deepEqual(transfers, [{ to: 'me', from: 'pc' }]);

  // Settings checkbox includes aria-describedby and flips pauseWhenElsewhere back to true when unchecked.
  assert.match(ui.settingsHtml(), /aria-describedby="connect-set-separate-note"/);
  ui.bindSettings({ querySelector: () => settingsGroup });
  settingsCheckbox.checked = false;
  settingsCheckbox.onChange();
  assert.equal(settings.pauseWhenElsewhere, true);

  // Signed-out / revoked / disabled states hide the Play separately toggle.
  status = 'offline';
  stopReason = 'revoked';
  assert.doesNotMatch(ui.popoverHtml(), /data-connect-act="toggleSeparate"/);
  status = 'online';
  stopReason = '';
  settings = { enabled: false, pauseWhenElsewhere: true };
  assert.doesNotMatch(ui.popoverHtml(), /data-connect-act="toggleSeparate"/);
});

test('clicking Play separately does not bubble-close popover, releases remote control, updates trigger dot, and app.js wires storage + guards', () => {
  let settings = { enabled: true, pauseWhenElsewhere: true };
  let target = 'pc';
  const toasts = [];
  const docListeners = {};
  const popListeners = {};
  const dockClasses = new Set();
  const dockAttrs = {};
  const dockBtn = {
    hidden: false,
    dataset: {},
    classList: { toggle: (name, on) => (on ? dockClasses.add(name) : dockClasses.delete(name)) },
    setAttribute: (k, v) => { dockAttrs[k] = v; },
    addEventListener() {},
    closest: () => null,
  };
  const pop = {
    hidden: false,
    innerHTML: '',
    classList: { remove() {} },
    contains: () => false, // simulates detached ev.target after innerHTML rebuild!
    querySelectorAll: () => [],
    hasAttribute: () => true,
    setAttribute() {},
    focus() {},
    style: {},
    addEventListener: (name, fn) => { (popListeners[name] ||= []).push(fn); },
  };
  const doc = {
    hidden: false,
    activeElement: null,
    body: { classList: { toggle() {} } },
    getElementById: id => (id === 'connect-popover' ? pop : id === 'dock-devices-btn' ? dockBtn : null),
    addEventListener: (name, fn) => { (docListeners[name] ||= []).push(fn); },
  };
  const view = {
    selfDeviceId: 'me',
    activeDeviceId: 'me',
    devices: [
      { deviceId: 'me', name: 'Me', playing: true, current: { title: 'A' } },
      { deviceId: 'pc', name: 'PC', playing: true, current: { title: 'B' } },
    ],
  };
  const ui = U.createConnectUi({
    doc,
    connect: { getView: () => view, getStatus: () => 'online' },
    remote: {
      targetId: () => target,
      device: () => view.devices.find(d => d.deviceId === target) || null,
      control: id => { target = id; },
      release: () => { target = null; },
      snapshot: () => null,
    },
    identity: { name: 'Me', customName: '', fallbackName: 'Me' },
    getSettings: () => settings,
    setSettings: next => { settings = next; },
    localSnapshot: () => ({ playing: true }),
    supported: () => true,
    signedIn: () => true,
    renderChrome() {},
    renderTick() {},
    toast: text => toasts.push(text),
    esc: s => String(s),
    clampPopover() {},
    timers: { setTimeout: () => 0, clearTimeout() {}, setInterval: () => 0, clearInterval: () => {} },
  });
  ui.bind();
  ui.open(dockBtn, false);

  // Real bubbling click on toggleSeparate calls stopPropagation and survives onDocClick even when innerHTML detaches target.
  let stopped = false;
  const fakeBtn = { dataset: { connectAct: 'toggleSeparate', device: '' }, closest: sel => (sel === '[data-connect-act]' ? fakeBtn : null) };
  const ev = {
    target: fakeBtn,
    preventDefault() {},
    stopPropagation() { stopped = true; },
    composedPath: () => [fakeBtn, pop, doc],
  };
  for (const fn of popListeners.click || []) fn(ev);
  for (const fn of docListeners.click || []) fn(ev);

  assert.equal(stopped, true, 'onPopoverClick stops propagation');
  assert.equal(pop.hidden, false, 'popover stays open after real click on toggleSeparate');
  assert.equal(settings.pauseWhenElsewhere, false);
  assert.equal(target, null, 'turning Play separately ON releases active remote control');
  assert.match(toasts[0] || '', /Stopped controlling PC/);
  assert.equal(dockClasses.has('is-separate'), true, 'trigger button shows resting separate indicator');
  assert.match(dockAttrs['aria-label'] || '', /Playing separately/);
  assert.match(dockAttrs.title || '', /Playing separately/);

  // Explicit Control still works after Play separately is ON.
  ui.act('control', 'pc');
  assert.equal(target, 'pc');

  // Dual-playing header detects other playing device even when self is activeDeviceId.
  assert.match(ui.popoverHtml(), /Playing here · Also on PC/);

  // Guard: an active device with no current track does not offer dead Move playback here.
  assert.equal(U.rowChoice({ deviceId: 'me' }, ctx({ activeId: 'pc', activeHasMusic: false })).primary, 'none');

  // Guard: app.js binds cross-tab storage sync, guards keydown on open popover, and closes popover on modal/resize.
  const appSrc = readFileSync(new URL('../app.js', import.meta.url), 'utf8');
  assert.match(appSrc, /ev\?\.key !== connectKit\.SETTINGS_KEY/);
  assert.match(appSrc, /if \(typeof connectUi !== 'undefined' && connectUi\?\.isOpen\?\.\(\)\) return;/);
  assert.match(appSrc, /function openModal[\s\S]{0,240}connectUi\.close/);
});
