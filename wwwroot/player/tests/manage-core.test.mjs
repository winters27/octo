// Library tools pure parts (manage-core.js):
//   node --test octo/wwwroot/player/tests/manage-core.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8');

const sandbox = {
  window: {},
  TextEncoder,
  TextDecoder,
  URLSearchParams,
  AbortController,
  setTimeout,
  clearTimeout,
};
vm.createContext(sandbox);
vm.runInContext(read('../subsonic.js'), sandbox);
vm.runInContext(read('../manage-core.js'), sandbox);
const Core = sandbox.window.OctoManageCore;
const Sub = sandbox.window.OctoSubsonic;

// Values made inside the sandbox carry its own Array and Object, so compare plain copies
const plain = v => (v === undefined ? v : JSON.parse(JSON.stringify(v)));
const deepEqual = (actual, expected, message) => assert.deepEqual(plain(actual), plain(expected), message);
const ids = (n, prefix = 's') => Array.from({ length: n }, (_, i) => `${prefix}${String(i).padStart(6, '0')}`);

// ── player capabilities ─────────────────────────────────────────────
test('capabilities: Octo mode and canManage come from the extension list and the profile', () => {
  const ext = names => names.map(name => ({ name, versions: [1] }));
  const admin = { adminRole: true };
  const listener = { adminRole: false };

  const full = Core.readCapabilities({ extensions: ext(['octoLibrary', 'octoManage', 'octoWanted']), profile: admin });
  deepEqual(plain(full), { state: 'ok', octoMode: true, canManage: true, hasWanted: true, isAdmin: true });

  const asListener = Core.readCapabilities({ extensions: ext(['octoLibrary', 'octoWanted']), profile: listener });
  assert.equal(asListener.octoMode, true);
  assert.equal(asListener.canManage, false);

  const adminWithoutManage = Core.readCapabilities({ extensions: ext(['octoLibrary']), profile: admin });
  assert.equal(adminWithoutManage.canManage, false, 'octoManage missing means no tools');

  const navidrome = Core.readCapabilities({ extensions: ext(['octoWanted', 'songLyrics']), profile: admin });
  assert.equal(navidrome.state, 'ok');
  assert.equal(navidrome.octoMode, false);
  assert.equal(navidrome.hasWanted, true);

  const failed = Core.readCapabilities({ failed: true, profile: admin });
  assert.equal(failed.state, 'unknown');
  assert.equal(failed.octoMode, false);
  assert.equal(failed.canManage, false);

  const noProfile = Core.readCapabilities({ extensions: ext(['octoLibrary', 'octoManage']), profile: null });
  assert.equal(noProfile.state, 'unknown', 'a failed getUser is unknown too');
});

test('capability gate: a slow load never blocks start, ready waits, reset drops a late answer', async () => {
  let release;
  const loads = [];
  const gate = Core.createCapabilityGate(() => new Promise(resolve => {
    loads.push(resolve);
    release = resolve;
  }));
  const started = gate.start();
  assert.equal(gate.status(), 'loading', 'start returns at once while the load is out');
  let readyValue = null;
  const waiting = gate.ready().then(v => { readyValue = v; });
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(readyValue, null, 'Library surfaces wait on ready()');
  release({ extensions: [{ name: 'octoLibrary' }, { name: 'octoManage' }], profile: { adminRole: true } });
  await started;
  await waiting;
  assert.equal(readyValue.canManage, true);

  // Sign out while a second load is out; its late answer (an admin) must not land
  gate.start();
  await Promise.resolve();
  gate.reset();
  assert.equal(gate.current().state, 'none');
  loads[loads.length - 1]({ extensions: [{ name: 'octoLibrary' }, { name: 'octoManage' }], profile: { adminRole: true } });
  await new Promise(r => setTimeout(r, 0));
  assert.equal(gate.current().state, 'none', 'stale admin answer dropped after sign-out');
  assert.equal(gate.current().canManage, false);
});

test('capability gate: a failed load is unknown, never Navidrome mode', async () => {
  const gate = Core.createCapabilityGate(() => Promise.reject(new Error('timeout')));
  await gate.start();
  const caps = await gate.ready();
  assert.equal(caps.state, 'unknown');
});

// ── player routes and hash ──────────────────────────────────────────
test('list state round trips through base64url with UTF-8 text', () => {
  const state = { v: 1, view: 'table', text: 'Beyoncé 東京 \u{1F3B5}', chips: ['loved'], rules: null, sort: '-year,title', cols: ['title', 'artist'] };
  const encoded = Core.encodeState(state);
  assert.match(encoded, /^[A-Za-z0-9_-]+$/, 'no +, / or = in the address');
  const back = Core.decodeState(encoded);
  assert.equal(back.ok, true);
  deepEqual(plain(back.value), state);
});

test('a malformed filter in the address answers the words instead of throwing', () => {
  for (const bad of ['!!!', 'a', Core.bytesToBase64Url(Uint8Array.from([0xff, 0xfe, 0xfd])), Core.encodeState([1, 2])]) {
    const r = Core.decodeState(bad);
    assert.equal(r.ok, false);
    assert.equal(r.message, "This filter couldn't be read");
  }
});

test('normalizeListState keeps known parts and fills defaults per kind', () => {
  const s = Core.normalizeListState({ view: 'grid', cols: ['artist', 'path', 'bogus'], chips: ['missing', 'loved'] }, 'song', false);
  assert.equal(s.view, 'grid');
  deepEqual(plain(s.chips), ['loved'], 'admin-only chips are dropped for listeners');
  deepEqual(plain(s.cols), ['title', 'artist'], 'admin-only and unknown columns are dropped');
  assert.equal(Core.normalizeListState({}, 'album', false).view, 'grid');
  assert.equal(Core.normalizeListState({}, 'song', false).view, 'table');
  assert.equal(Core.SORTS.song[0].value, '-added');
  assert.equal(Core.SORTS.song[0].label, 'Recently added');
  assert.equal(Core.normalizeListState({}, 'song', false).sort, '-added');
  const admin = Core.normalizeListState({ cols: ['path'], chips: ['missing'] }, 'song', true);
  deepEqual(plain(admin.cols), ['title', 'path']);
  deepEqual(plain(admin.chips), ['missing']);
});

