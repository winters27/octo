// The lint helper `lib/source_text.mjs`: comment stripping that never cuts inside a string, a
// template or a regular expression, the literal list, the visible-text reader, and the pending and
// floor checks every lint ends with.
//
//   node --test octo/wwwroot/admin/tests/source_text.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { atLeast, pendingCheck, stringLiterals, stripComments, visibleText } from './lib/source_text.mjs';

const read = name => readFileSync(new URL(`../${name}`, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const sample = name => readFileSync(new URL(`./fixtures/lint/${name}`, import.meta.url), 'utf8').replace(/\r\n/g, '\n');

test('stripComments keeps the text after a URL string on the same line', () => {
  const line = "const u = 'https://ntfy.sh/x'; fail(`HTTP ${x}`);";
  assert.equal(stripComments(line), line);
  assert.equal(stripComments(`${line} // why`), `${line} `);
});

test('stripComments removes line and block comments and keeps every line number', () => {
  const js = ['a(); // one', '/* two', 'three */ b();', 'c(); /* four */ d();', '// five', 'e();'].join('\n');
  const out = stripComments(js);
  assert.equal(out.split('\n').length, js.split('\n').length);
  const lines = out.split('\n').map(l => l.trim());
  assert.deepEqual([lines[0], lines[1], lines[2], lines[4], lines[5]], ['a();', '', 'b();', '', 'e();']);
  assert.match(lines[3], /^c\(\);\s+d\(\);$/);
  assert.ok(!out.includes('one') && !out.includes('two') && !out.includes('four') && !out.includes('five'));
});

test('stripComments leaves comment markers inside quotes and templates alone', () => {
  const js = [
    'const a = "// not a comment"; // a comment',
    "const b = '/* nor this */';",
    'const c = `// still text ${x} /* and this */`;',
  ].join('\n');
  const out = stripComments(js).split('\n');
  assert.equal(out[0].trim(), 'const a = "// not a comment";');
  assert.equal(out[1], "const b = '/* nor this */';");
  assert.equal(out[2], 'const c = `// still text ${x} /* and this */`;');
});

test('stripComments follows a nested template with its own quotes and comment markers', () => {
  const js = "const t = `a ${b ? `c // d` : 'e // f'} g`; // gone\nconst after = 1;";
  assert.equal(stripComments(js), "const t = `a ${b ? `c // d` : 'e // f'} g`; \nconst after = 1;");
});

test('stripComments does not read the // inside a regular expression as a comment', () => {
  const js = ['const a = /[//]x/g.test(s); // gone', 'const b = /a\\/\\//.test(s);', 'const c = x / 2; // gone', 'const d = (y) / 4 + z / 8;'].join('\n');
  const out = stripComments(js).split('\n');
  assert.equal(out[0], 'const a = /[//]x/g.test(s); ');
  assert.equal(out[1], 'const b = /a\\/\\//.test(s);');
  assert.equal(out[2], 'const c = x / 2; ');
  assert.equal(out[3], 'const d = (y) / 4 + z / 8;');
});

test('stripComments leaves each real file as JavaScript that still compiles, with every line in place', () => {
  for (const name of ['admin.js', 'crashes.js', 'listening.js']) {
    const source = read(name);
    const stripped = stripComments(source);
    assert.equal(stripped.split('\n').length, source.split('\n').length, `${name} keeps its line count`);
    assert.doesNotThrow(() => new vm.Script(stripped), `${name} compiles after stripping`);
    assert.ok(stripped.length < source.length, `${name} had comments to remove`);
  }
});

test('stringLiterals lists quoted and template literals with their words and lines', () => {
  const js = ["const a = 'it\\'s';", 'const b = "two";', 'const c = `x ${y} z`;', 'const d = `a ${b ? `c` : \'d\'} e`;', "const e = /not a string '/.test(s);"].join('\n');
  const lits = stringLiterals(js);
  assert.deepEqual(lits.map(l => [l.raw, l.text, l.line]), [
    ["'it\\'s'", "it's", 1],
    ['"two"', 'two', 2],
    ['`x ${y} z`', 'x {} z', 3],
    ['`a ${b ? `c` : \'d\'} e`', 'a {} e', 4],
    ['`c`', 'c', 4],
    ["'d'", 'd', 4],
  ]);
});

test('stringLiterals decodes escapes and keeps a multi-line template on its first line', () => {
  const js = 'x("a\\nb\\u0041\\x41");\ny(`one\n${two}\nthree`);';
  const lits = stringLiterals(js);
  assert.equal(lits[0].text, 'a\nbAA');
  assert.deepEqual([lits[1].text, lits[1].line], ['one\n{}\nthree', 2]);
});

test('stringLiterals finds literals in every real file', () => {
  atLeast('admin.js literals', stringLiterals(read('admin.js')), 3000);
  atLeast('crashes.js literals', stringLiterals(read('crashes.js')), 150);
  atLeast('listening.js literals', stringLiterals(read('listening.js')), 150);
});

test('visibleText reads text, the five attributes and the ancestors of each', () => {
  const html = [
    '<!DOCTYPE html>',
    '<!-- hidden note -->',
    '<div class="set-card a" data-vocab-allow="slskd">',
    '  <h2 title="Tip &amp; more">Heading</h2>',
    '  <input class="set-input" placeholder="Name" aria-label="Your name" alt="pic" data-restart-label="Soulseek account" name="x" />',
    '  <script>var hidden = "no";</script>',
    '  <p>Line   one',
    '  &lt;two&gt;</p>',
    '</div>',
  ].join('\n');
  const got = visibleText(html);
  assert.deepEqual(got.map(g => [g.text, g.line]), [
    ['Tip & more', 4],
    ['Heading', 4],
    ['Your name', 5],
    ['Name', 5],
    ['pic', 5],
    ['Soulseek account', 5],
    ['Line one <two>', 7],
  ]);
  const heading = got[1].ancestors;
  assert.deepEqual(heading.map(a => a.tag), ['div', 'h2']);
  assert.deepEqual(heading[0].classes, ['set-card', 'a']);
  assert.equal(heading[0].vocabAllow, 'slskd');
  assert.equal(heading[1].vocabAllow, null);
  assert.deepEqual(got[3].ancestors.map(a => a.tag), ['div', 'input']);
  assert.deepEqual(got[3].ancestors[1].classes, ['set-input']);
});

test('visibleText reads data-restart-label, which the restart banner shows', () => {
  const got = visibleText('<input data-restart="true" data-restart-label="Soulseek per-peer timeout" />');
  assert.deepEqual(got.map(g => g.text), ['Soulseek per-peer timeout']);
  const real = visibleText(read('index.html')).filter(g => g.ancestors.at(-1).attrs['data-restart-label'] === g.text);
  atLeast('data-restart-label values in index.html', real, 4);
});

test('visibleText reads the real index.html from the top element down', () => {
  const got = visibleText(read('index.html'));
  atLeast('visible text items in index.html', got, 800);
  assert.ok(got.every(g => g.ancestors.length > 0), 'every item sits inside an element');
  assert.ok(got.every(g => g.text === g.text.trim()), 'texts are trimmed');
});

test('pendingCheck passes when every hit is listed with its exact count', () => {
  const hits = [
    { file: 'admin.js', lineText: 'a();' },
    { file: 'admin.js', lineText: 'a();' },
    { file: 'crashes.js', lineText: 'b();' },
  ];
  pendingCheck(hits, [
    { file: 'admin.js', line: 'a();', count: 2 },
    { file: 'crashes.js', line: 'b();', count: 1 },
  ]);
  pendingCheck([], []);
});

test('pendingCheck keeps two identical trimmed lines in two files as two hits', () => {
  const hits = [{ file: 'admin.js', lineText: 'x();' }, { file: 'crashes.js', lineText: 'x();' }];
  pendingCheck(hits, [{ file: 'admin.js', line: 'x();', count: 1 }, { file: 'crashes.js', line: 'x();', count: 1 }]);
  assert.throws(() => pendingCheck(hits, [{ file: 'admin.js', line: 'x();', count: 2 }]), /wrong count \(listed 2, found 1\)[^\n]*admin\.js/);
  assert.throws(() => pendingCheck(hits, [{ file: 'admin.js', line: 'x();', count: 1 }]), /unlisted hit \(1\): crashes\.js/);
});

test('pendingCheck fails on an unlisted hit', () => {
  assert.throws(() => pendingCheck([{ file: 'admin.js', lineText: 'new();' }], []), /unlisted hit \(1\): admin\.js: "new\(\);"/);
});

test('pendingCheck fails on a stale entry', () => {
  assert.throws(() => pendingCheck([], [{ file: 'admin.js', line: 'gone();', count: 1 }]), /stale entry \(no hit\): admin\.js: "gone\(\);"/);
});

test('pendingCheck fails when a count is not exact, and when an entry is listed twice', () => {
  const hits = [{ file: 'admin.js', lineText: 'a();' }, { file: 'admin.js', lineText: 'a();' }];
  assert.throws(() => pendingCheck(hits, [{ file: 'admin.js', line: 'a();', count: 1 }]), /wrong count \(listed 1, found 2\)/);
  assert.throws(() => pendingCheck(hits, [{ file: 'admin.js', line: 'a();', count: 3 }]), /wrong count \(listed 3, found 2\)/);
  assert.throws(() => pendingCheck(hits, [{ file: 'admin.js', line: 'a();', count: 1 }, { file: 'admin.js', line: 'a();', count: 1 }]), /repeated entry/);
});

test('pendingCheck does not let an entry in another file absorb a hit', () => {
  assert.throws(
    () => pendingCheck([{ file: 'crashes.js', lineText: 'a();' }], [{ file: 'admin.js', line: 'a();', count: 1 }]),
    /stale entry \(no hit\): admin\.js[\s\S]*unlisted hit \(1\): crashes\.js/,
  );
});

test('atLeast fails under its floor and returns the count otherwise', () => {
  assert.equal(atLeast('things', [1, 2, 3], 3), 3);
  assert.equal(atLeast('things', 5, 2), 5);
  assert.throws(() => atLeast('things', [1], 2), /things: found 1, expected at least 2/);
  assert.throws(() => atLeast('things', [], 1), /found 0/);
});

test('the sample script reads as expected: comments gone, every literal listed', () => {
  const js = sample('source-text-sample.js');
  assert.equal(stripComments(js), [
    '',
    "const url = 'https://ntfy.sh/x'; const word = `HTTP ${code}`; ",
    '',
    '',
    "const nested = `a ${ok ? `b // c` : 'd'} e`;",
    'const pattern = /[//]x/g; const divided = total / 2 / 3;',
    '',
  ].join('\n'));
  assert.deepEqual(stringLiterals(js).map(l => [l.text, l.line]), [
    ['https://ntfy.sh/x', 2],
    ['HTTP {}', 2],
    ['a {} e', 5],
    ['b // c', 5],
    ['d', 5],
  ]);
});

test('the sample page reads as expected: styles and scripts skipped, the carrier on the ancestors', () => {
  const got = visibleText(sample('source-text-sample.html'));
  assert.deepEqual(got.map(g => [g.text, g.line]), [['Sample', 3], ['Heading', 6], ['Name', 7], ['Soulseek account', 7]]);
  assert.deepEqual(got[1].ancestors.map(a => [a.tag, a.vocabAllow]), [['html', null], ['body', null], ['section', 'slskd'], ['h2', null]]);
});
