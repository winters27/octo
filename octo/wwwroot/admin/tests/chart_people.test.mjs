// Runs the dashboard's per-person chart block (the part of admin.js between `let chartPeople`
// and `function relativeTime`) against a fake of the page and of the admin API: each change saves
// at once, one run per person, and a refused save puts the row back as the server has it.
//
//   node --test octo/wwwroot/admin/tests/

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8').replace(/\r\n/g, '\n');

function between(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} is in admin.js`);
  return source.slice(start, end);
}

const errors = between('// ── Errors', '// ── end Errors');
const saving = between('// ── Saving', '// ── end Saving');
const charts = between('let chartPeople = null;', 'function relativeTime');

const until = async (check, what) => {
  for (let i = 0; i < 400 && !check(); i += 1) await new Promise(resolve => setImmediate(resolve));
  assert.ok(check(), what);
};

function element(extra = {}) {
  return {
    value: '',
    hidden: false,
    innerHTML: '',
    className: '',
    textContent: '',
    replaceChildren() {},
    addEventListener() {},
    ...extra,
  };
}

// A server that keeps each person's row and a revision, refuses a PUT built on an older one with a
// 409 that carries the latest rows, and can hold a PUT open until `release()` is called for it.
function load({ people, holdFor = null, refuse = null }) {
  const server = people.map(p => ({ pinned: [], notOnAppleMusic: [], ...p }));
  const holder = element();
  const country = element({ value: 'auto' });
  const pins = [element(), element(), element()];
  const byId = {
    'charts-people': element(),
    'charts-people-note': holder,
    'charts-person': element(),
    'charts-person-country': country,
    'charts-person-label': element(),
  };
  const puts = [];
  const marks = [];
  let release = () => {};
  const held = new Promise(resolve => { release = resolve; });
  const context = {
    document: {
      getElementById: id => byId[id] ?? null,
      querySelector: () => element(),
      querySelectorAll: selector => (selector.endsWith('.charts-pin') ? pins : []),
      createElement: () => element(),
      addEventListener() {},
    },
    window: { addEventListener() {} },
    chartsInfo: { countries: ['br', 'jp', 'kr', 'de'], country: { used: 'us' } },
    regionName: code => code,
    icon: () => '',
    esc: text => text,
    srAlert: null,
    renderChartStatus() {},
    refreshChartCountries() {},
    syncDependents() {},
    console: { warn() {}, log() {} },
    setTimeout,
    clearTimeout,
  };
  vm.createContext(context);
  vm.runInContext(`${errors}\n${saving}\n${charts}`, context);
  vm.runInContext('INLINE_SETTLE_MS = 0', context);
  context.savedMark = (row, options) => marks.push({ row, error: options?.error });
  context.refreshChartCountries = () => {};
  context.api = async (url, options = {}) => {
    if (options.method !== 'PUT') return { ok: false, status: 404, json: async () => ({}), clone() { return this; } };
    const sent = JSON.parse(options.body);
    puts.push(sent);
    if (holdFor === sent.user && puts.filter(p => p.user === sent.user).length === 1) await held;
    const row = server.find(p => p.user === sent.user);
    const reply = (status, body) => ({ ok: status < 400, status, json: async () => body, clone() { return this; } });
    if (refuse) return reply(refuse.status, refuse.body);
    if (sent.revision !== row.revision) {
      return reply(409, { error: 'Changed elsewhere just now; showing the latest.', people: server.map(p => ({ ...p })) });
    }
    row.country = sent.country;
    row.pinned = sent.pinned;
    row.revision += 1;
    return reply(200, { people: server.map(p => ({ ...p })) });
  };
  vm.runInContext(
    `chartPeople = ${JSON.stringify({ people: server })}; chartPeopleUser = ${JSON.stringify(people[0].user)};`,
    context,
  );
  const run = code => vm.runInContext(code, context);
  return {
    server, puts, marks, holder, country, byId, release, run,
    choose: value => { country.value = value; return run('saveChartPeople()'); },
    shown: () => run('chartPeople').people,
    row: user => run('chartPeople').people.find(p => p.user === user),
  };
}

test("a change made while a save is out goes in a second save built on the first answer's revision", async () => {
  const page = load({ people: [{ user: 'anna', country: 'auto', revision: 3 }], holdFor: 'anna' });

  const first = page.choose('br');
  await until(() => page.puts.length === 1, 'the first save is out');
  const second = page.choose('jp');
  page.release();
  await Promise.all([first, second]);

  assert.deepEqual(
    page.puts.map(put => [put.country, put.revision]),
    [['br', 3], ['jp', 4]],
  );
  assert.equal(page.row('anna').revision, 5);
  assert.equal(page.row('anna').country, 'jp');
  assert.equal(page.marks.length, 1, 'one tick for the run');
  assert.equal(page.marks[0].error, undefined);
  assert.equal(page.marks[0].row, page.byId['charts-people'], 'the tick sits on the people row');
});

test('a refused save shows the latest row, says why, and drops the changes queued behind it', async () => {
  const page = load({ people: [{ user: 'anna', country: 'auto', revision: 3 }], holdFor: 'anna' });
  page.server[0].country = 'kr';
  page.server[0].revision = 9;

  const first = page.choose('br');
  await until(() => page.puts.length === 1, 'the save is out');
  const queued = page.choose('jp');
  page.release();
  await Promise.all([first, queued]);

  assert.equal(page.puts.length, 1, 'the change queued behind the refused one is never sent');
  assert.equal(page.row('anna').country, 'kr');
  assert.equal(page.row('anna').revision, 9);
  assert.equal(page.country.value, 'kr', 'the row is drawn again from the latest');
  assert.equal(page.marks.length, 1);
  assert.equal(page.marks[0].error.message, 'Changed elsewhere just now; showing the latest.');

  await page.choose('de');
  assert.deepEqual(page.puts.map(put => [put.country, put.revision]), [['br', 3], ['de', 9]], 'a save made after builds on the latest row');
});

test('a refusal whose words are engine text shows the fixed words', async () => {
  const person = [{ user: 'anna', country: 'auto', revision: 3 }];
  const failing = load({ people: person, refuse: { status: 500, body: { error: 'HTTP 500 from storage' } } });
  await failing.choose('br');
  assert.equal(failing.marks[0].error.message, 'Not saved. Try again in a moment.');
  assert.equal(failing.country.value, 'auto', 'the row is put back');

  const conflict = load({
    people: person,
    refuse: { status: 409, body: { error: '409 conflict', people: [{ user: 'anna', country: 'kr', pinned: [], revision: 9 }] } },
  });
  await conflict.choose('br');
  assert.equal(conflict.marks[0].error.message, 'Changed elsewhere just now; showing the latest.');
  assert.equal(conflict.row('anna').country, 'kr');
});

test('two people save at once, each in its own run and on its own revision', async () => {
  const page = load({
    people: [{ user: 'anna', country: 'auto', revision: 3 }, { user: 'ben', country: 'auto', revision: 7 }],
    holdFor: 'anna',
  });

  const anna = page.choose('br');
  await until(() => page.puts.length === 1, "anna's save is out");
  page.run("chartPeopleUser = 'ben'");
  await page.choose('jp');
  assert.deepEqual(page.puts.map(put => [put.user, put.revision]), [['anna', 3], ['ben', 7]], 'ben did not wait for anna');

  page.release();
  await anna;
  assert.equal(page.row('anna').country, 'br');
  assert.equal(page.row('ben').country, 'jp');
  assert.equal(page.marks.length, 2);
  assert.ok(page.marks.every(mark => mark.error === undefined));
});

test('choosing what the person already has sends nothing', async () => {
  const page = load({ people: [{ user: 'anna', country: 'br', pinned: [], revision: 3 }] });
  await page.choose('br');
  assert.equal(page.puts.length, 0);
});

test('a read made while the shown person saves is not drawn over their row', async () => {
  const page = load({ people: [{ user: 'anna', country: 'auto', revision: 3 }], holdFor: 'anna' });
  const saving = page.choose('br');
  await until(() => page.puts.length === 1, 'the save is out');
  const before = page.run('chartPeople');

  page.run("api = async () => ({ ok: true, status: 200, json: async () => ({ people: [{ user: 'anna', country: 'auto', pinned: [], revision: 3 }] }), clone() { return this; } })");
  const read = page.run('loadChartPeople()');
  await Promise.race([read, until(() => false, '').catch(() => {})]);
  assert.equal(page.run('chartPeople'), before, 'the older read was not stored');
  page.release();
  await saving.catch(() => {});
});