test('rulesFromState builds one rule tree from the text, chips and saved rules', () => {
  const r = Core.rulesFromState({ text: 'halo', chips: ['loved'], rules: { matchMode: 'any', rules: [{ field: 'year', op: 'gt', value: 2000 }] } }, 'song', false);
  deepEqual(plain(r), {
    matchMode: 'all',
    rules: [
      { matchMode: 'any', rules: [
        { field: 'title', op: 'contains', value: 'halo' },
        { field: 'artist', op: 'contains', value: 'halo' },
        { field: 'album', op: 'contains', value: 'halo' },
      ] },
      { field: 'loved', op: 'is', value: true },
      { matchMode: 'any', rules: [{ field: 'year', op: 'gt', value: 2000 }] },
    ],
  });
  deepEqual(plain(Core.rulesFromState({ chips: ['loved'] }, 'album', false).rules), [{ field: 'albumloved', op: 'is', value: true }]);
});

// ── player post encoder (selection) and stage encoding ──────────────
test('a manual selection of 5,000 ids goes as one ids[] with its stamps', () => {
  const list = ids(5000);
  const stamps = Object.fromEntries(list.map(id => [id, `${id}:1733500000000`]));
  const plan = Core.planSelection({ mode: 'ids', ids: list, stamps });
  assert.equal(plan.kind, 'direct');
  assert.equal(plan.fields.ids.length, 5000);
  assert.equal(Object.keys(plan.fields.stamps).length, 5000);
  const body = Sub.encodeFormBody({ kind: 'song', set: { genre: '' }, ...plan.fields });
  assert.ok(body.length < 1048576, `body ${body.length} must stay under 1 MiB`);
});

test('a manual selection of 5,001 ids is staged; 12,000 goes as 5,000, 5,000 and 2,000', () => {
  const plan5001 = Core.planSelection({ mode: 'ids', ids: ids(5001) }, () => 'wrun0000000000000001');
  assert.equal(plan5001.kind, 'stage');
  deepEqual(plan5001.parts.map(p => p.ids.length), [5000, 1]);

  const list = ids(12000);
  const stamps = Object.fromEntries(list.map(id => [id, 'stamp']));
  const plan = Core.planSelection({ mode: 'ids', ids: list, stamps }, () => 'wrun0000000000000002');
  assert.equal(plan.kind, 'stage');
  deepEqual(plan.parts.map(p => [p.part, p.parts, p.ids.length]), [[1, 3, 5000], [2, 3, 5000], [3, 3, 2000]]);
  assert.ok(plan.parts.every(p => p.runId === 'wrun0000000000000002'));
  assert.ok(plan.parts.every(p => Object.keys(p.stamps).length === p.ids.length), 'each chunk carries its own stamps');
  deepEqual(plan.parts.flatMap(p => p.ids), list);
});

test('select all: 5,000 or fewer exclusions go as rules + excludeIds; 5,001 and 7,000 are staged with rules on part 1', () => {
  const rules = { matchMode: 'all', rules: [{ field: 'genre', op: 'is', value: 'Pop' }] };
  const direct = Core.planSelection({ mode: 'all', rules, excludeIds: ids(5000, 'x') });
  assert.equal(direct.kind, 'direct');
  assert.equal(direct.fields.excludeIds.length, 5000);
  deepEqual(plain(direct.fields.rules), rules);

  const staged = Core.planSelection({ mode: 'all', rules, excludeIds: ids(5001, 'x') }, () => 'wrun0000000000000003');
  assert.equal(staged.kind, 'stage');
  assert.equal(staged.parts.length, 2);

  const seven = Core.planSelection({ mode: 'all', rules, excludeIds: ids(7000, 'x') }, () => 'wrun0000000000000004');
  deepEqual(seven.parts.map(p => p.excludeIds.length), [5000, 2000]);
  deepEqual(plain(seven.parts[0].rules), rules);
  assert.equal('rules' in seven.parts[1], false);
  assert.ok(seven.parts.every(p => !('stamps' in p)), 'exclusion chunks carry no stamps');
});

test('stage encoding: 5,000 ids with the longest ids and stamps plus 16 KB of rules stay under 1 MiB', () => {
  const longId = i => `${'a'.repeat(34)}${String(i).padStart(6, '0')}`;
  const list = Array.from({ length: 5000 }, (_, i) => longId(i));
  const stamps = Object.fromEntries(list.map(id => [id, `${'9'.repeat(42)}${id.slice(-6)}`]));
  const rules = { matchMode: 'any', rules: [] };
  while (JSON.stringify(rules).length < 16 * 1024 - 80) rules.rules.push({ field: 'title', op: 'contains', value: 'x"%&=+ é' });
  const plan = Core.planSelection({ mode: 'ids', ids: list, stamps }, () => 'wrun0000000000000005');
  const parts = plan.kind === 'direct' ? [{ ...plan.fields, rules }] : plan.parts.map((p, i) => (i === 0 ? { ...p, rules } : p));
  for (const part of parts) {
    const body = Sub.encodeFormBody(part);
    assert.ok(body.length < 1048576, `chunk body ${body.length} must stay under 1 MiB`);
  }
  assert.equal(parts.reduce((n, p) => n + p.ids.length, 0), 5000);
});

test('runWithSelection resends only the part the server reports missing, by octoCode', async () => {
  const sent = [];
  let starts = 0;
  const api = { stage: async part => { sent.push(part.part); return {}; } };
  const plan = Core.planSelection({ mode: 'ids', ids: ids(12000) }, () => 'wrun0000000000000006');
  const start = async fields => {
    starts += 1;
    if (starts === 1) {
      // The words are not what the player reads: only octoCode and octoPart
      const err = new Error('Words that may change.');
      err.code = 10;
      err.octoCode = 'stage_part_missing';
      err.octoPart = 2;
      throw err;
    }
    return fields.runId;
  };
  const runId = await Core.runWithSelection(api, plan, start);
  assert.equal(runId, 'wrun0000000000000006');
  deepEqual(sent, [1, 2, 3, 2]);
  assert.equal(starts, 2);

  const bulk = await Core.runWithSelection(api, plan, async fields => fields, { stagedKey: 'stage' });
  deepEqual(plain(bulk), { stage: 'wrun0000000000000006' });

  // Words alone, with no octoCode, are never taken for a missing part
  const wordsOnly = async () => {
    const err = new Error("Part 2 of 3 didn't arrive. Send it again.");
    err.code = 10;
    throw err;
  };
  await assert.rejects(Core.runWithSelection(api, plan, wordsOnly), err => err.code === 10);

  // An expired stage is sent again whole, once
  sent.length = 0;
  let tries = 0;
  const expiredOnce = async fields => {
    tries += 1;
    if (tries === 1) {
      const err = new Error('Words that may change.');
      err.code = 10;
      err.octoCode = 'stage_expired';
      throw err;
    }
    return fields.runId;
  };
  assert.equal(await Core.runWithSelection(api, plan, expiredOnce), 'wrun0000000000000006');
  deepEqual(sent, [1, 2, 3, 1, 2, 3]);
});

