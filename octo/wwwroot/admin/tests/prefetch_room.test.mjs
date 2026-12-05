// Runs the prefetch room line (`prefetchRoomLine`, `renderPrefetchRoom`), the status read that
// draws it (`loadPrefetch`), the Clear handler's error words, and reads the card's markup.
//
//   node --test "octo/wwwroot/admin/tests/*.test.mjs"

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

const read = name => readFileSync(new URL(`../${name}`, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const source = read('admin.js');
const html = read('index.html');

function slice(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} is in admin.js`);
  return source.slice(start, end);
}

function fn(name) {
  const start = source.search(new RegExp(`^(async )?function ${name}\\(`, 'm'));
  assert.ok(start >= 0, `function ${name} is in admin.js`);
  const end = source.indexOf('\n}\n', start);
  assert.ok(end > start, `function ${name} ends`);
  return source.slice(start, end + 3);
}

const esc = new Function(`${slice('const esc = (s)', '\n\n')}\nreturn esc;`)();
const phrases = `${fn('prefetchRoomLine')}\n${fn('renderPrefetchRoom')}`;

const LINK = '<button type="button" class="link-button" data-open-tab="soulseek/downloads-at-once">Downloads at once</button>';

test('room 1 or more reads "N at once now", with the "one fewer" clause only when the room is less than Songs at once', () => {
  const { prefetchRoomLine } = new Function('esc', 'document', `${phrases}\nreturn { prefetchRoomLine };`)(esc, {});
  assert.equal(prefetchRoomLine({ room: 1, atOnce: 1, width: 3, parallelDownloads: 3 }), '1 at once now.');
  assert.equal(prefetchRoomLine({ room: 2, atOnce: 3, width: 3 }), '2 at once now: one fewer than Downloads at once on the Soulseek page.');
  assert.equal(prefetchRoomLine({ room: 3, atOnce: 3, width: 4, parallelDownloads: 4 }), '3 at once now.');
  assert.doesNotMatch(prefetchRoomLine({ room: 1, atOnce: 1, width: 3, parallelDownloads: 3 }), /one fewer/);
});

test('room 0 says nothing downloads ahead, naming the cause by Downloads at once', () => {
  const { prefetchRoomLine } = new Function('esc', 'document', `${phrases}\nreturn { prefetchRoomLine };`)(esc, {});
  const one = 'Nothing downloads ahead while Downloads at once on the Soulseek page is 1.';
  assert.equal(prefetchRoomLine({ room: 0, atOnce: 3, width: 1, parallelDownloads: 1 }), one);
  assert.equal(prefetchRoomLine({ room: 0, atOnce: 1, width: 1, parallelDownloads: 0 }), one);
  assert.equal(prefetchRoomLine({ room: 0, atOnce: 3, width: 1, parallelDownloads: 3 }),
    'Nothing downloads ahead yet: Octo downloads one song at a time until Soulseek has finished a download into its own folder.');
});

test('an answer without the fields draws nothing', () => {
  const { prefetchRoomLine } = new Function('esc', 'document', `${phrases}\nreturn { prefetchRoomLine };`)(esc, {});
  for (const answer of [undefined, null, {}, { ready: 0 }, { room: 1 }, { room: 0 }, { room: 0, atOnce: 3 }, { room: '2', atOnce: 3 }, { room: -1, atOnce: 3, parallelDownloads: 3 }]) {
    assert.equal(prefetchRoomLine(answer), null, JSON.stringify(answer));
  }
});

function holder() {
  return { hidden: true, innerHTML: '', textContent: '' };
}

test('the room line draws with "Downloads at once" as a link button, and hides again with no fields', () => {
  const room = holder();
  const { renderPrefetchRoom } = new Function('esc', 'document', `${phrases}\nreturn { renderPrefetchRoom };`)(esc, {
    getElementById: id => (id === 'prefetch-room' ? room : null),
  });
  renderPrefetchRoom({ room: 2, atOnce: 3, width: 3 });
  assert.equal(room.hidden, false);
  assert.equal(room.innerHTML, `2 at once now: one fewer than ${LINK} on the Soulseek page.`);
  renderPrefetchRoom({ room: 0, atOnce: 3, width: 1, parallelDownloads: 1 });
  assert.equal(room.innerHTML, `Nothing downloads ahead while ${LINK} on the Soulseek page is 1.`);
  renderPrefetchRoom({ room: 1, atOnce: 1, width: 3, parallelDownloads: 3 });
  assert.equal(room.innerHTML, '1 at once now.');
  renderPrefetchRoom({ ready: 0 });
  assert.equal(room.hidden, true);
  assert.equal(room.textContent, '');
  renderPrefetchRoom({ room: 1, atOnce: 1 });
  assert.doesNotThrow(() => new Function('esc', 'document', `${phrases}\nreturn renderPrefetchRoom({ room: 1, atOnce: 1 });`)(esc, { getElementById: () => null }));
});

test('opening the page reads the status and draws the line; a failed read leaves it as it was', async () => {
  const room = holder();
  const answers = [];
  const byId = {
    'prefetch-room': room,
    'prefetch-status': { textContent: '' },
    'prefetch-activity': { hidden: true, replaceChildren() {} },
    'prefetch-clear': { disabled: false },
  };
  const { loadPrefetch } = new Function('document', 'esc', 'api', 'loadKeepReady', `
    ${fn('gigabytes')}
    ${fn('songWords')}
    ${phrases}
    ${fn('loadPrefetch')}
    return { loadPrefetch };
  `)({ getElementById: id => byId[id] ?? null }, esc, async () => answers.shift(), () => {});

  const answer = { ready: 0, usedBytes: 0, capBytes: 21474836480, enabled: true, room: 1, atOnce: 1, width: 3, parallelDownloads: 3 };
  answers.push({ ok: true, json: async () => answer });
  await loadPrefetch();
  assert.equal(room.hidden, false);
  assert.equal(room.innerHTML, '1 at once now.');

  answers.push({ ok: false, json: async () => ({}) });
  await loadPrefetch();
  assert.equal(room.innerHTML, '1 at once now.', 'a failed read changes nothing');

  const { room: omitted, atOnce, width, parallelDownloads, ...older } = answer;
  answers.push({ ok: true, json: async () => older });
  await loadPrefetch();
  assert.equal(room.hidden, true, 'an older server answer hides the line');
});

test('the Clear handler says what failed in people words and does not show raw errors', async () => {
  const text = `${slice('const PREFETCH_CLEAR_FAILED', '\n\n')}\n${slice("document.getElementById('prefetch-clear')?.addEventListener('click', async event => {", '\n});\n')}\n});\n`;
  const fallback = "Couldn't clear the downloaded-ahead songs. Try again in a moment.";
  const run = async api => {
    let handler;
    const notes = [];
    const button = { id: 'button' };
    new Function('document', 'api', 'askConfirm', 'loadPrefetch', 'note', 'failure', 'failureWords', text)(
      { getElementById: id => (id === 'prefetch-clear' ? { addEventListener: (type, listener) => { handler = listener; } } : null) },
      api,
      async () => true,
      async () => {},
      (anchor, message, kind) => notes.push([anchor, message, kind]),
      async (response, words) => Object.assign(new Error(words), { people: true }),
      (error, words) => (error.people ? error.message : words),
    );
    await handler({ currentTarget: button });
    return notes;
  };

  const refused = await run(async () => ({ ok: false, status: 500, json: async () => ({}) }));
  assert.equal(refused.length, 1);
  assert.equal(refused[0][1], fallback);
  assert.equal(refused[0][2], 'error');

  const silent = await run(async () => { throw Object.assign(new Error('boom'), { noAnswer: true }); });
  assert.equal(silent[0][1], fallback);
  assert.doesNotMatch(silent[0][1], /boom|HTTP|Could not clear/);

  const cleared = await run(async () => ({ ok: true, status: 200, json: async () => ({ cleared: 3 }) }));
  assert.deepEqual(cleared.map(([, message, kind]) => [message, kind]), [['Deleted 3 songs.', undefined]]);
});

const form = (() => {
  const start = html.indexOf('<form data-section="prefetch"');
  const end = html.indexOf('</form>', start);
  assert.ok(start > 0 && end > start, 'the prefetch form is in index.html');
  return html.slice(start, end);
})();

function rowOf(id) {
  const at = form.indexOf(`id="${id}"`);
  assert.ok(at > 0, `${id} is in the prefetch form`);
  const opens = [...form.slice(0, at).matchAll(/<div class="set-row[^>]*>/g)];
  const last = opens.at(-1);
  return { index: at, rowIndex: last.index, tag: last[0] };
}

test('the prefetch card: only the switch is open while it is off; rare rows sit in a held fold; Ready now is last', () => {
  assert.doesNotMatch(rowOf('f-prefetch-enabled').tag, /data-depends-on/);
  assert.match(rowOf('f-prefetch-scope').tag, /data-depends-on="f-prefetch-enabled"/);
  assert.match(rowOf('f-prefetch-mixes').tag, /data-depends-on="f-prefetch-enabled"/);
  assert.equal(rowOf('f-prefetch-ready-count').tag, '<div class="set-row sub" data-depends-on="f-prefetch-mixes">');
  assert.ok(form.includes('<details class="set-more" data-depends-on="f-prefetch-enabled">\n              <summary>More settings</summary>'));
  assert.doesNotMatch(rowOf('prefetch-status').tag, /data-depends-on/, 'Ready now is never held');

  const order = ['f-prefetch-enabled', 'f-prefetch-scope', 'f-prefetch-mixes', 'f-prefetch-ready-count']
    .map(id => rowOf(id).index);
  const fold = form.indexOf('<details class="set-more"');
  const folded = ['f-prefetch-count', 'f-prefetch-at-once', 'f-prefetch-pause', 'f-prefetch-cache-gb', 'f-prefetch-keep-days', 'f-prefetch-min-free', 'f-prefetch-folder']
    .map(id => rowOf(id).index);
  const closed = form.indexOf('</details>');
  const ready = rowOf('prefetch-status').index;
  const all = [...order, fold, ...folded, closed, ready];
  assert.deepEqual([...all].sort((a, b) => a - b), all, 'rows are in the new order');
  assert.ok(form.indexOf('id="prefetch-clear"') > closed, 'the Clear button is after the fold');
});

test('Songs at once carries the room line; Folder has no optional marker; the words are the design\'s', () => {
  assert.equal(rowOf('prefetch-room').rowIndex, rowOf('f-prefetch-at-once').rowIndex, 'the room line is in the Songs at once row');
  assert.ok(form.includes('<div class="set-info-d prefetch-room" id="prefetch-room" role="status" aria-live="polite" hidden></div>'));
  assert.ok(form.includes('<label class="set-info-t" for="f-prefetch-folder">Folder</label>'));
  assert.doesNotMatch(form, /optional/i);
  assert.doesNotMatch(form, /lossless/i);

  const section = html.slice(html.indexOf('id="prefetch-section"'), html.indexOf('<form data-section="prefetch"'));
  assert.ok(section.includes('so a song you don\'t own starts in full quality.'));
  assert.ok(form.includes('Octo\'s apps play the ready copy. Other apps play it only when <button type="button" class="link-button" data-open-tab="downloads/songs-you-dont-own">Songs you don\'t own play from</button> is A FLAC download. Off by default.'));
  assert.ok(fn('loadPrefetch').includes('renderPrefetchRoom(status);'));
});
