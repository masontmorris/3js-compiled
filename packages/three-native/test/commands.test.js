import assert from 'node:assert/strict';
import test from 'node:test';
import { CommandEncoder, decodeCommands, Handles, Opcode, streamFrame } from '../src/commands.js';

test('each opcode survives one frame in order and owns its payload bytes', () => {
  const encoder = new CommandEncoder();
  const source = new Uint8Array([7, 9, 11]);
  for (const opcode of Object.values(Opcode)) encoder.append(opcode, source);
  source.fill(0);
  const records = decodeCommands(encoder.finish());
  assert.deepEqual(records.map(record => record.opcode), Object.values(Opcode));
  for (const record of records) assert.deepEqual([...record.payload], [7, 9, 11]);
  assert.deepEqual(decodeCommands(encoder.finish()), []);
});

test('recorder-owned writes still snapshot caller bytes and validate opcodes', () => {
  const encoder = new CommandEncoder();
  const bytes = new Uint8Array([9, 1, 2, 8]).subarray(1, 3);
  const texture = { mip: 0, x: 0, y: 0, layer: 0, bytesPerRow: 2, rowsPerImage: 1, width: 1, height: 1, layers: 1 };
  assert.throws(() => encoder.words(-1, []), { message: 'Unknown GPU opcode' });
  assert.throws(() => encoder.append(Opcode.DRAW, []), { message: 'Payload must be a Uint8Array' });
  assert.equal(encoder.empty, true);
  encoder.writeBuffer(1, 0, bytes);
  encoder.writeTexture(2, texture, bytes);
  encoder.writeBuffer(1, 0, new Uint8Array());
  bytes.fill(0);
  assert.deepEqual(decodeCommands(encoder.finish()).map(({ opcode, payload }) =>
    [opcode, [...payload.subarray(opcode === Opcode.WRITE_TEXTURE ? 40 : 12)]]),
  [[Opcode.WRITE_BUFFER, [1, 2]], [Opcode.WRITE_TEXTURE, [1, 2]], [Opcode.WRITE_BUFFER, []]]);
});

test('the decoder rejects corrupted and truncated streams', () => {
  const encoder = new CommandEncoder();
  encoder.append(Opcode.DRAW, new Uint8Array([1, 2, 3]));
  const valid = encoder.finish();
  for (let i = 0; i < valid.length; i++) assert.throws(() => decodeCommands(valid.subarray(0, i)));
  for (const [offset, value] of [[0, 0], [4, 1], [6, 1], [20, 255], [22, 1], [24, 255]]) {
    const corrupt = valid.slice();
    corrupt[offset] = value;
    assert.throws(() => decodeCommands(corrupt));
  }
});

test('the decoder names the version it found and the version it reads', () => {
  const stream = new CommandEncoder().finish();
  const supported = new DataView(stream.buffer).getUint16(4, true);
  new DataView(stream.buffer).setUint16(4, 2, true);
  assert.throws(() => decodeCommands(stream), {
    message: `Command stream version 2 is not supported: this decoder reads version ${supported}`,
  });
});

test('handles are nonzero and unique across frames', () => {
  const handles = new Handles();
  assert.deepEqual([handles.allocate(), handles.allocate(), handles.allocate()], [1, 2, 3]);
});

test('the installed renderer accepts an injected backend', async () => {
  const { WebGPUBackend, WebGPURenderer } = await import('three/webgpu');
  const canvas = { width: 1, height: 1, style: {}, addEventListener() {}, removeEventListener() {} };
  const backend = new WebGPUBackend({ canvas });
  const renderer = new WebGPURenderer({ canvas, backend });
  assert.equal(renderer.backend, backend);
});