test('run ids are 16 to 64 characters of [A-Za-z0-9_-]', () => {
  const id = Core.newRunId(bytes => bytes.fill(251));
  assert.match(id, /^[A-Za-z0-9_-]{16,64}$/);
});

// ── player run reducer and Stop in the player ───────────────────────
test('run reducer walks queued, running, done with one end toast and Undo', () => {
  let s = Core.initialRun('w1', { total: 1200 });
  assert.equal(Core.runView(s).text, 'Waiting for another change to finish...');
  deepEqual(Core.runView(s).actions.map(a => a.label), ['Stop']);
  s = Core.runReducer(s, { type: 'polled', run: { state: 'running', total: 1200, done: 340, changed: 340 } });
  assert.equal(s.phase, 'running');
  assert.equal(Core.runView(s).text, 'Changing 340 of 1,200 songs...');
  deepEqual(Core.runView(s).actions.map(a => a.label), ['Stop']);
  s = Core.runReducer(s, { type: 'polled', run: { state: 'done', total: 1200, done: 1200, changed: 1200, undoable: true } });
  assert.equal(s.toastSeq, 1);
  s = Core.runReducer(s, { type: 'polled', run: { state: 'done', total: 1200, done: 1200, changed: 1200, undoable: true } });
  assert.equal(s.toastSeq, 1, 'the end toast shows once');
  assert.equal(Core.runView(s).text, 'Changed 1,200 songs.');
  deepEqual(Core.runView(s).actions.map(a => a.label), ['Undo']);
});

test('a running change that waits says why, keeps Stop, and drops the words once it moves on', () => {
  let s = Core.initialRun('w9', { total: 1200 });
  s = Core.runReducer(s, { type: 'polled', run: { state: 'running', total: 1200, done: 340, waiting: 'Waiting for Family to be turned back on.' } });
  assert.equal(Core.runView(s).text, 'Changed 340 of 1,200 songs so far. Waiting for Family to be turned back on.');
  deepEqual(Core.runView(s).actions.map(a => a.label), ['Stop']);
  s = Core.runReducer(s, { type: 'polled', run: { state: 'running', total: 1200, done: 341 } });
  assert.equal(Core.runView(s).text, 'Changing 341 of 1,200 songs...');

  s = Core.runReducer(s, { type: 'undoStarted', undoRunId: 'u9' });
  s = Core.runReducer(s, { type: 'undoPolled', run: { state: 'running', waiting: 'Waiting for its folder to be reachable again.' } });
  assert.equal(Core.runView(s).text, 'Putting it back. Waiting for its folder to be reachable again.');
  s = Core.runReducer(s, { type: 'undoPolled', run: { state: 'done' } });
  assert.equal(s.waiting, '');
});

test('Stop in the player: cancelled reads the counts with both buttons, zero counts hidden', () => {
  let s = Core.initialRun('w2', { total: 1200 });
  s = Core.runReducer(s, { type: 'polled', run: { state: 'running', total: 1200, done: 300 } });
  s = Core.runReducer(s, { type: 'stopRequested' });
  assert.equal(Core.runView(s).text, 'Stopping...');
  s = Core.runReducer(s, { type: 'polled', run: { state: 'cancelled', total: 1200, done: 340, changed: 340, cancelledCount: 860, undoable: true } });
  assert.equal(s.phase, 'cancelled');
  const view = Core.runView(s);
  assert.equal(view.text, 'Stopped. 340 of 1,200 changed.');
  deepEqual(view.actions.map(a => [a.id, a.label]), [['putBack', 'Put back (340)'], ['resume', 'Resume (860)']]);

  const none = Core.runReducer(Core.initialRun('w3', { total: 10 }), { type: 'polled', run: { state: 'cancelled', total: 10, done: 0, changed: 0, cancelledCount: 10, undoable: true } });
  deepEqual(Core.runView(none).actions.map(a => a.id), ['resume'], 'Put back (0) is not shown');
  const all = Core.runReducer(Core.initialRun('w4', { total: 10 }), { type: 'polled', run: { state: 'cancelled', total: 10, done: 10, changed: 10, cancelledCount: 0, undoable: true } });
  deepEqual(Core.runView(all).actions.map(a => a.id), ['putBack'], 'Resume (0) is not shown');
});

test('run reducer: undoing then put back, partial, interrupted and member copies', () => {
  let s = Core.runReducer(Core.initialRun('w5', { total: 3 }), { type: 'polled', run: { state: 'done', total: 3, done: 3, changed: 3, undoable: true } });
  s = Core.runReducer(s, { type: 'undoStarted', undoRunId: 'w6' });
  assert.equal(s.phase, 'undoing');
  assert.equal(Core.runView(s).text, 'Putting it back...');
  s = Core.runReducer(s, { type: 'polled', run: { state: 'done' } });
  assert.equal(s.phase, 'undoing', 'the original run poll cannot end an undo');
  s = Core.runReducer(s, { type: 'undoPolled', run: { state: 'running' } });
  assert.equal(s.phase, 'undoing');
  s = Core.runReducer(s, { type: 'undoPolled', run: { state: 'done', skippedChangedSinceCount: 0 } });
  assert.equal(s.phase, 'putBack');
  assert.equal(Core.runView(s).text, 'Put back');
  assert.equal(s.toastSeq, 2);

  const since = Core.runReducer(
    Core.runReducer({ ...Core.initialRun('w7', { total: 5 }), phase: 'done' }, { type: 'undoStarted', undoRunId: 'w8' }),
    { type: 'undoPolled', run: { state: 'done', skippedChangedSinceCount: 3, changedSince: [{ id: 'a' }] } },
  );
  assert.equal(Core.runView(since).text, 'Put back. 3 songs had changed since, so they were left as they are.');
  // The songs left as they were can be listed
  deepEqual(Core.runView(since).actions.map(a => [a.id, a.label]), [['details', 'Details']]);
  deepEqual(Core.runView(s).actions, [], 'a clean put back has nothing more to show');

  const partial = Core.runReducer(Core.initialRun('w9', { total: 1200 }), { type: 'polled', run: { state: 'partial', total: 1200, done: 340, changed: 340, undoable: true } });
  assert.equal(partial.phase, 'partial');
  deepEqual(Core.runView(partial).actions.map(a => a.label), ['Put back (340)']);

  const interrupted = Core.runReducer(Core.initialRun('w10', { total: 1200 }), { type: 'polled', run: { state: 'interrupted', total: 1200, done: 340, changed: 340, undoable: true } });
  deepEqual(Core.runView(interrupted).actions.map(a => a.label), ['Finish it', 'Put back (340)']);

  const copies = Core.runReducer(Core.initialRun('w11', { total: 12 }), { type: 'polled', run: { state: 'done', total: 12, done: 12, changed: 10, skippedCount: 2, undoable: true } });
  assert.equal(Core.runView(copies).text, "Changed 10 songs. 2 members' copies had changed, so they were left as they are.");
  deepEqual(Core.runView(copies).actions.map(a => a.label), ['Undo', 'Details']);
});

