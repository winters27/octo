// Runs the dashboard's Try another version (the block of admin.js from `const VERSION_WORDS` to
// Recently removed) outside the page: the apps' words and rules for Choose the version, the panel
// drawn in each state, and the panel's calls to /api/admin/versions against scripted answers.
// The words, row details, notes and steps are the apps' own, from their
// fixtures/stream-versions-words.json.
//
//   node --test octo/wwwroot/admin/tests/song_versions.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');

function slice(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} is in admin.js`);
  return source.slice(start, end);
}

const rulesBlock = slice('const VERSION_WORDS = {', '// Choose the version on the page');
const pageBlock = slice('const VERSION_WORDS = {', '// ── Recently removed');
const errorsBlock = slice('// ── Errors', '// ── end Errors');

const esc = s => String(s ?? '').replace(/[&<>"']/g, c =>
  ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
const helpers = {
  esc,
  icon: (name, cls = '') => `<svg class="icon${cls ? ` ${cls}` : ''}" data-icon="${name}"></svg>`,
  findArt: src => `<img class="dl-art" src="${src}">`,
};

const rules = (() => {
  const context = { ...helpers };
  vm.createContext(context);
  return vm.runInContext(`${rulesBlock}
    ({ VERSION_WORDS, VERSION_AUTO, VERSIONS_CLOSED, versionRowDetail, versionPlayingNote, versionNotice,
       versionSongLine, versionLength, versionsOn, versionsView, versionsHtml, versionCanUndo, versionRows })`, context);
})();

// The apps' words, as their fixture lists them.
const APP_WORDS = {
  'menu.row': 'Try another version',
  'sheet.title': 'Choose the version',
  'sheet.done': 'Done',
  'section.playing': 'Playing now',
  'section.others': 'Other versions',
  'picked.mine': 'Your pick',
  'picked.someone': 'Picked by someone on this server',
  'picked.earlier': 'A pick from before',
  'picked.octo': "Octo's pick",
  nextStart: 'Plays from your next start',
  'kind.release': 'Official audio',
  'kind.musicVideo': 'Music video',
  'kind.video': 'Video',
  looking: 'Looking on YouTube',
  couldNotReach: 'Could not reach YouTube just now.',
  serverUnreachable: 'Could not reach your server just now.',
  tryAgain: 'Try again',
  nothing: 'No other versions found.',
  'missed.youtubeMusic': 'YouTube Music could not answer this time, so this list may be short.',
  'missed.youtube': 'YouTube could not answer this time, so this list may be short.',
  checking: 'Checking',
  'playsFrom.download': "This server adds every song it plays to the library, so a song's version can't be chosen here.",
  'playsFrom.file': "This song plays from a file in your library, so its version can't be chosen here.",
  busy: 'This song is being added to your library right now. You can choose its version once that finishes.',
  'footer.note': 'The version you choose plays for everyone on this server, on every device.',
  'footer.undo': "Go back to Octo's pick",
  'pick.unreachable': 'Could not reach your server. Try again.',
};
const OURS = {
  'menu.row': 'menuRow', 'sheet.title': 'title', 'sheet.done': 'done', 'section.playing': 'playingNow',
  'section.others': 'otherVersions', 'picked.mine': 'yourPick', 'picked.someone': 'pickedBySomeone',
  'picked.earlier': 'pickFromBefore', 'picked.octo': 'octosPick', nextStart: 'nextStart',
  'kind.release': 'kindRelease', 'kind.musicVideo': 'kindMusicVideo', 'kind.video': 'kindVideo',
  looking: 'looking', couldNotReach: 'couldNotReach', serverUnreachable: 'serverUnreachable',
  tryAgain: 'tryAgain', nothing: 'nothing', 'missed.youtubeMusic': 'missedYouTubeMusic',
  'missed.youtube': 'missedYouTube', checking: 'checking', 'playsFrom.download': 'playsFromDownload',
  'playsFrom.file': 'playsFromFile', busy: 'busy', 'footer.note': 'note', 'footer.undo': 'goBack',
  'pick.unreachable': 'pickUnreachable',
};

// The apps' answers, as their fixture lists them.
const ANSWERS = {
  picked: { id: 'X', playsFrom: 'stream', playing: { videoId: 'v1', title: 'Song', channel: 'Artist - Topic', duration: 215, kind: 'release', picked: 'person', pickedBy: 'ede', mine: false, pickedAt: '2026-11-14T10:00:00Z' }, heardVideoId: 'v0', busy: false, version: [{ videoId: 'v2', title: 'Song (Live)', channel: 'Artist', duration: 240, kind: 'video' }], missed: ['youtubeMusic'], ids: ['X', 'Y'] },
  file: { id: 'X', playsFrom: 'file', playing: { videoId: 'v9', title: null, channel: null, duration: null, kind: null, picked: 'octo', pickedBy: null, mine: false, pickedAt: null }, busy: true, version: [], missed: [], ids: ['X'] },
  download: { id: 'X', playsFrom: 'download', busy: false, version: [], missed: [], ids: ['X'] },
  octo: { id: 'X', playsFrom: 'stream', playing: { videoId: 'v1', title: 'Song', channel: 'Artist - Topic', duration: 215, kind: 'release', picked: 'octo', pickedBy: null, mine: false, pickedAt: null }, busy: false, version: [{ videoId: 'v2', title: 'Song (Live)', channel: 'Artist', duration: 240, kind: 'video' }, { videoId: 'v3', title: 'Song (Sped Up)', channel: 'Fan', duration: 180, kind: 'video' }], missed: [], ids: ['X'] },
  afterPick: { id: 'X', playsFrom: 'stream', playing: { videoId: 'v2', title: 'Song (Live)', channel: 'Artist', duration: 240, kind: 'video', picked: 'person', pickedBy: 'winters', mine: true, pickedAt: '2026-11-14T10:05:00Z' }, busy: false, version: [{ videoId: 'v1', title: 'Song', channel: 'Artist - Topic', duration: 215, kind: 'release' }, { videoId: 'v3', title: 'Song (Sped Up)', channel: 'Fan', duration: 180, kind: 'video' }], missed: [], ids: ['X', 'Y'] },
  empty: { id: 'X', playsFrom: 'stream', playing: { videoId: 'v1', title: 'Song', channel: 'Artist - Topic', duration: 215, kind: 'release', picked: 'octo', pickedBy: null, mine: false, pickedAt: null }, busy: false, version: [], missed: [], ids: ['X'] },
  unreached: { id: 'X', playsFrom: 'stream', playing: { videoId: 'v1', title: 'Song', channel: 'Artist - Topic', duration: 215, kind: 'release', picked: 'octo', pickedBy: null, mine: false, pickedAt: null }, busy: false, version: [], missed: ['youtubeMusic', 'youtube'], ids: ['X'] },
  busy: { id: 'X', playsFrom: 'stream', playing: { videoId: 'v2', title: 'Song (Live)', channel: 'Artist', duration: 240, kind: 'video', picked: 'person', pickedBy: 'winters', mine: true, pickedAt: '2026-11-14T10:05:00Z' }, busy: true, version: [{ videoId: 'v1', title: 'Song', channel: 'Artist - Topic', duration: 215, kind: 'release' }], missed: [], ids: ['X'] },
  earlier: { id: 'X', playsFrom: 'stream', playing: { videoId: 'v1', title: 'Song', channel: 'Artist - Topic', duration: 215, kind: 'release', picked: 'earlier', pickedBy: null, mine: false, pickedAt: null }, busy: false, version: [{ videoId: 'v2', title: 'Song (Live)', channel: 'Artist', duration: 240, kind: 'video' }], missed: ['youtube'], ids: ['X'] },
  otherSong: { id: 'Z', playsFrom: 'stream', busy: false, version: [], missed: [], ids: ['Z'] },
};

const SONG = { id: 'X', title: 'Song', artist: 'Artist', cover: '' };

// Runs events from a closed panel, checking what each step expects.
function run(steps) {
  let state = rules.VERSIONS_CLOSED;
  for (const [event, expect = {}] of steps) {
    state = rules.versionsOn(state, event);
    const view = rules.versionsView(state);
    const shown = state.kind === 'shown';
    const facts = {
      state: state.kind,
      message: view.line ?? null,
      // Made in this realm, so it compares with the expected lists.
      rows: Array.from(view.versions || [], row => row.videoId),
      playing: view.playing?.videoId ?? null,
      canUndo: shown ? rules.versionCanUndo(state) : false,
      empty: view.empty ?? null,
      checking: shown ? state.checking : null,
      refused: shown ? state.refused : null,
      refusal: shown ? state.refusal : null,
    };
    for (const [name, value] of Object.entries(expect)) {
      assert.deepEqual(facts[name], value, `${JSON.stringify(event)}: ${name}`);
    }
  }
  return state;
}
const open = { type: 'open', song: SONG };
const listed = name => ({ type: 'listed', answer: ANSWERS[name] });
const picked = name => ({ type: 'picked', answer: ANSWERS[name] });

test('every word is the apps\' word', () => {
  for (const [key, words] of Object.entries(APP_WORDS)) {
    assert.equal(rules.VERSION_WORDS[OURS[key]], words, key);
  }
});

test('the song line, lengths and row details read as the apps\'', () => {
  assert.equal(rules.versionSongLine('Song', 'Artist'), 'Song by Artist');
  assert.equal(rules.versionSongLine('Song', ''), 'Song');
  assert.equal(rules.versionSongLine('Song', '  '), 'Song');
  for (const [seconds, text] of [[0, '0:00'], [65, '1:05'], [215, '3:35'], [3600, '60:00']]) {
    assert.equal(rules.versionLength(seconds), text);
  }
  const details = [
    ['Artist - Topic', 215, 'release', 'Artist - Topic · 3:35 · Official audio'],
    ['Artist', 240, 'musicVideo', 'Artist · 4:00 · Music video'],
    [null, 65, 'video', '1:05 · Video'],
    ['  ', null, 'podcast', ''],
    ['Fan', null, null, 'Fan'],
  ];
  for (const [channel, duration, kind, text] of details) {
    assert.equal(rules.versionRowDetail(channel, duration, kind), text);
  }
});

test('the note under the version playing says who picked it and when it plays', () => {
  const notes = [
    [{ videoId: 'v1', picked: 'person', mine: true, pickedBy: 'winters' }, null, 'Your pick'],
    [{ videoId: 'v1', picked: 'person', mine: false, pickedBy: 'ede' }, 'v0', 'Picked by ede · Plays from your next start'],
    [{ videoId: 'v1', picked: 'person', mine: false, pickedBy: null }, null, 'Picked by someone on this server'],
    [{ videoId: 'v1', picked: 'earlier', mine: false, pickedBy: null }, null, 'A pick from before'],
    [{ videoId: 'v1', picked: 'octo', mine: false, pickedBy: null }, 'v1', "Octo's pick"],
    [{ videoId: 'v1', picked: 'later', mine: false, pickedBy: null }, null, "Octo's pick"],
  ];
  for (const [playing, heard, text] of notes) {
    assert.equal(rules.versionPlayingNote(playing, heard), text);
  }
});

test('a listing shows the video playing and the others', () => {
  run([
    [open, { state: 'looking', message: 'Looking on YouTube', rows: [] }],
    [listed('octo'), { state: 'shown', playing: 'v1', rows: ['v2', 'v3'], canUndo: false, message: null, empty: null, checking: null }],
  ]);
});

test('one pick at a time, and its answer becomes the panel', () => {
  run([
    [open], [listed('octo')],
    [{ type: 'pick', video: 'v2' }, { checking: 'v2' }],
    [{ type: 'pick', video: 'v3' }, { checking: 'v2' }],
    [{ type: 'undo' }, { checking: 'v2' }],
    [picked('afterPick'), { state: 'shown', playing: 'v2', rows: ['v1', 'v3'], checking: null, canUndo: true }],
  ]);
});

test('the video playing and a video not listed are not picks', () => {
  run([
    [open], [listed('octo')],
    [{ type: 'pick', video: 'v1' }, { checking: null }],
    [{ type: 'pick', video: 'v9' }, { checking: null }],
  ]);
});

test('a refused pick shows the server\'s words under its row', () => {
  const state = run([
    [open], [listed('octo')],
    [{ type: 'pick', video: 'v2' }, { checking: 'v2' }],
    [{ type: 'pickFailed', message: "That video can't be played here. Pick another." },
      { checking: null, refused: 'v2', refusal: "That video can't be played here. Pick another.", state: 'shown' }],
  ]);
  const html = rules.versionsHtml(state);
  assert.match(html, /data-ver-pick="v2"[\s\S]*?<\/button><div class="ver-refusal" role="alert">[\s\S]*?That video can&#39;t be played here\. Pick another\./);
  run([
    [open], [listed('octo')], [{ type: 'pick', video: 'v2' }],
    [{ type: 'pickFailed', message: 'x' }],
    [{ type: 'pick', video: 'v3' }, { checking: 'v3', refused: null, refusal: null }],
  ]);
});

test('going back is a pick of Octo\'s own', () => {
  run([
    [open],
    [listed('picked'), { state: 'shown', playing: 'v1', rows: ['v2'], canUndo: true, message: 'YouTube Music could not answer this time, so this list may be short.' }],
    [{ type: 'undo' }, { checking: 'auto' }],
    [{ type: 'pickFailed', message: "Could not reach YouTube to find Octo's pick. Try again in a moment." },
      { checking: null, refused: 'auto', refusal: "Could not reach YouTube to find Octo's pick. Try again in a moment." }],
    [{ type: 'undo' }, { checking: 'auto', refused: null }],
    [picked('octo'), { playing: 'v1', canUndo: false, checking: null, rows: ['v2', 'v3'], message: null }],
  ]);
});

test('a pick from before can be undone, and a missed YouTube says the list may be short', () => {
  run([[open], [listed('earlier'), { canUndo: true, message: 'YouTube could not answer this time, so this list may be short.', rows: ['v2'] }]]);
});

test('nothing found, no source answered, and the server\'s refusal', () => {
  run([[open], [listed('empty'), { state: 'shown', rows: [], empty: 'No other versions found.', message: null, playing: 'v1' }]]);
  run([
    [open],
    [listed('unreached'), { state: 'couldNotReach', message: 'Could not reach YouTube just now.' }],
    [{ type: 'retry' }, { state: 'looking' }],
    [{ type: 'listFailed', message: null }, { state: 'couldNotReach', message: 'Could not reach your server just now.' }],
    [{ type: 'retry' }, { state: 'looking' }],
    [{ type: 'listFailed', message: "This song can't be given another version" }, { state: 'unavailable', message: "This song can't be given another version" }],
    [{ type: 'retry' }, { state: 'unavailable' }],
  ]);
});

test('busy keeps the playing row and going back; a file or download mode lists none', () => {
  run([
    [open],
    [listed('busy'), { state: 'shown', rows: [], playing: 'v2', message: 'This song is being added to your library right now. You can choose its version once that finishes.', canUndo: true, empty: null }],
    [{ type: 'pick', video: 'v1' }, { checking: null }],
    [{ type: 'undo' }, { checking: 'auto' }],
  ]);
  run([
    [open],
    [listed('file'), { state: 'shown', rows: [], playing: null, message: "This song plays from a file in your library, so its version can't be chosen here.", canUndo: false, empty: null }],
    [{ type: 'undo' }, { checking: null }],
    [open, { state: 'looking' }],
    [listed('download'), { state: 'shown', rows: [], playing: null, message: "This server adds every song it plays to the library, so a song's version can't be chosen here.", canUndo: false }],
  ]);
});

test('an answer for another song is not taken, and a late answer after closing changes nothing', () => {
  run([
    [open],
    [listed('otherSong'), { state: 'looking' }],
    [listed('octo'), { state: 'shown' }],
    [{ type: 'pick', video: 'v2' }, { checking: 'v2' }],
    [picked('otherSong'), { checking: 'v2', playing: 'v1' }],
  ]);
  run([
    [open], [listed('octo')], [{ type: 'pick', video: 'v2' }],
    [{ type: 'close' }, { state: 'closed' }],
    [picked('afterPick'), { state: 'closed' }],
    [{ type: 'pickFailed', message: 'x' }, { state: 'closed' }],
  ]);
});

test('the panel draws the playing row as chosen and the others as buttons', () => {
  const shown = run([[open], [listed('picked')]]);
  const html = rules.versionsHtml(shown);
  assert.match(html, /<h4 class="ver-title" id="ver-title">Choose the version<\/h4>/);
  assert.match(html, /Song by Artist/);
  assert.match(html, /id="ver-done"[^>]*>Done<\/button>/);
  // The version playing: the chosen row, with its filled check, and never a button.
  assert.match(html, /<div class="ver-row ver-playing" aria-current="true">[\s\S]*?Artist - Topic · 3:35 · Official audio[\s\S]*?Picked by ede · Plays from your next start[\s\S]*?class="ver-mark"[^>]*><svg[^>]*data-icon="i-check"/);
  assert.match(html, /<button type="button" class="ver-row ver-pick"\s+data-ver-pick="v2"/);
  assert.match(html, /<h5 class="ver-section">Playing now<\/h5>[\s\S]*<h5 class="ver-section">Other versions<\/h5>/);
  assert.match(html, /YouTube Music could not answer this time/);
  assert.match(html, /class="ver-foot"><p class="ver-note">The version you choose plays for everyone on this server, on every device\.<\/p><button[^>]*id="ver-undo"[\s\S]*?Go back to Octo&#39;s pick/);

  const checking = rules.versionsOn(shown, { type: 'pick', video: 'v2' });
  const picking = rules.versionsHtml(checking);
  assert.match(picking, /class="ver-row ver-pick checking"[\s\S]*?aria-busy="true"[\s\S]*?<span class="ver-row-detail">Checking<\/span>[\s\S]*?data-icon="i-circle-notch"/);
  assert.match(picking, /id="ver-undo" data-ver-focus="undo" aria-disabled="true"/, 'going back waits on the pick');

  const undoing = rules.versionsHtml(rules.versionsOn(shown, { type: 'undo' }));
  assert.match(undoing, /id="ver-undo"[^>]*aria-busy="true"><svg[^>]*data-icon="i-circle-notch"/);
  assert.match(undoing, /class="ver-row ver-pick waiting"/);

  const octo = rules.versionsHtml(run([[open], [listed('octo')]]));
  assert.doesNotMatch(octo, /ver-undo/, "no way back while Octo's pick plays");
  assert.match(octo, /Octo&#39;s pick/);

  const looking = rules.versionsHtml(run([[open]]));
  assert.match(looking, /class="ver-line" role="status"><svg[^>]*data-icon="i-circle-notch"[\s\S]*?Looking on YouTube/);
  assert.doesNotMatch(looking, /ver-foot/);

  const failed = rules.versionsHtml(run([[open], [{ type: 'listFailed', message: null }]]));
  assert.match(failed, /class="ver-line error" role="alert">[\s\S]*?Could not reach your server just now\./);
  assert.match(failed, /id="ver-retry"[\s\S]*?Try again/);

  const refused = rules.versionsHtml(run([[open], [{ type: 'listFailed', message: "This song can't be given another version" }]]));
  assert.doesNotMatch(refused, /ver-retry/);

  assert.equal(rules.versionsHtml(rules.VERSIONS_CLOSED), '');
});

// ---- The panel's calls ------------------------------------------------------------------------

function fakeElement(id) {
  return {
    id,
    hidden: true,
    innerHTML: '',
    listeners: [],
    addEventListener(type, fn) { this.listeners.push(fn); },
    contains: () => false,
    querySelectorAll: () => [],
    scrollIntoView() {},
    focus() {},
  };
}

// The page block against a scripted admin API: `replies` answers each call in turn.
function page(replies) {
  const elements = { 'find-versions': fakeElement('find-versions'), 'find-look': fakeElement('find-look'), 'ver-done': fakeElement('ver-done') };
  const calls = [];
  const context = {
    ...helpers,
    finder: { token: 0, timer: null, look: null },
    findEl: id => elements[id] ?? null,
    clearTimeout() {},
    window: { matchMedia: () => ({ matches: true }) },
    document: { activeElement: null, addEventListener() {} },
    encodeURIComponent,
    console: { warn() {} },
    parityJson: body => ({ method: 'POST', body: JSON.stringify(body) }),
    parityFetch: async (url, options = {}) => {
      calls.push({ url, method: options.method || 'GET', body: options.body ? JSON.parse(options.body) : null });
      const reply = replies.shift();
      if (reply instanceof Error) throw reply;
      return { ok: reply.status === 200, status: reply.status, json: async () => reply.body };
    },
  };
  vm.createContext(context);
  vm.runInContext(errorsBlock, context);
  const api = vm.runInContext(`${pageBlock}
    ({ openVersions, chooseVersion, closeVersions, get state() { return versions.state; } })`, context);
  return { api, calls, holder: elements['find-versions'], look: elements['find-look'] };
}

test('the panel lists, picks, goes back and shows a refusal through /api/admin/versions', async () => {
  const p = page([
    { status: 200, body: ANSWERS.octo },
    { status: 200, body: ANSWERS.afterPick },
    { status: 409, body: { error: "Could not reach YouTube to find Octo's pick. Try again in a moment." } },
    new Error('offline'),
    { status: 200, body: ANSWERS.octo },
  ]);
  p.look.hidden = false;
  await p.api.openVersions(' X ', { title: 'Song', artist: 'Artist', cover: '/c.jpg' });
  assert.equal(p.look.hidden, true, 'a look closes');
  assert.equal(p.holder.hidden, false);
  assert.deepEqual(p.calls[0], { url: '/api/admin/versions?id=X', method: 'GET', body: null });
  assert.equal(p.api.state.kind, 'shown');
  assert.match(p.holder.innerHTML, /src="\/c\.jpg"/);

  await p.api.chooseVersion('v2');
  assert.deepEqual(p.calls[1], { url: '/api/admin/versions', method: 'POST', body: { id: 'X', video: 'v2' } });
  assert.equal(p.api.state.answer.playing.videoId, 'v2');
  assert.match(p.holder.innerHTML, /Your pick/);

  await p.api.chooseVersion('v1');
  assert.equal(p.api.state.refused, 'v1');
  assert.equal(p.api.state.refusal, "Could not reach YouTube to find Octo's pick. Try again in a moment.");

  await p.api.chooseVersion(null);
  assert.deepEqual(p.calls[3].body, { id: 'X', video: 'auto' });
  assert.equal(p.api.state.refused, 'auto');
  assert.equal(p.api.state.refusal, 'Could not reach your server. Try again.');

  await p.api.chooseVersion(null);
  assert.equal(p.api.state.answer.playing.picked, 'octo');
  assert.doesNotMatch(p.holder.innerHTML, /ver-undo/);

  // The video playing is not a pick: nothing is sent.
  await p.api.chooseVersion('v1');
  assert.equal(p.calls.length, 5);

  p.api.closeVersions();
  assert.equal(p.holder.hidden, true);
  assert.equal(p.holder.innerHTML, '');
});

test('a listing the server refuses shows its words; one that fails offers Try again', async () => {
  const refused = page([{ status: 409, body: { error: "This song can't be given another version" } }]);
  await refused.api.openVersions('lib1', { title: 'Song' });
  assert.equal(refused.api.state.kind, 'unavailable');
  assert.match(refused.holder.innerHTML, /This song can&#39;t be given another version/);

  const down = page([{ status: 502, body: null }]);
  await down.api.openVersions('X', { title: 'Song' });
  assert.equal(down.api.state.kind, 'couldNotReach');
  assert.match(down.holder.innerHTML, /Could not reach your server just now\.[\s\S]*Try again/);
});