test('buffer operations preserve their binary fields and reject invalid handles', () => {
  const encoder = new CommandEncoder();
  encoder.createBuffer(7, 16, 12, 'particles');
  encoder.writeBuffer(7, 4, new Uint8Array([1, 2, 3, 4]));
  encoder.readBuffer(8, 7, 4, 4);
  encoder.destroyBuffer(7);
  const stream = encoder.finish(42);
  assert.equal(streamFrame(stream), 42);
  const records = decodeCommands(stream);
  assert.deepEqual(records.map(record => record.opcode), [1, 2, 27, 3]);
  const create = new DataView(records[0].payload.buffer);
  assert.equal(create.getUint32(0, true), 7);
  assert.equal(create.getBigUint64(4, true), 16n);
  assert.equal(create.getUint32(12, true), 12);
  assert.equal(new TextDecoder().decode(records[0].payload.slice(20, 20 + create.getUint32(16, true))), 'particles');
  assert.deepEqual([...records[1].payload.slice(12)], [1, 2, 3, 4]);
  assert.throws(() => encoder.createBuffer(0, 16, 12));
  assert.throws(() => encoder.readBuffer(8, 7, -1, 4));
  assert.throws(() => encoder.writeBuffer(7, 0, [1, 2, 3, 4]));
});

// The wire format the executor reads, built independently of the encoder.
function referenceStream(frame, records) {
  let size = 20;
  for (const { payload } of records) size += 8 + payload.length;
  const bytes = new Uint8Array(size);
  const view = new DataView(bytes.buffer);
  view.setUint32(0, 0x43534a33, true);
  view.setUint16(4, 10, true);
  view.setUint32(8, size, true);
  view.setUint32(12, frame, true);
  view.setUint32(16, records.length, true);
  let offset = 20;
  for (const { opcode, payload } of records) {
    view.setUint16(offset, opcode, true);
    view.setUint32(offset + 4, payload.length, true);
    bytes.set(payload, offset + 8);
    offset += 8 + payload.length;
  }
  return bytes;
}

function wordPayload(...values) {
  const payload = new Uint8Array(values.length * 4);
  const view = new DataView(payload.buffer);
  values.forEach((value, index) => view.setUint32(index * 4, value, true));
  return payload;
}

function bufferRangePayload(slot, handle, offset, size) {
  const payload = new Uint8Array(24);
  const view = new DataView(payload.buffer);
  view.setUint32(0, slot, true);
  view.setUint32(4, handle, true);
  view.setBigUint64(8, BigInt(offset), true);
  view.setBigUint64(16, BigInt(size), true);
  return payload;
}

test('a frame over the starting buffer size encodes byte for byte', () => {
  const encoder = new CommandEncoder();
  const expected = [];
  for (let i = 0; i < 300; i++) {
    encoder.setPipeline(3 + (i % 5));
    expected.push({ opcode: Opcode.SET_PIPELINE, payload: wordPayload(3 + (i % 5)) });

    encoder.setBindGroup(i % 4, 100, [i, 2 * i]);
    expected.push({ opcode: Opcode.SET_BIND_GROUP, payload: wordPayload(i % 4, 100, 2, i, 2 * i) });

    encoder.bufferRange(Opcode.SET_VERTEX_BUFFER, 0, 7, 4 * i, 64);
    expected.push({ opcode: Opcode.SET_VERTEX_BUFFER, payload: bufferRangePayload(0, 7, 4 * i, 64) });

    encoder.draw(i, 1, 0, 0);
    expected.push({ opcode: Opcode.DRAW, payload: wordPayload(i, 1, 0, 0) });

    encoder.drawIndexed(i, 2, 3, 0xffffffff, 0);
    expected.push({ opcode: Opcode.DRAW_INDEXED, payload: wordPayload(i, 2, 3, 0xffffffff, 0) });

    encoder.setScissor(0, 0, i + 1, i + 1);
    expected.push({ opcode: Opcode.SET_SCISSOR, payload: wordPayload(0, 0, i + 1, i + 1) });
  }
  const upload = new Uint8Array(6000).fill(9);
  encoder.writeBuffer(9, 32, upload);
  const uploadPayload = new Uint8Array(12 + upload.length);
  new DataView(uploadPayload.buffer).setUint32(0, 9, true);
  new DataView(uploadPayload.buffer).setBigUint64(4, 32n, true);
  uploadPayload.set(upload, 12);
  expected.push({ opcode: Opcode.WRITE_BUFFER, payload: uploadPayload });

  const stream = encoder.finish(7);
  assert.deepEqual(stream, referenceStream(7, expected));
  assert.equal(decodeCommands(stream).length, expected.length);
});