// ── player undo keys ────────────────────────────────────────────────
test('Ctrl/Cmd+Z in a text field never runs a library undo', () => {
  const key = (target, extra = {}) => ({ key: 'z', ctrlKey: true, metaKey: false, altKey: false, shiftKey: false, target, ...extra });
  assert.equal(Core.undoKeyAllowed(key({ tagName: 'INPUT', type: 'text' }), { inManage: true }), false);
  assert.equal(Core.undoKeyAllowed(key({ tagName: 'INPUT', type: '' }), { inManage: true }), false);
  assert.equal(Core.undoKeyAllowed(key({ tagName: 'TEXTAREA' }), { inManage: true }), false);
  assert.equal(Core.undoKeyAllowed(key({ tagName: 'DIV', isContentEditable: true }), { inManage: true }), false);
  assert.equal(Core.undoKeyAllowed(key({ tagName: 'DIV' }), { inManage: true }), true, 'the grid');
  assert.equal(Core.undoKeyAllowed(key({ tagName: 'BUTTON' }), { inManage: true }), true, 'a non-text control');
  assert.equal(Core.undoKeyAllowed(key({ tagName: 'INPUT', type: 'checkbox' }), { inManage: true }), true);
  assert.equal(Core.undoKeyAllowed(key({ tagName: 'DIV' }), { inManage: false }), false, 'outside the library tools');
  assert.equal(Core.undoKeyAllowed(key({ tagName: 'DIV' }, { ctrlKey: false, metaKey: true }), { inManage: true }), true);
  assert.equal(Core.undoKeyAllowed(key({ tagName: 'DIV' }, { shiftKey: true }), { inManage: true }), false);
});

// ── empty capped page ───────────────────────────────────────────────
test('empty capped page: the list asks for next by itself and never shows No results early', async () => {
  const answers = [
    { total: 2, items: [], next: 'c1' },
    { total: 2, items: [], next: 'c2' },
    { total: 2, items: [{ id: 'a' }, { id: 'b' }], next: null },
  ];
  const asked = [];
  const page = await Core.fetchFilledPage(async cursor => { asked.push(cursor); return answers.shift(); }, null);
  deepEqual(asked, [null, 'c1', 'c2']);
  deepEqual(plain(page.items).map(i => i.id), ['a', 'b']);
  assert.equal(page.next, null);

  const empty = await Core.fetchFilledPage(async () => ({ total: 0, items: [], next: null }), null);
  deepEqual(plain(empty), { total: 0, atLeast: false, items: [], next: null }, 'empty with no next is the only No results');
});

test('empty capped page: an aborted generation drops the continuation', async () => {
  let current = true;
  const asked = [];
  const page = await Core.fetchFilledPage(async cursor => {
    asked.push(cursor);
    current = false;
    return { total: 9, items: [], next: 'stale-next' };
  }, null, { isCurrent: () => current });
  assert.equal(page, null);
  deepEqual(asked, [null], 'no request after the generation changed');

  const ctl = new AbortController();
  const aborted = await Core.fetchFilledPage(async () => { ctl.abort(); return { items: [], next: 'x' }; }, null, { signal: ctl.signal });
  assert.equal(aborted, null);
});

test('list model holds every match once and gives far pages back', () => {
  const model = Core.createListModel({ pagesKept: 2 });
  model.addPage(null, [{ id: 'a' }, { id: 'b' }], 'c1', 5);
  model.addPage('c1', [{ id: 'b' }, { id: 'c' }], 'c2', 5);
  model.addPage('c2', [{ id: 'd' }, { id: 'e' }], null, 5);
  deepEqual(model.loadedItems().map(i => i.id), ['a', 'b', 'c', 'd', 'e'], 'an id already held is dropped');
  assert.equal(model.hasMore(), false);
  const dropped = model.dropFar(4);
  deepEqual(dropped, [0]);
  assert.equal(model.itemAt(0), undefined);
  deepEqual(model.missingPages(0, 1), [0]);
  model.restorePage(0, [{ id: 'a' }, { id: 'b' }]);
  assert.equal(model.itemAt(0).id, 'a');
});

test('the list count is total, or a floor shown with a plus until the list ends', () => {
  const exact = Core.normalizePage({ total: 1240, items: [], next: null });
  assert.equal(exact.total, 1240);
  assert.equal(exact.atLeast, false);
  const floor = Core.normalizePage({ totalAtLeast: 10000, items: [{ id: 'a' }], next: 'c1' });
  assert.equal(floor.total, 10000);
  assert.equal(floor.atLeast, true);
  assert.equal(Core.countWords(1240, false, 'song', 'songs'), '1,240 songs');
  assert.equal(Core.countWords(10000, true, 'song', 'songs'), '10,000+ songs');

  const model = Core.createListModel();
  model.addPage(null, [{ id: 'a' }, { id: 'b' }], 'c1', floor.total, floor.atLeast);
  assert.equal(model.total(), 10000);
  assert.equal(model.totalAtLeast(), true);
  model.addPage('c1', [{ id: 'c' }], null, 10000, true);
  assert.equal(model.totalAtLeast(), false, 'once the list ends the loaded count is exact');
  assert.equal(model.total(), 3);
});

