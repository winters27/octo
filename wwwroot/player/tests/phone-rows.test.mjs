// Song rows on a phone: what a row holds and where its width goes, favoriting from the menu, the
// one row of actions on an album, artist or playlist page, the queue's grip, and a notice that can
// be read over anything.
//   node --test wwwroot/player/tests/phone-rows.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8');
const appSrc = read('../app.js');
const css = read('../phone-rows.css');
const html = read('../index.html');

function appFunction(name) {
  const found = new RegExp(`\\n    (?:async )?function ${name}\\(`).exec(appSrc);
  assert.ok(found, `app.js has ${name}`);
  return appSrc.slice(found.index + 1, appSrc.indexOf('\n    }\n', found.index) + 7);
}

function runApp(names, scope) {
  const context = vm.createContext({ console, setTimeout, ...scope });
  vm.runInContext(`${names.map(appFunction).join('\n')}\nthis.fns = { ${names.join(', ')} };`, context);
  return context.fns;
}

const esc = v => String(v ?? '').replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/"/g, '&quot;');

function rowMaker() {
  return runApp(['trackRowHtml'], {
    esc,
    ui: {},
    engine: { getSnapshot: () => ({ track: { id: 'now' }, playing: false }) },
    fmtTime: s => `${Math.floor(s / 60)}:${String(Math.round(s % 60)).padStart(2, '0')}`,
    isExternalLive: s => Boolean(s.external),
    acq: { phases: new Map() },
    phaseLabel: () => '',
    isInFlightPhase: () => false,
    resolveLandedSongId: id => id,
    renderAddButtonInner: () => 'PLUS',
    renderStarButtons: () => '',
    artImgTag: () => '<img />',
  }).trackRowHtml;
}