test('copyTo and drainTo keep record order and own the bytes they copied', () => {
  const source = new CommandEncoder();
  source.draw(1, 1, 0, 0);
  source.draw(2, 1, 0, 0);
  const destination = new CommandEncoder();
  destination.setScissor(0, 0, 4, 4);
  source.copyTo(destination);
  assert.deepEqual(decodeCommands(source.finish()).map(record => record.opcode),
    [Opcode.DRAW, Opcode.DRAW], 'copying leaves the source records in place');
  // Reuse the source buffer before the destination is finished: a copy that shared the
  // source's bytes would now hold the new draw instead of the two it copied.
  source.draw(9, 9, 9, 9);
  const copied = destination.finish();
  assert.deepEqual(decodeCommands(copied).map(record => record.opcode),
    [Opcode.SET_SCISSOR, Opcode.DRAW, Opcode.DRAW]);
  const values = decodeCommands(copied).slice(1).map(record => new DataView(record.payload.buffer).getUint32(0, true));
  assert.deepEqual(values, [1, 2], 'the destination holds its own copy of the source records');
  assert.deepEqual(decodeCommands(source.finish()).map(record => record.opcode), [Opcode.DRAW]);

  const drained = new CommandEncoder();
  drained.draw(5, 1, 0, 0);
  const target = new CommandEncoder();
  drained.drainTo(target);
  assert.equal(drained.empty, true);
  assert.deepEqual(decodeCommands(target.finish()).map(record => record.opcode), [Opcode.DRAW]);
  assert.deepEqual(decodeCommands(drained.finish()), []);
});

test('drainTo releases a backing buffer grown past the retained capacity', () => {
  const capacity = encoder => encoder[Symbol.for('threejsc.commandEncoder.capacity')]();
  const upload = new Uint8Array(5 * 1024 * 1024).fill(9);
  const source = new CommandEncoder();
  source.writeBuffer(1, 0, upload);
  const grown = capacity(source);
  const finished = new CommandEncoder();
  finished.writeBuffer(1, 0, upload);
  finished.finish();
  assert.ok(grown > capacity(finished), 'the upload grows the buffer past what finish retains');
  const destination = new CommandEncoder();
  source.drainTo(destination);
  assert.equal(source.empty, true);
  assert.ok(grown > capacity(source), 'a drained encoder releases its oversize buffer');
  assert.equal(capacity(source), capacity(finished), 'drainTo shrinks under the same rule finish uses');
  const moved = decodeCommands(destination.finish());
  assert.deepEqual(moved.map(record => record.opcode), [Opcode.WRITE_BUFFER]);
  assert.equal(moved[0].payload.byteLength, 12 + upload.length);
});

test('copyTo reaches an encoder from a second copy of the module', async () => {
  // A game bundle can carry its own copy of CommandEncoder, whose private fields another copy cannot
  // touch. copyTo copies through the shared symbol both copies define.
  const other = await import('../src/commands.js?second-copy');
  const source = new CommandEncoder();
  source.draw(1, 1, 0, 0);
  source.draw(2, 1, 0, 0);
  const destination = new other.CommandEncoder();
  source.copyTo(destination);
  assert.deepEqual(other.decodeCommands(destination.finish()).map(record => record.opcode),
    [Opcode.DRAW, Opcode.DRAW]);
});

test('an argument getter that records another command keeps both records intact', () => {
  // setBlendConstant reads its color array; a getter there must not land inside the record being written.
  const encoder = new CommandEncoder();
  const color = [0, 0, 0, 0];
  Object.defineProperty(color, 0, {
    get() {
      encoder.draw(7, 1, 0, 0);
      return 0.25;
    },
  });
  encoder.floats(Opcode.SET_BLEND_CONSTANT, color, 8);
  const records = decodeCommands(encoder.finish());
  assert.deepEqual(records.map(record => record.opcode), [Opcode.DRAW, Opcode.SET_BLEND_CONSTANT]);
  assert.equal(new DataView(records[0].payload.buffer).getUint32(0, true), 7);
  const blend = new DataView(records[1].payload.buffer);
  assert.deepEqual([0, 1, 2, 3].map(index => blend.getFloat64(index * 8, true)), [0.25, 0, 0, 0]);
});