test('measured rows: a drawn row keeps its height and the row at the top of the view stays put', () => {
  const rows = Core.createRowHeights(48);
  rows.setCount(10000);
  assert.equal(rows.total(), 480000);
  assert.equal(rows.indexAt(48 * 5000 + 10), 5000);
  // The view's top is 20 px into row 5,000; rows above it are drawn and turn out taller
  const y = 48 * 5000 + 20;
  const anchor = rows.anchorAt(y);
  deepEqual(plain(anchor), { index: 5000, offset: 20 });
  let moved = false;
  for (let i = 4990; i < 5030; i += 1) moved = rows.measure(i, i % 7 === 3 ? 120 : 48) || moved;
  assert.equal(moved, true);
  const after = rows.topOf(anchor.index) + anchor.offset;
  const tallAbove = [4990, 4991, 4992, 4993, 4994, 4995, 4996, 4997, 4998, 4999].filter(i => i % 7 === 3).length;
  assert.ok(Math.abs(after - (y + tallAbove * 72)) < 1, 'the anchor moved down by what the rows above it grew');
  assert.equal(rows.heightOf(4990 + ((3 - (4990 % 7) + 7) % 7)), 120);
  assert.equal(rows.heightOf(9000), 48, 'a row not drawn yet uses the estimate');
  assert.equal(rows.measure(4991, 48), false, 'the same height again moves nothing');
  rows.reset(52);
  assert.equal(rows.total(), 520000, 'a new width forgets every measurement');
});

test('Play on a whole filter queues the first 2,000 of 2,500 matches and says so', async () => {
  const all = ids(2500).map(id => ({ id }));
  const asked = [];
  const fetchPage = async cursor => {
    asked.push(cursor);
    const from = cursor === null ? 0 : Number(cursor);
    const items = all.slice(from, from + 500);
    const next = from + 500 < all.length ? String(from + 500) : null;
    return { total: all.length, atLeast: false, items, next };
  };
  const queued = await Core.collectForQueue(fetchPage, { exclude: ['s000001'] });
  assert.equal(queued.length, Core.QUEUE_CAP);
  assert.equal(queued.length, 2000);
  assert.equal(queued.some(it => it.id === 's000001'), false, 'a song taken out of the selection is left out');
  deepEqual(asked, [null, '500', '1000', '1500', '2000'], 'pages are read only until the cap');
  assert.equal(Core.queueNote(2499, queued.length), 'Playing the first 2,000 of 2,499 songs.');
  assert.equal(Core.queueNote(12345, 2000), 'Playing the first 2,000 of 12,345 songs.');
  assert.equal(Core.queueNote(10000, 2000, true), 'Playing the first 2,000 of 10,000+ songs.');

  const few = await Core.collectForQueue(async () => ({ total: 3, items: ids(3).map(id => ({ id })), next: null }));
  assert.equal(few.length, 3);
  assert.equal(Core.queueNote(3, few.length), '', 'under the cap every match plays and nothing is said');
  // A floor under the cap ("500+") whose matches all fit says nothing, and a count never reads
  // smaller than what is playing
  assert.equal(Core.queueNote(500, 800, true), '');
  assert.equal(Core.queueNote(1500, 2000, true), 'Playing the first 2,000 of 2,000+ songs.');
  assert.equal(Core.queueNote(1999, 2000), '');
});

// ── covers and merge ────────────────────────────────────────────────
test('pictures are checked by type and size before upload, with the server words', () => {
  assert.equal(Core.checkImageFile({ type: 'image/heic', name: 'IMG_1.HEIC', size: 10 }), "Octo can't read HEIC pictures. Choose a JPEG, PNG or WebP.");
  assert.equal(Core.checkImageFile({ type: '', name: 'photo.heif', size: 10 }), "Octo can't read HEIC pictures. Choose a JPEG, PNG or WebP.");
  assert.equal(Core.checkImageFile({ type: 'image/jpeg', name: 'a.jpg', size: 26 * 1024 * 1024 }), 'That picture is too large. Use one under 25 MB.');
  assert.equal(Core.checkImageFile({ type: 'image/webp', name: 'a.webp', size: 1000 }), '');
  assert.equal(Core.checkImagePixels(9000, 9000), 'That picture is too big to use. Choose one under 64 megapixels.');
  assert.equal(Core.checkImagePixels(8000, 8000), '', 'exactly 64,000,000 pixels is allowed');
  assert.equal(Core.checkImagePixels(3000, 3000), '');
});

test('a picture says its size in its first bytes, so an oversized one is refused before decoding', () => {
  const png = new Uint8Array(32);
  png.set([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13, 0x49, 0x48, 0x44, 0x52]);
  png.set([0, 0, 0x23, 0x28, 0, 0, 0x23, 0x28], 16);
  deepEqual(plain(Core.imageSizeFromHeader(png)), { width: 9000, height: 9000 });

  // A JPEG with an APP0 segment before its frame header
  const jpeg = new Uint8Array([0xff, 0xd8, 0xff, 0xe0, 0, 4, 0, 0, 0xff, 0xc0, 0, 17, 8, 0x0b, 0xb8, 0x0f, 0xa0, 3, 0, 0, 0, 0]);
  deepEqual(plain(Core.imageSizeFromHeader(jpeg)), { width: 4000, height: 3000 });

  const webp = new Uint8Array(30);
  const text = (at, s) => webp.set([...s].map(c => c.charCodeAt(0)), at);
  text(0, 'RIFF');
  text(8, 'WEBP');
  text(12, 'VP8X');
  webp.set([0x3f, 0x1f, 0, 0x3f, 0x1f, 0], 24);
  deepEqual(plain(Core.imageSizeFromHeader(webp)), { width: 8000, height: 8000 });

  assert.equal(Core.imageSizeFromHeader(new Uint8Array([1, 2, 3, 4])), null);
});

test('merge target defaults to the artist with an MBID, else the most songs; hidden credits say so', () => {
  assert.equal(Core.mergeTargetDefault([{ id: 'a', songCount: 90 }, { id: 'b', songCount: 3, mbid: 'x' }]), 'b');
  assert.equal(Core.mergeTargetDefault([{ id: 'a', songCount: 9 }, { id: 'b', songCount: 30 }]), 'b');
  assert.equal(Core.hiddenCreditLine('Beyonce', 12), "12 songs in other people's libraries still credit Beyonce, so Beyonce stays for them.");
  assert.equal(Core.hiddenCreditLine('Beyonce', 0), '');
});