test('a row says what it holds: cover or number, a liked mark, the playing song, a length for an outside song', () => {
  const row = rowMaker();
  const loved = row({ id: 's1', title: 'Redbone', artist: 'Childish Gambino', duration: 326, starred: '2026-01-01' }, 0, { showThumb: true });
  assert.match(loved, /class="track-row has-thumb is-loved"/);
  assert.match(loved, /<div class="track-sub"><svg class="ic track-loved" role="img" aria-label="Favorite">/, 'on the artist line, so it takes nothing from the title');
  assert.match(row({ id: 'now', title: 'Stan', duration: 400 }, 1, { showThumb: true }), /class="track-row has-thumb is-playing is-paused"/);

  const albumRow = row({ id: 's2', title: 'Arpeggi', artist: 'Radiohead', duration: 318, starred: 'x' }, 3, { hideAlbum: true, albumArtist: 'Radiohead' });
  assert.match(albumRow, /class="track-row is-loved"/, 'an album row has no cover column');
  assert.match(albumRow, /Arpeggi<svg class="ic track-loved"/, 'with no artist line the mark follows the title');
  assert.doesNotMatch(albumRow, /class="track-sub/);

  const outside = row({ id: 'ext-1', title: 'Outside', artist: 'Band', duration: 65, external: true }, 2, { showThumb: true });
  assert.match(outside, /<span class="track-sub-len">1:05 · <\/span>Band/);
  assert.doesNotMatch(outside, /is-loved/);
  assert.match(row({ id: 'ext-2', title: 'Outside', artist: 'Band', duration: 65, external: true }, 2, { hideAlbum: true, albumArtist: 'Band' }), /class="track-sub is-phone-only"><span class="track-sub-len">1:05<\/span>/);
});

test('the title gets the width: no number beside a cover, no heart column, no ellipsis', () => {
  const phone = css.slice(css.indexOf('@media (max-width: 768px)'));
  assert.match(phone, /\.track-row,\s*\.track-row\.has-cols \{[^}]*grid-template-columns: 44px minmax\(0, 1fr\) auto auto;/);
  assert.match(phone, /\.track-row:not\(\.has-thumb\) \{ grid-template-columns: 26px/);
  assert.match(phone, /\.track-row\.has-thumb \.track-num \{ display: none; \}/);
  assert.match(phone, /\.track-tools > :not\(\.add-lib-btn\):not\(\.track-more-btn\) \{ display: none; \}/);
  assert.match(phone, /\.track-title,\s*\.q-item-title \{[^}]*overflow-wrap: anywhere;[^}]*white-space: normal;/);
  assert.match(phone, /\.track-tools \{ position: relative; z-index: 1; grid-area: 1 \/ 4;/, 'the length never takes a press meant for the dots');
  assert.doesNotMatch(css, /ellipsis|line-clamp|nowrap/);
  assert.match(phone, /\.is-favorites \.track-row\.is-loved \.track-loved \{ display: none; \}/);
  assert.match(phone, /\.is-favorites \.track-row:not\(\.is-loved\)/, 'a song just taken out of Favorites shows it');
  assert.ok(html.indexOf('phone-rows.css') > html.indexOf('/player/player.css'));
  assert.match(read('../sw.js'), /'\/player\/phone-rows\.css'/);
});

function menuPage({ song, queue = [] }) {
  const menu = { hidden: true, innerHTML: '' };
  const said = [];
  const done = [];
  const scope = {
    esc,
    $: id => (id === 'track-menu' ? menu : null),
    doc: { activeElement: null },
    SONG_FIX_WORDS: vm.runInNewContext(`(${/const SONG_FIX_WORDS = (?:Object\.freeze\()?(\{[\s\S]*?\n  \})/.exec(appSrc)[1]})`),
    canOfferSongFix: () => true,
    ui: { userProfile: {} },
    engine: {
      getSnapshot: () => ({ queue }),
      moveTrack: (a, b) => done.push(['move', a, b]),
      removeAt: i => done.push(['remove', i]),
    },
    isExternalLive: s => Boolean(s.external),
    toggleStarSong: async (id, was) => { done.push(['star', id, was]); return true; },
    toast: (text, kind, opts) => said.push({ text, opts }),
    startQuickRadio: () => {},
    isOverlayActive: () => false,
    openOverlay: () => {},
    client: {},
    trackMenuState: null,
    placeTrackMenu: () => {},
    openAddToPlaylistModal: () => {},
    requestAddSong: id => done.push(['add', id]),
  };
  const context = vm.createContext(scope);
  vm.runInContext(`${['openTrackMenu', 'keepMenuPlace', 'keepTrackMenu', 'queuePlaceOf', 'favoriteFromMenu'].map(appFunction).join('\n')}\nthis.open = openTrackMenu;`, context);
  return {
    done,
    said,
    open: opts => { context.open({ song, ...opts }); return [...menu.innerHTML.matchAll(/data-track-menu-action="(\w+)"/g)].map(m => m[1]); },
    act: (id, from) => context.trackMenuState.actions.get(id)(from),
  };
}

test('favoriting leads the song menu, says what it did, and can be undone', async () => {
  const song = { id: 's1', title: 'Redbone' };
  const p = menuPage({ song });
  assert.equal(p.open()[0], 'favorite');
  await p.act('favorite');
  assert.ok(song.starred);
  assert.equal(p.said[0].text, 'Added "Redbone" to Favorites.');
  await p.said[0].opts.onAction();
  assert.equal(song.starred, undefined);
  assert.deepEqual(p.done, [['star', 's1', false], ['star', 's1', true]]);
  assert.equal(menuPage({ song: { id: 'ext-1', title: 'Out', external: true } }).open()[0], 'addLibrary');
});

test('a queued song\'s menu removes it and moves it, only where it can go', () => {
  const queue = [{ id: 'a' }, { id: 'b' }, { id: 'c' }];
  const p = menuPage({ song: { id: 'b', title: 'B' }, queue });
  const middle = p.open({ queueIndex: 1 });
  assert.deepEqual(middle.slice(0, 4), ['favorite', 'queueRemove', 'queueUp', 'queueDown']);
  assert.ok(!middle.includes('enqueue') && !middle.includes('playNext'));
  p.act('queueUp');
  p.act('queueDown');
  p.act('queueRemove');
  assert.deepEqual(p.done, [['move', 1, 0], ['move', 1, 2], ['remove', 1]]);
  assert.ok(!p.open({ queueIndex: 0 }).includes('queueUp'));
  assert.ok(!p.open({ queueIndex: 2 }).includes('queueDown'));
});

test('a queued song\'s menu acts on that song after the queue changed under it', () => {
  const queue = [{ id: 'a' }, { id: 'b' }, { id: 'c' }, { id: 'b' }];
  const p = menuPage({ song: { id: 'b', title: 'B' }, queue });
  p.open({ queueIndex: 1 });
  queue.unshift({ id: 'new' });
  p.act('queueRemove', { dataset: { qMenu: '2' } });
  queue.splice(2, 1);
  p.act('queueRemove', { dataset: { qMenu: '2' } });
  queue.splice(3, 1);
  p.act('queueRemove');
  assert.deepEqual(p.done, [['remove', 2], ['remove', 3]]);
});

test('a page\'s More holds its other actions in order, with their icons, and pressing one presses the real button', () => {
  const pressed = [];
  const button = (text, icon, danger = false) => ({
    dataset: { [text]: '1' },
    textContent: ` ${text} `,
    classList: { contains: c => danger && c === 'btn-danger' },
    querySelector: () => (icon ? { getAttribute: () => icon } : null),
    click: () => pressed.push(text),
  });
  const menu = { innerHTML: '' };
  const stage = { querySelector: sel => (sel.includes('h1') ? { textContent: 'In Rainbows' } : null) };
  const scope = {
    ui: {}, esc, trackMenuState: null, placeTrackMenu: () => {}, $: id => (id === 'track-menu' ? menu : stage),
  };
  const context = vm.createContext(scope);
  vm.runInContext(`${['openPageMenu', 'keepMenuPlace', 'keepTrackMenu'].map(appFunction).join('\n')}\nthis.open = openPageMenu;`, context);
  let list = [button('Start radio', '#pi-radio'), button('Share', '#pi-share'), button('Delete', '', true)];
  context.open({ closest: () => ({ querySelectorAll: () => list }), setAttribute() {} });
  assert.deepEqual([...menu.innerHTML.matchAll(/href="(#pi-[a-z]+)"\/><\/svg><span>([^<]+)</g)].map(m => [m[1], m[2]]), [['#pi-radio', 'Start radio'], ['#pi-share', 'Share'], ['#pi-trash', 'Delete']]);
  assert.match(menu.innerHTML, /menu-sep" role="separator"><\/div><button[^>]*is-danger/);
  context.trackMenuState.actions.get('1')();
  assert.deepEqual(pressed, ['Share']);
  const share = button('Share', '#pi-share');
  share.click = () => pressed.push('Share, drawn again');
  list = [button('Edit tags', '#pi-pencil'), share];
  context.trackMenuState.actions.get('1')({ closest: () => ({ querySelectorAll: () => list }) });
  assert.equal(pressed[1], 'Share, drawn again');
});

test('album, artist and playlist pages keep Play, Shuffle, the heart and More; Add to library stays out of More', () => {
  const album = appFunction('showAlbumDetail');
  const order = ['data-play-detail', 'data-shuffle-detail', "detailHeartHtml('album'", 'pageMoreHtml()', 'in-more" data-album-radio', 'in-more" data-album-discovery', '${detailAddAlbumBtn}', '${albumManageBtns}', 'in-more" data-enqueue-detail', 'in-more" data-share-detail'].map(s => album.lastIndexOf(s));
  assert.ok(order.every(at => at > 0), String(order));
  const shown = album.slice(album.indexOf('<div class="detail-actions">'));
  const places = ['data-play-detail', 'data-shuffle-detail', 'detailHeartHtml', 'pageMoreHtml', 'data-album-radio', 'data-album-discovery-radio', 'detailAddAlbumBtn', 'albumManageBtns', 'data-enqueue-detail', 'data-share-detail'].map(s => shown.indexOf(s));
  assert.deepEqual(places, [...places].sort((a, b) => a - b));
  assert.match(album, /in-more" data-edit-album-tags[\s\S]*in-more" data-edit-album-cover/);
  assert.doesNotMatch(album, /detail-add-btn[^"]*in-more/);
  assert.match(appFunction('showArtistDetail'), /data-artist-play="0"[\s\S]*data-artist-play="1"/);
  assert.match(appFunction('showPlaylistDetail'), /pageMoreHtml\(\)[\s\S]*in-more" data-share-detail[\s\S]*in-more" data-delete-playlist/);
  assert.match(read('../manage.js'), /class="btn in-more" data-m-edit-rules/);
  assert.match(css, /\n\.phone-act,[\s\S]*?\{ display: none; \}/, 'desktop keeps every button');
  assert.match(css, /\.detail-actions \.in-more \{ display: none; \}/);
});

test('an artist page plays every album, shuffled when asked, and once per press', async () => {
  const played = [];
  const btn = { attrs: {}, getAttribute: k => btn.attrs[k] ?? null, setAttribute: (k, v) => { btn.attrs[k] = v; }, removeAttribute: k => { delete btn.attrs[k]; } };
  const scope = {
    ui: { viewNonce: 1, detailArtist: { album: [{ id: 'a' }, { id: 'b' }] } },
    SONGS_QUEUE_CAP: 3,
    client: { getAlbum: async id => ({ song: [{ id: `${id}1` }, { id: `${id}2` }] }) },
    root: { OctoPlayerEngine: { shuffledOrder: n => [...Array(n).keys()].reverse() } },
    playTracksWithUndo: list => played.push(list.map(s => s.id).join()),
    toast: () => {},
  };
  const { playArtistPage } = runApp(['playArtistPage'], scope);
  await Promise.all([playArtistPage(btn, false), playArtistPage(btn, false)]);
  await playArtistPage(btn, true);
  assert.deepEqual(played, ['a1,a2,b1', 'b2,b1,a2']);
  assert.equal(btn.attrs['aria-busy'], undefined);
});

function dragPage(count = 5, height = 60) {
  const sandbox = { window: {} };
  vm.createContext(sandbox);
  vm.runInContext(read('../queue-drag.js'), sandbox);
  const heard = new Map();
  const frames = [];
  const moves = [];
  let ends = 0;
  const classes = () => { const set = new Set(); return { add: c => set.add(c), remove: c => set.delete(c), contains: c => set.has(c) }; };
  const els = Array.from({ length: count }, (_, i) => ({ style: {}, classList: classes(), getBoundingClientRect: () => ({ top: 100 + i * height, height }) }));
  const list = {
    classList: classes(),
    scrollTop: 0, scrollHeight: 2000, clientHeight: 400,
    querySelectorAll: () => els,
    addEventListener: (name, fn) => heard.set(name, fn),
    getBoundingClientRect: () => ({ top: 100, bottom: 500 }),
  };
  const win = { document: {}, getComputedStyle: () => ({ overflowY: 'auto' }), requestAnimationFrame: fn => frames.push(fn), cancelAnimationFrame: () => { frames.length = 0; } };
  const drag = sandbox.window.OctoQueueDrag.createQueueDrag({ list, win, onMove: (a, b) => moves.push([a, b]), onEnd: () => { ends += 1; } });
  const grip = i => ({ closest: sel => (sel === '.q-item' ? els[i] : sel === '[data-q-drag]' ? grip(i) : null) });
  const fire = (name, ev) => heard.get(name)({ pointerId: 1, button: 0, preventDefault() {}, ...ev });
  return { drag, els, list, moves, frames, ends: () => ends, fire, grip };
}

test('a queued song follows the finger by its grip, the rows step aside, and letting go moves it', () => {
  const p = dragPage();
  p.fire('pointerdown', { target: p.grip(0), clientY: 130 });
  p.fire('pointermove', { clientY: 132 });
  assert.equal(p.drag.isDragging(), false, 'a still press is not a drag');
  p.fire('pointermove', { clientY: 255 });
  assert.equal(p.drag.isDragging(), true);
  assert.equal(p.els[0].style.transform, 'translateY(125px)');
  assert.deepEqual(p.els.slice(1, 4).map(e => e.style.transform), ['translateY(-60px)', 'translateY(-60px)', '']);
  p.fire('pointerup', {});
  assert.deepEqual(p.moves, [[0, 2]]);
  assert.equal(p.ends(), 1);
  assert.ok(p.els.every(e => e.style.transform === ''));

  p.fire('pointerdown', { target: p.grip(4), clientY: 370 });
  p.fire('pointermove', { clientY: 120 });
  p.fire('pointercancel', {});
  assert.deepEqual(p.moves, [[0, 2]], 'an interrupted drag changes nothing');
  p.fire('pointerdown', { target: p.grip(2), clientY: 250 });
  p.fire('pointerup', {});
  assert.equal(p.ends(), 2, 'a tap on the grip draws nothing again');
});

test('holding a song at the edge scrolls the queue under it, and the list is not drawn again meanwhile', () => {
  const p = dragPage();
  p.fire('pointerdown', { target: p.grip(1), clientY: 190 });
  p.fire('pointermove', { clientY: 480 });
  for (let i = 0; i < 4; i += 1) p.frames.splice(0).forEach(fn => fn());
  assert.equal(p.list.scrollTop, 36);
  assert.equal(p.els[1].style.transform, 'translateY(326px)');
  p.fire('pointerup', {});
  assert.deepEqual(p.moves, [[1, 4]]);

  const container = { innerHTML: 'held' };
  const { renderQueueList } = runApp(['renderQueueList'], { ui: { queueDrags: new Map([[container, { isDragging: () => true }]]) } });
  renderQueueList(container, { queue: [] }, true);
  assert.equal(container.innerHTML, 'held');
  assert.ok(html.indexOf('queue-drag.js') > 0 && html.indexOf('queue-drag.js') < html.indexOf('/player/app.js'));
  assert.match(css, /\.q-grip \{[^}]*touch-action: none;/);
});

test('a phone notice is solid in every theme', () => {
  const player = read('../player.css');
  assert.match(player, /\.toast \{\s*max-width: none;\s*background: var\(--notice-bg\);\s*backdrop-filter: none;/);
  const colors = [...player.matchAll(/--notice-bg: ([^;]+);/g)].map(m => m[1]);
  assert.equal(colors.length, 3);
  for (const c of colors) assert.match(c, /^#[0-9a-f]{6}$/);
});