test('a getter on a scalar argument that records another command keeps both records intact', () => {
  // A scalar argument evaluates before the method runs, so a getter there records ahead of the draw.
  const encoder = new CommandEncoder();
  const holder = {};
  Object.defineProperty(holder, 'vertices', { get() { encoder.setPipeline(9); return 3; } });
  encoder.draw(holder.vertices, 1, 0, 0);
  const records = decodeCommands(encoder.finish());
  assert.deepEqual(records.map(record => record.opcode), [Opcode.SET_PIPELINE, Opcode.DRAW]);
  assert.equal(new DataView(records[0].payload.buffer).getUint32(0, true), 9);
  const args = new DataView(records[1].payload.buffer);
  assert.deepEqual([0, 1, 2, 3].map(index => args.getUint32(index * 4, true)), [3, 1, 0, 0]);
});

test('beginRenderPass reads each attachment field once', () => {
  // A resolve getter that answers differently on each read must not split the flag from the handle.
  for (const [first, second] of [[null, 9], [9, null]]) {
    const encoder = new CommandEncoder();
    let reads = 0;
    const color = { view: 7, load: 1, store: 1, clear: [0, 0, 0, 1] };
    Object.defineProperty(color, 'resolve', { get() { reads++; return reads === 1 ? first : second; } });
    encoder.beginRenderPass([color], null);
    const view = new DataView(decodeCommands(encoder.finish())[0].payload.buffer);
    assert.equal(view.getUint32(4, true), first === null ? 1 : 3);
    assert.equal(view.getUint32(12, true), first ?? 0);
  }
  // A clear getter that answers a fresh array per read still records one array's components.
  const encoder = new CommandEncoder();
  let reads = 0;
  const color = { view: 7, load: 1, store: 1, resolve: null };
  Object.defineProperty(color, 'clear', { get() { reads++; return reads === 1 ? [1, 2, 3, 4] : [9, 9, 9, 9]; } });
  encoder.beginRenderPass([color], null);
  const view = new DataView(decodeCommands(encoder.finish())[0].payload.buffer);
  assert.deepEqual([0, 1, 2, 3].map(index => view.getFloat64(24 + index * 8, true)), [1, 2, 3, 4]);
});

test('a hole in a layout list records a zero handle, not the previous frame handle', () => {
  const encoder = new CommandEncoder();
  encoder.createPipelineLayout(1, [11, 12]);
  encoder.finish();
  const layouts = [21];
  layouts[2] = 23;
  encoder.createPipelineLayout(2, layouts);
  const records = decodeCommands(encoder.finish());
  const view = new DataView(records[0].payload.buffer);
  assert.deepEqual([0, 1, 2, 3].map(index => view.getUint32(index * 4, true)), [2, 3, 21, 0]);
});

test('a hole in dynamic offsets rejects, as the spread into words did', () => {
  // At the base the offsets spread into words, so a hole arrived as undefined and u32 rejected it.
  const encoder = new CommandEncoder();
  assert.throws(() => encoder.setBindGroup(0, 5, [256, , 512]), { message: 'Invalid command field' });
  assert.equal(encoder.empty, true);
});

test('dynamic offsets accept any iterable and record the same bytes', () => {
  // WebGPU reads the offsets through their iterator, so a Set, a generator, or an array whose
  // iterator yields other values records like a plain array.
  function* generated() { yield 256; yield 512; }
  const iterated = [0, 0];
  iterated[Symbol.iterator] = generated;
  const streams = [[256, 512], new Set([256, 512]), generated(), iterated].map(offsets => {
    const encoder = new CommandEncoder();
    encoder.setBindGroup(1, 7, offsets);
    return encoder.finish();
  });
  for (const stream of streams.slice(1)) assert.deepEqual(stream, streams[0]);
  const view = new DataView(decodeCommands(streams[0])[0].payload.buffer);
  assert.deepEqual([0, 1, 2, 3, 4].map(index => view.getUint32(index * 4, true)), [1, 7, 2, 256, 512]);
});