test('smart builder words and limits', () => {
  assert.equal(Core.smartLimitLine(312), '', 'the count itself is said once, above the songs');
  assert.equal(Core.smartLimitLine(312, 312), '');
  assert.equal(Core.smartLimitLine(2450, 2000), 'It plays the first 2,000.');
  assert.equal(Core.smartLimitLine(312, 50), 'It plays the first 50.');
  assert.equal(Core.smartLimitLine(312, null), '');
  assert.equal(Core.smartCountShort(1), '1 song matches');
  assert.equal(Core.smartCountShort(312), '312 songs match');
  // The top group is depth 0: four nested groups below it are allowed (a migrated Navidrome
  // playlist can carry them), a fifth is not
  const nest = (levels, leaf) => (levels === 0 ? leaf : { matchMode: 'all', rules: [nest(levels - 1, leaf)] });
  const title = { field: 'title', op: 'is', value: 'x' };
  const four = { matchMode: 'all', rules: [nest(4, title)] };
  assert.equal(Core.treeStats(four).depth, 4);
  assert.equal(Core.validateRules(four), '');
  const five = { matchMode: 'all', rules: [nest(5, title)] };
  assert.equal(Core.treeStats(five).depth, 5);
  assert.equal(Core.validateRules(five), 'Groups can go 4 levels deep at most.');
  assert.equal(Core.treeStats({ matchMode: 'all', rules: [title] }).depth, 0);
  assert.equal(Core.RULES_MAX_DEPTH, 4);
  assert.equal(Core.validateRules({ matchMode: 'all', rules: [{ field: 'title', op: 'is', value: 'x' }] }), '');
  assert.equal(Core.isEditableRule({ field: 'tag:mood', op: 'contains', value: 'calm' }, false), true);
  assert.equal(Core.isEditableRule({ field: 'path', op: 'contains', value: '/x' }, false), false);
  assert.equal(Core.isEditableRule({ field: 'futurefield', op: 'is', value: 1 }, true), false);
});

async function smartBuilderSaves(draft, act) {
  if (!sandbox.window.OctoManageSmart) vm.runInContext(read('../manage-smart.js'), sandbox);
  const controls = {
    '[data-m-limit-on]': { checked: false },
    '[data-m-limit-unit]': { value: 'songs' },
    '[data-m-limit-amount]': { value: '' },
  };
  const on = {};
  const sheet = {
    className: '',
    innerHTML: '',
    addEventListener: (type, fn) => { on[type] = fn; },
    querySelector: sel => controls[sel] || null,
    querySelectorAll: () => [],
    remove() {},
    contains: () => false,
  };
  const sent = [];
  const builder = sandbox.window.OctoManageSmart.createSmartBuilder({
    doc: { activeElement: null, createElement: () => sheet, contains: () => false },
    win: {},
    api: {
      getSmart: async () => ({}),
      previewSmart: async () => ({ items: [], total: 0, plays: 0 }),
      saveSmart: async params => { sent.push(plain(params)); return {}; },
      deleteSmart: async () => {},
    },
    host: { appendChild() {} },
    esc: v => String(v ?? ''),
    toast() {},
    isAdmin: () => true,
    playlists: () => [],
    confirmAsk: async () => 'save',
    timers: { setTimeout: () => 0, clearTimeout() {} },
  });
  await builder.open({ draft });
  on.input({ target: { dataset: { mSmartName: '' }, value: 'Since 2015' } });
  act(controls, on);
  assert.equal(await builder.close(), true, 'the builder saves');
  assert.equal(sent.length, 1, 'one save');
  return sent[0].rules;
}

test('the smart builder saves the limit its Limit to controls show', async () => {
  const base = { matchMode: 'all', rules: [{ field: 'year', op: 'gt', value: 2014 }], sort: [{ field: 'title', order: 'asc' }] };

  const off = await smartBuilderSaves({ ...base, limit: 50 }, (controls, on) => {
    controls['[data-m-limit-on]'].checked = false;
    controls['[data-m-limit-amount]'].value = '50';
    on.change({ target: { dataset: { mLimitOn: '' } } });
  });
  deepEqual(off, base, 'unchecking Limit to sends neither limit nor limitPercent');

  const songs = await smartBuilderSaves(base, (controls, on) => {
    controls['[data-m-limit-on]'].checked = true;
    on.change({ target: { dataset: { mLimitOn: '' } } });
    controls['[data-m-limit-amount]'].value = '500';
    on.input({ target: { dataset: { mLimitAmount: '' }, value: '500' } });
  });
  deepEqual(songs, { ...base, limit: 500 }, 'checking it with 500 sends limit 500');

  const percent = await smartBuilderSaves({ ...base, limit: 500 }, (controls, on) => {
    controls['[data-m-limit-on]'].checked = true;
    controls['[data-m-limit-unit]'].value = 'percent';
    controls['[data-m-limit-amount]'].value = '30';
    on.change({ target: { dataset: { mLimitUnit: '' } } });
  });
  deepEqual(percent, { ...base, limitPercent: 30 }, 'percent mode sends limitPercent and no limit');
});

test('errorWords keeps server words and names network trouble plainly', () => {
  const server = new Error('Only an admin can change the library.');
  server.code = 50;
  assert.equal(Core.errorWords(server), 'Only an admin can change the library.');
  const aborted = new Error('x');
  aborted.aborted = true;
  assert.equal(Core.errorWords(aborted), '');
  assert.equal(Core.errorWords(new Error('Server returned HTTP 502 for getLibraryList.')), "Octo couldn't do that just now. Try again.");
  const net = new TypeError('Failed to fetch');
  assert.equal(Core.errorWords(net), "Couldn't reach Octo. Check your connection and try again.");
});

test('readPayload takes the named key, else the only payload key', () => {
  deepEqual(plain(Core.readPayload({ status: 'ok', version: '1', libraryList: { total: 1 } }, 'libraryList')), { total: 1 });
  deepEqual(plain(Core.readPayload({ status: 'ok', version: '1', somethingElse: { total: 2 } }, 'libraryList')), { total: 2 });
  deepEqual(plain(Core.readPayload({ status: 'ok', version: '1' }, 'libraryBulk')), {});
});

test('a smart preview reads how many play beside how many match', () => {
  const page = Core.normalizePreview({ items: [{ id: 's1' }], total: 2450, plays: 2000 });
  assert.equal(page.total, 2450);
  assert.equal(page.plays, 2000);
  assert.equal(Core.normalizePreview({ items: [], total: 3 }).plays, 3, 'an older server answers no plays');
  assert.equal(Core.normalizePreview({ items: [], totalAtLeast: 10 }).plays, 10);
});

