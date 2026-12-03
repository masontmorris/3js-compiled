import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { Writable } from 'node:stream';
import { test } from 'node:test';
import { stopRecorder } from './recorder.mjs';

const recorder = script => spawn(process.execPath, ['-e', script], { stdio: ['pipe', 'ignore', 'inherit'] });

test('the stop line ends a running recorder', async () => {
  const child = recorder("process.stdin.on('data', d => { if (String(d).includes('stop')) process.exit(3); })");
  const exited = once(child, 'exit');
  stopRecorder(child);
  assert.deepEqual(await exited, [3, null]);
});

test('a recorder that exited before Node saw it counts as stopped', async () => {
  const error = Object.assign(new Error('broken pipe'), { code: 'EPIPE' });
  let line;
  const stdin = new Writable({
    write(chunk, _encoding, callback) {
      line = String(chunk);
      callback(error);
    }
  });
  const closed = new Promise(resolve => stdin.once('close', resolve));
  stopRecorder({ stdin });
  await closed;
  assert.equal(line, 'stop\n');
  assert.equal(stdin.errored, error);
});