test('a hole in a words or floats array records zero', () => {
  // At the base forEach skipped holes over a fresh payload, so they recorded zero.
  const encoder = new CommandEncoder();
  encoder.words(Opcode.DRAW, [1, , 3]);
  encoder.floats(Opcode.SET_BLEND_CONSTANT, [0.5, , 0.25], 8);
  const records = decodeCommands(encoder.finish());
  const words = new DataView(records[0].payload.buffer);
  assert.deepEqual([0, 1, 2].map(index => words.getUint32(index * 4, true)), [1, 0, 3]);
  const floats = new DataView(records[1].payload.buffer);
  assert.deepEqual([0, 1, 2].map(index => floats.getFloat64(index * 8, true)), [0.5, 0, 0.25]);
});

test('a rejected command leaves earlier records and the stream exactly as they were', () => {
  const encoder = new CommandEncoder();
  encoder.draw(1, 1, 0, 0);
  encoder.draw(2, 1, 0, 0);
  assert.throws(() => encoder.bufferRange(Opcode.SET_VERTEX_BUFFER, 0, 5, -1, 0), RangeError);
  assert.throws(() => encoder.writeBuffer(0, 0, new Uint8Array()), RangeError);
  assert.throws(() => encoder.setBindGroup(0, 5, [1, -1]), RangeError);
  assert.throws(() => encoder.append(Opcode.DRAW, []), TypeError);
  encoder.draw(3, 1, 0, 0);

  const expected = new CommandEncoder();
  expected.draw(1, 1, 0, 0);
  expected.draw(2, 1, 0, 0);
  expected.draw(3, 1, 0, 0);
  assert.deepEqual(encoder.finish(), expected.finish());

  const fresh = new CommandEncoder();
  assert.throws(() => fresh.draw(-1, 1, 0, 0), RangeError);
  assert.equal(fresh.empty, true);
  assert.deepEqual(fresh.finish(), new CommandEncoder().finish());
});

test('64-bit fields encode from safe integers and BigInts alike and reject the rest', () => {
  const values = [0, 0xffffffff, 0x100000000, Number.MAX_SAFE_INTEGER, 0xffffffffffffffffn];
  const encoder = new CommandEncoder();
  for (const value of values) encoder.bufferRange(Opcode.SET_VERTEX_BUFFER, 0, 5, value, value);
  const records = decodeCommands(encoder.finish());
  values.forEach((value, index) => {
    const view = new DataView(records[index].payload.buffer);
    assert.equal(view.getBigUint64(8, true), BigInt(value));
    assert.equal(view.getBigUint64(16, true), BigInt(value));
  });
  for (const value of [-1, 1.5, 0x10000000000000000n, Number.MAX_VALUE, '5']) {
    assert.throws(() => encoder.bufferRange(Opcode.SET_VERTEX_BUFFER, 0, 5, value, 0), RangeError);
  }
  assert.equal(encoder.empty, true);
});

test('a finished stream keeps its bytes when the encoder encodes another frame', () => {
  const encoder = new CommandEncoder();
  encoder.draw(1, 1, 0, 0);
  const first = encoder.finish();
  const copy = first.slice();
  encoder.draw(2, 1, 0, 0);
  encoder.finish();
  assert.deepEqual(first, copy);
});