test('the builder sends no limit once Limit to is off, the payload the server test saves', () => {
  const sent = { matchMode: 'all', rules: [{ field: 'year', op: 'gt', value: 2014 }], sort: [{ field: 'title', order: 'asc' }] };
  Core.setSmartLimit(sent, true, 'songs', '50');
  deepEqual(sent, { matchMode: 'all', rules: [{ field: 'year', op: 'gt', value: 2014 }], sort: [{ field: 'title', order: 'asc' }], limit: 50 });
  Core.setSmartLimit(sent, true, 'percent', '150');
  deepEqual(sent, { matchMode: 'all', rules: [{ field: 'year', op: 'gt', value: 2014 }], sort: [{ field: 'title', order: 'asc' }], limitPercent: 100 });
  Core.setSmartLimit(sent, false, 'songs', '50');
  deepEqual(sent, { matchMode: 'all', rules: [{ field: 'year', op: 'gt', value: 2014 }], sort: [{ field: 'title', order: 'asc' }] });
  Core.setSmartLimit(sent, true, 'songs', '');
  assert.equal('limit' in sent, false, 'an empty amount is no limit');

  const builder = read('../manage-smart.js');
  assert.match(builder, /const params = \{ name, rules: s\.rules \};/, 'save sends the rules as they are');
  assert.match(builder, /api\.previewSmart\(\{ rules: s\.rules \}/, 'the preview sends the same rules');
  assert.match(builder, /core\.smartLimitLine\(s\.total, s\.plays\)/);
});

test('smart builder clears name error on input, focuses Cancel while loading, and tracks preview aria-busy', async () => {
  if (!sandbox.window.OctoManageSmart) vm.runInContext(read('../manage-smart.js'), sandbox);
  const focused = [];
  const statusEl = { textContent: '' };
  const previewAttrs = {};
  const previewEl = {
    innerHTML: '',
    querySelector: () => null,
    setAttribute: (k, v) => { previewAttrs[k] = v; },
    removeAttribute: k => { delete previewAttrs[k]; },
  };
  const controls = {
    '.m-sheet-status': statusEl,
    '.m-smart-preview': previewEl,
    '[data-m-smart-cancel]': { focus: () => focused.push('cancel') },
    '[data-m-smart-name]': { focus: () => focused.push('name') },
  };
  const on = {};
  const sheet = {
    className: '',
    innerHTML: '',
    addEventListener: (type, fn) => { on[type] = fn; },
    querySelector: sel => controls[sel] || null,
    querySelectorAll: () => [],
    remove() {},
    contains: () => false,
  };
  const timers = [];
  let resolveGet;
  let resolvePreview;
  const builder = sandbox.window.OctoManageSmart.createSmartBuilder({
    doc: { activeElement: null, createElement: () => sheet, contains: () => false },
    win: {},
    api: {
      getSmart: () => new Promise(r => { resolveGet = r; }),
      previewSmart: () => new Promise(r => { resolvePreview = r; }),
      saveSmart: async () => ({}),
      deleteSmart: async () => {},
    },
    host: { appendChild() {} },
    esc: v => String(v ?? ''),
    toast() {},
    isAdmin: () => true,
    playlists: () => [],
    confirmAsk: async () => 'discard',
    timers: { setTimeout: fn => { timers.push(fn); return timers.length; }, clearTimeout() {} },
  });

  const opening = builder.open({ id: 'sp1' });
  assert.deepEqual(focused, ['cancel']);

  resolveGet({ name: '', rules: { matchMode: 'all', rules: [{ field: 'year', op: 'gt', value: 2014 }], sort: [{ field: 'title', order: 'asc' }] } });
  await opening;
  assert.equal(focused.at(-1), 'name');
  assert.equal(previewAttrs['aria-busy'], 'true');

  timers.at(-1)();
  assert.equal(previewAttrs['aria-busy'], 'true');
  resolvePreview({ items: [], total: 0, plays: 0 });
  await new Promise(r => setImmediate(r));
  assert.equal(previewAttrs['aria-busy'], undefined);

  on.submit({ preventDefault() {} });
  assert.match(sheet.innerHTML, /Give this playlist a name\./);
  statusEl.textContent = 'Give this playlist a name.';
  const marks = [];
  assert.match(sheet.innerHTML, /data-m-smart-name[^>]*aria-invalid="true"/, 'the field itself is marked');
  on.input({ target: { dataset: { mSmartName: '' }, value: 'Chill Mix', removeAttribute: name => marks.push(name) } });
  assert.deepEqual(marks, ['aria-invalid']);
  assert.equal(statusEl.textContent, '');
  await builder.close({ ask: false });
});

test('a rule without its value is half typed: the builder asks for it instead of counting every song', () => {
  const rule = (field, op, value) => ({ matchMode: 'all', rules: [{ field, op, value }] });
  for (const half of [rule('rating', 'is', ''), rule('rating', 'between', [3, '']), rule('title', 'contains', '  '), rule('playlist', 'inplaylist', ''), rule('date', 'before', '')]) {
    deepEqual(Core.unfinishedRule(half), [0], JSON.stringify(half));
  }
  for (const whole of [rule('rating', 'is', 0), rule('genre', 'is', ''), rule('rating', 'ismissing'), rule('loved', 'is', true), { matchMode: 'all', rules: [] }]) {
    assert.equal(Core.unfinishedRule(whole), null, JSON.stringify(whole));
  }
  deepEqual(Core.unfinishedRule({ rules: [{ field: 'loved', op: 'is', value: true }, rule('title', 'contains', '')] }), [1, 0]);
  assert.equal(Core.defaultValueFor('number', 'is'), '');
  deepEqual(plain(Core.defaultValueFor('number', 'between')), ['', '']);
});

test('saving a half-typed rule stops and points at the empty value', async () => {
  if (!sandbox.window.OctoManageSmart) vm.runInContext(read('../manage-smart.js'), sandbox);
  const focused = [];
  const saved = [];
  const controls = { '[data-m-rule-value="0"]': { focus: () => focused.push('value') } };
  const on = {};
  const sheet = {
    className: '',
    innerHTML: '',
    addEventListener: (type, fn) => { on[type] = fn; },
    querySelector: sel => controls[sel] || null,
    querySelectorAll: () => [],
    remove() {},
    contains: () => false,
  };
  const builder = sandbox.window.OctoManageSmart.createSmartBuilder({
    doc: { activeElement: null, createElement: () => sheet, contains: () => false },
    win: {},
    api: { previewSmart: async () => ({ total: 7, songs: [] }), saveSmart: async (...args) => { saved.push(args); return {}; } },
    host: { appendChild() {} },
    esc: v => String(v ?? ''),
    toast() {},
    isAdmin: () => true,
    playlists: () => [],
    confirmAsk: async () => 'discard',
    timers: { setTimeout: () => 1, clearTimeout() {} },
  });
  builder.open();
  await new Promise(r => setImmediate(r));
  on.input({ target: { dataset: { mSmartName: '' }, value: 'Rainy', removeAttribute() {} } });
  on.submit({ preventDefault() {} });
  await new Promise(r => setImmediate(r));
  assert.deepEqual(saved, []);
  assert.match(sheet.innerHTML, /One rule has no value yet\. Fill it in or remove it\./);
  assert.deepEqual(focused.slice(-1), ['value']);
});

test('a list that comes back knows the row heights it had, so the same offset is the same row', () => {
  const before = Core.createRowHeights(48);
  before.setCount(100);
  for (let i = 0; i < 40; i += 1) before.measure(i, 66);
  const after = Core.createRowHeights(48);
  after.remember(before.snapshot());
  after.setCount(50);
  after.setCount(100);
  assert.equal(after.topOf(40), before.topOf(40));
  assert.equal(after.total(), before.total());
  assert.equal(after.measure(3, 66), false, 'drawing the row again moves nothing');
  after.reset(48);
  assert.equal(after.topOf(40), 40 * 48, 'another width forgets them');
});

test('table prefs default album art ON, survive corrupt or throwing storage, and round-trip per kind', () => {
  const store = new Map();
  const storage = {
    getItem: k => (store.has(k) ? store.get(k) : null),
    setItem: (k, v) => store.set(k, String(v)),
  };
  const initial = Core.readTablePrefs(storage);
  assert.equal(Core.showArtFor(initial, 'song'), true);
  assert.equal(Core.showArtFor(initial, 'album'), true);
  assert.equal(Core.showArtFor(initial, 'artist'), true);

  const toggled = Core.setShowArt(initial, 'song', false);
  assert.equal(Core.showArtFor(toggled, 'song'), false);
  assert.equal(Core.showArtFor(toggled, 'album'), true);
  assert.equal(Core.writeTablePrefs(storage, { ...toggled, widths: { song: { title: 420 } } }), true);
  const reread = Core.readTablePrefs(storage);
  assert.equal(Core.showArtFor(reread, 'song'), false);
  assert.equal(reread.widths.song.title, 420);

  // Corrupt JSON and throwing storage never crash
  store.set(Core.TABLE_PREFS_KEY, '{not-json');
  assert.equal(Core.showArtFor(Core.readTablePrefs(storage), 'song'), true);
  const broken = {
    getItem() { throw new Error('denied'); },
    setItem() { throw new Error('quota'); },
  };
  assert.equal(Core.showArtFor(Core.readTablePrefs(broken), 'song'), true);
  assert.equal(Core.writeTablePrefs(broken, toggled), false);
});

test('column bounds, pair splitter resizing, and narrow-viewport fitting prevent overflow and keep track chrome', () => {
  assert.equal(Core.clampColumnWidth('song', 'title', 9999), Core.columnBounds('song', 'title').max);
  assert.equal(Core.clampColumnWidth('song', 'title', 10), Core.columnBounds('song', 'title').min);
  assert.equal(Core.clampColumnWidth('song', 'title', 'bad'), null);

  const sanitizedNonAdmin = Core.sanitizeColumnWidths('song', { title: 350, path: 500, bogus: 200 }, false);
  deepEqual(sanitizedNonAdmin, { title: 350 });

  // Two-column splitter conserves combined width and clamps against both neighbors
  const pair = Core.resizePairWidths('song', 'title', 'artist', 320, 220, 60);
  deepEqual(pair, { left: 380, right: 160, dx: 60 });
  const clampedRight = Core.resizePairWidths('song', 'title', 'artist', 320, 140, 100);
  assert.equal(clampedRight.right, Core.columnBounds('song', 'artist').min);
  assert.equal(clampedRight.left + clampedRight.right, 460);

  // Wide desktop flex columns (starting wider than nominal max) still drag smoothly without jumping backwards or freezing
  const wideArtistDrag = Core.resizePairWidths('artist', 'title', 'albums', 1100, 76, -40);
  deepEqual(wideArtistDrag, { left: 1060, right: 116, dx: -40 });
  const wideAlbumDrag = Core.resizePairWidths('album', 'title', 'artist', 809, 539, -40);
  deepEqual(wideAlbumDrag, { left: 769, right: 579, dx: -40 });
  const ultraWideClamp = Core.resizePairWidths('artist', 'title', 'albums', 1800, 76, 10);
  deepEqual(ultraWideClamp, { left: 1800, right: 76, dx: 0 });
  const ultraWideShrink = Core.resizePairWidths('artist', 'title', 'albums', 1800, 76, -40);
  deepEqual(ultraWideShrink, { left: 1760, right: 116, dx: -40 });

  // Narrow viewport proportionally scales custom widths and uncustomized floors so grid fits cleanly
  const cols = Core.columnsFor('song', false).filter(c => ['title', 'artist', 'album', 'year', 'duration'].includes(c.key));
  const wideTpl = Core.gridTemplateForColumns(cols, { title: 480, artist: 320 }, 'song', 1200);
  assert.match(wideTpl, /^44px 480px 320px .* 76px$/);
  const narrowTpl = Core.gridTemplateForColumns(cols, { title: 480, artist: 320 }, 'song', 740);
  assert.match(narrowTpl, /^44px .* 76px$/);
  const pxTracks = [...narrowTpl.matchAll(/(\d+)px/g)].map(m => Number(m[1]));
  const totalPx = pxTracks.reduce((a, b) => a + b, 0);
  assert.ok(totalPx <= 740, `expected narrow tracks (${totalPx}px) to fit inside 740px (${narrowTpl})`);

  // When every column is customized, title pins flex via minmax(..., 1fr) so no right-side void appears
  const allCustom = Core.gridTemplateForColumns(cols, { title: 300, artist: 200, album: 200, year: 70, duration: 70 }, 'song', 1100);
  assert.match(allCustom, /^44px minmax\(300px, 1fr\) 200px 200px 70px 70px 76px$/);
});
