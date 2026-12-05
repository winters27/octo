// The Soulseek page's Smallest file box: typed in megabytes, saved in bytes. Runs the block of
// admin.js between `const mbFromBytes` and `const shareSize` against a fake page.
//
//   node --test octo/wwwroot/admin/tests/min_size.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');

const start = source.indexOf('const mbFromBytes');
const end = source.indexOf('const shareSize', start);
assert.ok(start > 0 && end > start, 'the Smallest file block is in admin.js');
const block = source.slice(start, end);

function page(bytesValue) {
  const bytes = { value: bytesValue };
  const listeners = {};
  const box = { value: '', addEventListener: (type, fn) => { listeners[type] = fn; } };
  const context = {
    document: {
      querySelector: selector => (selector === '[name="Soulseek.MinFileSizeBytes"]' ? bytes : null),
      getElementById: id => (id === 'f-slskd-minsize-mb' ? box : null),
    },
  };
  vm.createContext(context);
  vm.runInContext(block, context);
  const run = expression => vm.runInContext(expression, context);
  return { context, bytes, box, listeners, run };
}

test('bytes show as megabytes with one decimal at most', () => {
  const { run } = page('');
  assert.equal(run('mbFromBytes(5242880)'), '5');
  assert.equal(run('mbFromBytes(5000000)'), '4.8');
  assert.equal(run('mbFromBytes(0)'), '0');
});

test('typing megabytes writes the bytes field, and nothing else does', () => {
  const { bytes, box, listeners, run } = page('5242880');
  box.value = '6';
  listeners.input({ currentTarget: box });
  assert.equal(bytes.value, '6291456');
  box.value = '';
  listeners.input({ currentTarget: box });
  assert.equal(bytes.value, '', 'an empty box is an empty field');
  box.value = 'abc';
  listeners.input({ currentTarget: box });
  assert.equal(bytes.value, '', 'a word is not a size');
  assert.equal(run("bytesFromMb('-1')"), '');
});

test('showing the megabytes never rewrites the bytes', () => {
  const { context, bytes, box } = page('5000000');
  context.syncMinSizeMb();
  assert.equal(box.value, '4.8');
  assert.equal(bytes.value, '5000000', '4.8 MB is shown, 5000000 bytes stay');
  bytes.value = '';
  context.syncMinSizeMb();
  assert.equal(box.value, '');
});

test('the page keeps the setting on a hidden number field and the megabytes box has no name', () => {
  const bytesTag = html.match(/<input[^>]*name="Soulseek\.MinFileSizeBytes"[^>]*>/)?.[0] ?? '';
  assert.ok(/type="number"/.test(bytesTag) && /\shidden[\s/>]/.test(bytesTag), bytesTag);
  assert.ok(!/type="hidden"/.test(bytesTag), 'a type=hidden field is skipped by the form code');
  assert.ok(/data-restart=/.test(bytesTag), 'the restart note stays on the stored field');
  const mbTag = html.match(/<input[^>]*id="f-slskd-minsize-mb"[^>]*>/)?.[0] ?? '';
  assert.ok(mbTag && !/\sname=/.test(mbTag), mbTag);
});