test('compute, copy, timestamp and map records keep their binary fields', () => {
  const encoder = new CommandEncoder();
  encoder.createComputePipeline(3, { label: 'fill', layout: 0, module: 2, entryPoint: 'main' });
  encoder.createComputePipeline(4, { label: '', layout: 9, module: 2 });
  encoder.createQuerySet(5, 1, 8, 'times');
  encoder.beginComputePass({ querySet: 5, begin: 0, end: 1 });
  encoder.words(Opcode.DISPATCH, [4, 2, 1]);
  encoder.dispatchIndirect(6, 12);
  encoder.append(Opcode.END_COMPUTE_PASS);
  encoder.beginComputePass();
  encoder.beginRenderPass([], null, { querySet: 5, end: 3 });
  encoder.resolveQuerySet(5, 2, 4, 7, 256);
  encoder.copyTextureToTexture({ handle: 10, mip: 1, x: 2, y: 3, layer: 4, aspect: 0 }, { handle: 11, mip: 0, x: 0, y: 0, layer: 0, aspect: 0 },
    { width: 8, height: 8, layers: 1 });
  encoder.mapBuffer(12, 7, 1, 8, 16);
  encoder.unmapBuffer(7, 8, new Uint8Array([1, 2, 3, 4]));
  const records = decodeCommands(encoder.finish());
  assert.deepEqual(records.map(record => record.opcode), [Opcode.CREATE_COMPUTE_PIPELINE, Opcode.CREATE_COMPUTE_PIPELINE, Opcode.CREATE_QUERY_SET,
    Opcode.BEGIN_COMPUTE_PASS, Opcode.DISPATCH, Opcode.DISPATCH_INDIRECT, Opcode.END_COMPUTE_PASS, Opcode.BEGIN_COMPUTE_PASS, Opcode.BEGIN_RENDER_PASS,
    Opcode.RESOLVE_QUERY_SET, Opcode.COPY_TEXTURE_TO_TEXTURE, Opcode.MAP_BUFFER, Opcode.UNMAP_BUFFER]);
  const view = index => new DataView(records[index].payload.buffer);
  const words = (index, count, from = 0) => Array.from({ length: count }, (_, i) => view(index).getUint32(from + i * 4, true));
  const text = (index, from, length) => new TextDecoder().decode(records[index].payload.slice(from, from + length));
  assert.deepEqual(words(0, 5), [3, 0, 2, 4, 4]);
  assert.equal(text(0, 20, 8), 'fillmain');
  assert.deepEqual(words(1, 5), [4, 9, 2, 0, 0], 'no entry point records an empty name');
  assert.deepEqual(words(2, 4), [5, 1, 8, 5]);
  assert.equal(text(2, 16, 5), 'times');
  assert.deepEqual(words(3, 3), [5, 0, 1]);
  assert.deepEqual(words(4, 3), [4, 2, 1]);
  assert.deepEqual([view(5).getUint32(0, true), view(5).getBigUint64(4, true)], [6, 12n]);
  assert.equal(records[6].payload.byteLength, 0);
  assert.deepEqual(words(7, 3), [0, 0, 0], 'a pass without timestampWrites names no query set');
  assert.equal(records[8].payload.byteLength, 4 + 32 + 12);
  assert.deepEqual(words(8, 3, 36), [5, 0xffffffff, 3], 'an absent write index records as 0xffffffff');
  assert.deepEqual([...words(9, 4), view(9).getBigUint64(16, true)], [5, 2, 4, 7, 256n]);
  assert.deepEqual(words(10, 15), [10, 1, 2, 3, 4, 0, 11, 0, 0, 0, 0, 0, 8, 8, 1]);
  assert.deepEqual([...words(11, 3), view(11).getBigUint64(12, true), view(11).getBigUint64(20, true)], [12, 7, 1, 8n, 16n]);
  assert.deepEqual([view(12).getUint32(0, true), view(12).getBigUint64(4, true), ...records[12].payload.slice(12)], [7, 8n, 1, 2, 3, 4]);
  assert.throws(() => encoder.createComputePipeline(0, { label: '', layout: 0, module: 2 }));
  assert.throws(() => encoder.createComputePipeline(3, { label: '', layout: 0, module: 0 }));
  assert.throws(() => encoder.resolveQuerySet(5, 0, 2, 7, -256));
  assert.throws(() => encoder.mapBuffer(0, 7, 1, 0, 4));
  assert.throws(() => encoder.beginComputePass({ querySet: 0, begin: 0, end: 1 }));
});
