// Live radio in the engine: connecting, playing, paused and failed are told apart, one station that
// fails says so once, and a station the person already left says nothing.
//   node --test wwwroot/player/tests/live-radio.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const read = name => readFileSync(new URL(`../${name}`, import.meta.url), 'utf8');

function audioEl() {
  const listeners = new Map();
  const tries = [];
  return {
    tries,
    src: '',
    paused: true,
    readyState: 0,
    volume: 1,
    addEventListener: (type, fn) => listeners.set(type, [...(listeners.get(type) || []), fn]),
    removeAttribute() {},
    load() {},
    emit(type) { for (const fn of listeners.get(type) || []) fn(); },
    play() {
      this.paused = false;
      this.emit('play');
      return new Promise((resolve, reject) => tries.push({ resolve, reject }));
    },
    pause() {
      if (this.paused) return;
      this.paused = true;
      this.emit('pause');
    },
  };
}

function player(options = {}) {
  const sandbox = { window: {}, setTimeout, clearTimeout, setInterval, clearInterval, URL, URLSearchParams, Date };
  vm.createContext(sandbox);
  for (const file of ['prefs.js', 'radio_mix.js', 'engine.js']) vm.runInContext(read(file), sandbox, { filename: file });
  const radio = audioEl();
  const errors = [];
  const engine = sandbox.window.OctoPlayerEngine.createEngine({
    audio: audioEl(),
    audioB: audioEl(),
    radioAudio: radio,
    client: { isSignedIn: () => false, getQuality: () => ({ key: 'original' }) },
    onError: message => errors.push(message),
    ...options,
  });
  const look = () => {
    const { playing, loading, radioFailed } = engine.getSnapshot();
    return { playing, loading, failed: radioFailed };
  };
  return { engine, radio, errors, look };
}

const A = { name: 'Northern Night', streamUrl: 'https://a.test/live' };
const B = { name: 'Harbor FM', streamUrl: 'https://b.test/live' };
const tick = () => new Promise(resolve => setImmediate(resolve));

test('a station is connecting until sound arrives, then playing, then paused', () => {
  const { engine, radio, look } = player();
  engine.playRadio(A);
  assert.deepEqual([look().loading, look().failed], [true, false]);
  radio.readyState = 4;
  radio.emit('playing');
  assert.deepEqual(look(), { playing: true, loading: false, failed: false });
  engine.togglePlay();
  assert.deepEqual(look(), { playing: false, loading: false, failed: false });
  assert.equal(radio.tries.length, 1);
  engine.togglePlay();
  assert.equal(radio.tries.length, 2);
});

test('a station that fails says so once, and Play tunes in again', async () => {
  const { engine, radio, errors, look } = player();
  engine.playRadio(A);
  radio.emit('error');
  radio.tries[0].reject(Object.assign(new Error('x'), { name: 'NotSupportedError' }));
  await tick();
  assert.deepEqual(errors, ['Could not tune in to Northern Night.']);
  assert.deepEqual(look(), { playing: false, loading: false, failed: true });
  engine.togglePlay();
  assert.equal(radio.tries.length, 2);
  assert.deepEqual([look().loading, look().failed], [true, false]);
});

test('leaving a station that is still connecting never blames it', async () => {
  const { engine, radio, errors, look } = player();
  engine.playRadio(A);
  engine.playRadio(B);
  radio.tries[0].reject(new Error('late'));
  await tick();
  assert.deepEqual(errors, []);
  assert.equal(engine.getSnapshot().activeRadio.name, 'Harbor FM');
  assert.equal(look().loading, true);
  engine.togglePlay();
  radio.tries[1].reject(Object.assign(new Error('paused'), { name: 'AbortError' }));
  await tick();
  assert.deepEqual(errors, [], 'stopping it while it connects is no failure either');
  assert.deepEqual(look(), { playing: false, loading: false, failed: false });
});

test('a station that never answers is given up on, with one message', async () => {
  const { engine, errors, look } = player({ radioConnectMs: 5 });
  engine.playRadio(A);
  await new Promise(resolve => setTimeout(resolve, 60));
  assert.deepEqual(errors, ["Could not tune in to Northern Night. It isn't answering."]);
  assert.equal(look().failed, true);
});
