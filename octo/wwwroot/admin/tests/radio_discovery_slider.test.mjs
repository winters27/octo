// Verifies the Radio discovery slider block in admin.js, numeric patch/dirty parsing for
// range inputs, and the index.html markup for LastFm.DiscoveryPercent.
//
//   node --test octo/wwwroot/admin/tests/radio_discovery_slider.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8').replace(/\r\n/g, '\n');

function between(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} .. ${to} is in admin.js`);
  return source.slice(start, end);
}

const SLIDER_BLOCK = between('// ── Radio discovery slider ──', '// ── end Radio discovery slider ──');
const COLLECT_BLOCK = between('function collectPatch(form) {', '\n}\n') + '\n}\n';
const DIRTY_BLOCK = between('function isFieldDirty(el) {', '\n}\n') + '\n}\n';

function makeElement(extra = {}) {
  const listeners = new Map();
  const classes = new Set();
  const attrs = new Map();
  return {
    value: '',
    textContent: '',
    disabled: false,
    dataset: {},
    classList: {
      toggle(name, force) {
        if (force) classes.add(name);
        else classes.delete(name);
      },
      contains(name) {
        return classes.has(name);
      },
    },
    setAttribute(name, val) {
      attrs.set(name, String(val));
    },
    getAttribute(name) {
      return attrs.get(name) ?? null;
    },
    hasAttribute(name) {
      return attrs.has(name);
    },
    addEventListener(type, fn) {
      const list = listeners.get(type) || [];
      list.push(fn);
      listeners.set(type, list);
    },
    dispatchEvent(event) {
      const list = listeners.get(event.type) || [];
      for (const fn of list) fn(event);
    },
    closest: () => null,
    ...extra,
  };
}

function loadHarness(initialValue = '50') {
  const pills = [0, 50, 75, 100].map(pct =>
    makeElement({ dataset: { discoveryPill: String(pct) } }),
  );
  const wrap = {
    querySelectorAll: sel => (sel === '[data-discovery-pill]' ? pills : []),
  };
  const slider = makeElement({
    id: 'f-lastfm-discovery-percent',
    name: 'LastFm.DiscoveryPercent',
    type: 'range',
    value: String(initialValue),
    dataset: { number: 'true' },
    closest: sel => (sel === '.discovery-slider-wrap' ? wrap : null),
  });
  const badge = makeElement({ id: 'discovery-percent-value' });
  const ratio = makeElement({ id: 'discovery-ratio-copy' });
  const byId = {
    'f-lastfm-discovery-percent': slider,
    'discovery-percent-value': badge,
    'discovery-ratio-copy': ratio,
  };
  let inputEvents = 0;
  let changeEvents = 0;
  slider.addEventListener('input', () => {
    inputEvents += 1;
  });
  slider.addEventListener('change', () => {
    changeEvents += 1;
  });

  const context = {
    Event: class {
      constructor(type, opts = {}) {
        this.type = type;
        this.bubbles = Boolean(opts.bubbles);
      }
    },
    currentSettings: { LastFm: { DiscoveryPercent: Number(initialValue) } },
    document: {
      getElementById: id => byId[id] ?? null,
      querySelector: sel => (sel === '#f-lastfm-discovery-percent' ? slider : null),
      querySelectorAll: sel => (sel === '[data-discovery-pill]' ? pills : []),
    },
  };
  vm.createContext(context);
  vm.runInContext(`${SLIDER_BLOCK}\n${COLLECT_BLOCK}\n${DIRTY_BLOCK}`, context);
  context.syncDiscoverySlider();
  return {
    context,
    slider,
    badge,
    ratio,
    pills,
    getInputEvents: () => inputEvents,
    getChangeEvents: () => changeEvents,
  };
}

test('saved non-multiples-of-5 load without snapping, and user drag snaps to 5%', () => {
  const { context, slider, badge, ratio, pills } = loadHarness('37');
  assert.equal(slider.value, '37');
  assert.equal(badge.textContent, '37%');
  assert.equal(ratio.textContent, 'About 1 of every 3 songs will be new to the listener');
  assert.ok(pills.every(p => !p.classList.contains('active')));

  slider.value = '63';
  slider.dispatchEvent({ type: 'input' });
  assert.equal(slider.value, '65');
  assert.equal(badge.textContent, '65%');
  assert.equal(ratio.textContent, 'About 2 of every 3 songs will be new to the listener');

  assert.equal(context.discoveryRatioCopy(0), 'Only familiar songs');
  assert.equal(context.discoveryRatioCopy(5), 'About 1 of every 20 songs will be new to the listener');
  assert.equal(context.discoveryRatioCopy(45), 'Just under half of the songs will be new to the listener');
  assert.equal(context.discoveryRatioCopy(55), 'Just over half of the songs will be new to the listener');
  assert.equal(context.discoveryRatioCopy(95), 'Almost all songs will be new to the listener');
  assert.equal(context.discoveryRatioCopy(100), 'Only songs new to the listener');
});

test('keyboard arrows step cleanly from non-multiples-of-5 without deadlocking', () => {
  const { slider, badge, getInputEvents, getChangeEvents } = loadHarness('37');
  let prevented = 0;
  const fireKey = key => {
    slider.dispatchEvent({
      type: 'keydown',
      key,
      preventDefault() {
        prevented += 1;
      },
    });
  };

  fireKey('ArrowRight');
  assert.equal(slider.value, '40');
  assert.equal(badge.textContent, '40%');

  fireKey('ArrowLeft');
  assert.equal(slider.value, '35');

  fireKey('ArrowLeft');
  assert.equal(slider.value, '30');

  slider.value = '37';
  fireKey('ArrowLeft');
  assert.equal(slider.value, '35');

  fireKey('PageUp');
  assert.equal(slider.value, '45');

  fireKey('PageDown');
  assert.equal(slider.value, '35');

  fireKey('End');
  assert.equal(slider.value, '100');

  fireKey('Home');
  assert.equal(slider.value, '0');
  assert.equal(prevented, 8);
  assert.equal(getInputEvents(), 8);
  assert.equal(getChangeEvents(), 8);
});

test('preset pills update slider, emit input + change, and obey disabled state', () => {
  const { slider, badge, ratio, pills, getInputEvents, getChangeEvents } = loadHarness('50');
  assert.equal(pills[1].classList.contains('active'), true);
  assert.equal(ratio.textContent, 'About 1 of every 2 songs will be new to the listener');

  pills[2].dispatchEvent({ type: 'click' });
  assert.equal(slider.value, '75');
  assert.equal(badge.textContent, '75%');
  assert.equal(pills[2].classList.contains('active'), true);
  assert.equal(pills[1].classList.contains('active'), false);
  assert.equal(ratio.textContent, 'About 3 of every 4 songs will be new to the listener');
  assert.equal(getInputEvents(), 1);
  assert.equal(getChangeEvents(), 1);

  slider.disabled = true;
  pills[3].dispatchEvent({ type: 'click' });
  assert.equal(slider.value, '75', 'disabled slider must ignore pill clicks');
});

test('collectPatch and isFieldDirty serialize range input as numeric JSON', () => {
  const { context, slider } = loadHarness('50');
  const form = { querySelectorAll: () => [slider] };

  assert.equal(context.isFieldDirty(slider), false);
  slider.value = '75';
  assert.equal(context.isFieldDirty(slider), true);

  const { patch, invalid } = context.collectPatch(form);
  assert.equal(invalid, null);
  assert.strictEqual(patch.LastFm.DiscoveryPercent, 75);

  const bareRange = makeElement({
    name: 'LastFm.DiscoveryPercent',
    type: 'range',
    value: '75',
    dataset: {},
  });
  assert.equal(context.isFieldDirty(bareRange), true);
  bareRange.value = '50';
  assert.equal(context.isFieldDirty(bareRange), false);
  bareRange.value = '75';
  const bareOut = context.collectPatch({ querySelectorAll: () => [bareRange] });
  assert.equal(bareOut.invalid, null);
  assert.strictEqual(bareOut.patch.LastFm.DiscoveryPercent, 75);
});

test('index.html uses step=1 range input with value=35, discovery-value badge, and data-held-too pills', () => {
  assert.match(
    html,
    /<span class="discovery-value" id="discovery-percent-value">35%<\/span>/,
  );
  assert.match(
    html,
    /<input[^>]*name="LastFm\.DiscoveryPercent"[^>]*type="range"[^>]*min="0"[^>]*max="100"[^>]*step="1"[^>]*value="35"[^>]*data-number="true"/,
  );
  const pillMatches = [...html.matchAll(/<button[^>]*data-discovery-pill="(\d+)"[^>]*>/g)];
  assert.deepEqual(
    pillMatches.map(m => Number(m[1])),
    [0, 50, 75, 100],
  );
  for (const match of pillMatches) {
    assert.match(match[0], /\bdata-held-too\b/);
  }
});
