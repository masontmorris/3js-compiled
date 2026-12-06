export const Opcode = Object.freeze({
  CREATE_BUFFER: 1,
  WRITE_BUFFER: 2,
  DESTROY_BUFFER: 3,
  CREATE_TEXTURE: 4,
  WRITE_TEXTURE: 5,
  DESTROY_TEXTURE: 6,
  CREATE_TEXTURE_VIEW: 7,
  CREATE_SAMPLER: 8,
  CREATE_SHADER: 9,
  CREATE_BIND_GROUP_LAYOUT: 10,
  CREATE_BIND_GROUP: 11,
  CREATE_PIPELINE_LAYOUT: 12,
  CREATE_RENDER_PIPELINE: 13,
  BEGIN_RENDER_PASS: 14,
  SET_PIPELINE: 15,
  SET_BIND_GROUP: 16,
  SET_VERTEX_BUFFER: 17,
  SET_INDEX_BUFFER: 18,
  SET_VIEWPORT: 19,
  SET_SCISSOR: 20,
  SET_BLEND_CONSTANT: 21,
  SET_STENCIL_REFERENCE: 22,
  DRAW: 23,
  DRAW_INDEXED: 24,
  END_RENDER_PASS: 25,
  SUBMIT: 26,
  READ_BUFFER: 27,
  READ_TEXTURE: 28,
  DESTROY_RESOURCE: 29,
  ACQUIRE_SURFACE: 30,
  GET_BIND_GROUP_LAYOUT: 31,
  RESIZE_SURFACE: 32,
  CONFIGURE_SURFACE: 33,
  UNCONFIGURE_SURFACE: 34,
  REQUEST_DEVICE: 35,
  CREATE_RENDER_BUNDLE: 36,
  EXECUTE_BUNDLES: 37,
  COPY_BUFFER_TO_BUFFER: 38,
  CLEAR_BUFFER: 39,
  COPY_BUFFER_TO_TEXTURE: 40,
  COPY_TEXTURE_TO_BUFFER: 41,
  COPY_TEXTURE_TO_TEXTURE: 42,
  PUSH_DEBUG_GROUP: 43,
  POP_DEBUG_GROUP: 44,
  INSERT_DEBUG_MARKER: 45,
  PUSH_ERROR_SCOPE: 46,
  POP_ERROR_SCOPE: 47,
  UNMAP_BUFFER: 48,
  CREATE_COMPUTE_PIPELINE: 49,
  BEGIN_COMPUTE_PASS: 50,
  DISPATCH: 51,
  DISPATCH_INDIRECT: 52,
  END_COMPUTE_PASS: 53,
  CREATE_QUERY_SET: 54,
  RESOLVE_QUERY_SET: 55,
  MAP_BUFFER: 56,
});

const MAGIC = 0x43534a33;
// threejsc_gpu::VERSION. docs/native-gpu-commands.md says when it changes.
const VERSION = 10;
const HEADER_SIZE = 20;
const RECORD_SIZE = 8;
const INITIAL_CAPACITY = 4096;
// A one-off upload can grow the buffer past this; `finish` and `drainTo` then shrink it, so
// steady-state memory stays at what an ordinary frame needs.
const RETAINED_CAPACITY = 4 * 1024 * 1024;
const EMPTY = new Uint8Array(0);
const APPEND_RAW = Symbol.for('threejsc.commandEncoder.appendRaw');
const ENCODER_CAPACITY = Symbol.for('threejsc.commandEncoder.capacity');
const validOpcodes = new Set(Object.values(Opcode));

function u32(value, name, nonzero = false) {
  if (!Number.isInteger(value) || value < (nonzero ? 1 : 0) || value > 0xffffffff) {
    throw new RangeError(`Invalid ${name}`);
  }
  return value;
}

// Checks an unsigned 64-bit value without writing it, for a field read before its record is reserved.
function u64Value(value, name) {
  if (typeof value === 'bigint') {
    if (value < 0n || value > 0xffffffffffffffffn) throw new RangeError(`Invalid ${name}`);
    return value;
  }
  if (typeof value === 'number' && Number.isSafeInteger(value) && value >= 0) return value;
  throw new RangeError(`Invalid ${name}`);
}

// Writes an unsigned 64-bit value little-endian. A safe integer converts through its low and high
// 32-bit halves, which avoids the BigInt allocation a per-draw buffer range would otherwise make.
function setU64(view, offset, value, name) {
  u64Value(value, name);
  if (typeof value === 'bigint') {
    view.setBigUint64(offset, value, true);
  } else {
    view.setUint32(offset, value >>> 0, true);
    view.setUint32(offset + 4, Math.floor(value / 0x100000000), true);
  }
}

function encodeUtf8(value) {
  const bytes = [];
  for (const character of value) {
    let point = character.codePointAt(0);
    if (point >= 0xd800 && point <= 0xdfff) point = 0xfffd;
    if (point < 0x80) bytes.push(point);
    else if (point < 0x800) bytes.push(0xc0 | (point >> 6), 0x80 | (point & 63));
    else if (point < 0x10000) bytes.push(0xe0 | (point >> 12), 0x80 | ((point >> 6) & 63), 0x80 | (point & 63));
    else bytes.push(0xf0 | (point >> 18), 0x80 | ((point >> 12) & 63), 0x80 | ((point >> 6) & 63), 0x80 | (point & 63));
  }
  return new Uint8Array(bytes);
}

// A pass's timestampWrites read into plain values, so every getter has run before the record is reserved.
function readTimestampWrites(timestamps) {
  if (timestamps === null) return null;
  const index = value => value === undefined ? 0xffffffff : u32(value, 'timestamp write index');
  return {
    querySet: u32(timestamps.querySet, 'query set handle', true),
    begin: index(timestamps.begin),
    end: index(timestamps.end),
  };
}

// Writes the plain values from readTimestampWrites: the query set handle, or 0 for none, and the two write indexes,
// each 0xffffffff when absent.
function timestampWrites(view, offset, timestamps) {
  if (timestamps === null) return;
  view.setUint32(offset, timestamps.querySet, true);
  view.setUint32(offset + 4, timestamps.begin, true);
  view.setUint32(offset + 8, timestamps.end, true);
}

export class Handles {
  #next = 1;

  allocate() {
    if (this.#next > 0xffffffff) throw new RangeError('GPU handle space exhausted');
    return this.#next++;
  }
}

// Records the wire-format command stream in one growable buffer. Records sit contiguously from
// HEADER_SIZE on, so a frame's commands allocate nothing beyond the buffer's own growth.
export class CommandEncoder {
  #buf = new Uint8Array(INITIAL_CAPACITY);
  #view = new DataView(this.#buf.buffer);
  #offset = HEADER_SIZE;
  #count = 0;
  // Checked array values, reused by nesting depth so a draw-path call allocates nothing. A hole keeps the
  // zero the fresh payload used to leave, and a getter that records another command uses the next depth.
  #scratch = [];
  #depth = 0;

  get empty() {
    return this.#count === 0;
  }

  append(opcode, payload = EMPTY) {
    if (!validOpcodes.has(opcode)) throw new RangeError('Unknown GPU opcode');
    if (!(payload instanceof Uint8Array)) throw new TypeError('Payload must be a Uint8Array');
    this.#appendBytes(opcode, payload);
  }

  #appendBytes(opcode, bytes) {
    const at = this.#reserve(opcode, bytes.byteLength);
    this.#buf.set(bytes, at);
    this.#commit(bytes.byteLength);
  }

  // Writes a record header for a payload of `length` bytes and returns where the payload starts.
  // `#offset` and `#count` advance only in `#commit`, so a validation throw mid-payload leaves the
  // stream exactly as it was.
  #reserve(opcode, length) {
    if (!validOpcodes.has(opcode)) throw new RangeError('Unknown GPU opcode');
    const end = this.#offset + RECORD_SIZE + length;
    if (end > 0xffffffff) throw new RangeError('Command stream is too large');
    this.#grow(end);
    this.#view.setUint16(this.#offset, opcode, true);
    this.#view.setUint16(this.#offset + 2, 0, true);
    this.#view.setUint32(this.#offset + 4, length, true);
    return this.#offset + RECORD_SIZE;
  }

  #commit(length) {
    this.#offset += RECORD_SIZE + length;
    this.#count++;
  }

  #grow(needed) {
    if (needed <= this.#buf.byteLength) return;
    let capacity = this.#buf.byteLength;
    while (capacity < needed) capacity *= 2;
    const buf = new Uint8Array(capacity);
    buf.set(this.#buf.subarray(0, this.#offset));
    this.#buf = buf;
    this.#view = new DataView(buf.buffer);
  }

  // Drops a buffer one large frame grew, so a reset encoder holds no more than steady state needs.
  #releaseOversizeBuffer() {
    if (this.#buf.byteLength > RETAINED_CAPACITY) {
      this.#buf = new Uint8Array(INITIAL_CAPACITY);
      this.#view = new DataView(this.#buf.buffer);
    }
  }

  // Reads `count` array entries through `read` before the record is reserved, into a reused array. A hole
  // stays zero, as the fresh payload this used to allocate left it.
  #readValues(count, read) {
    const depth = this.#depth++;
    try {
      const values = this.#scratch[depth] ?? (this.#scratch[depth] = []);
      if (values.length !== count) values.length = count;
      values.fill(0, 0, count);
      for (let index = 0; index < count; index++) read(index, values);
      return values;
    } finally {
      this.#depth--;
    }
  }

  [APPEND_RAW](bytes, count) {
    const end = this.#offset + bytes.byteLength;
    if (end > 0xffffffff) throw new RangeError('Command stream is too large');
    this.#grow(end);
    this.#buf.set(bytes, this.#offset);
    this.#offset = end;
    this.#count += count;
  }

  // Tests only: the backing buffer's capacity, so a test can observe a release.
  [ENCODER_CAPACITY]() {
    return this.#buf.byteLength;
  }

  createShader(handle, label, code, request = 0) {
    if (typeof label !== 'string' || typeof code !== 'string') throw new TypeError('Shader label and code must be strings');
    const name = encodeUtf8(label);
    const source = encodeUtf8(code);
    const handleChecked = u32(handle, 'handle', true);
    const requestChecked = u32(request, 'request');
    const length = 16 + name.length + source.length;
    const at = this.#reserve(Opcode.CREATE_SHADER, length);
    const view = this.#view;
    view.setUint32(at, handleChecked, true);
    view.setUint32(at + 4, name.length, true);
    view.setUint32(at + 8, source.length, true);
    view.setUint32(at + 12, requestChecked, true);
    this.#buf.set(name, at + 16);
    this.#buf.set(source, at + 16 + name.length);
    this.#commit(length);
  }

  createTexture(handle, descriptor) {
    const format = descriptor.format;
    if (typeof format !== 'string' || !/^[a-z0-9-]+$/.test(format)) throw new TypeError('Invalid texture format');
    const label = encodeUtf8(descriptor.label ?? '');
    const values = [u32(handle, 'handle', true), u32(descriptor.width, 'texture field'), u32(descriptor.height, 'texture field'),
      u32(descriptor.layers, 'texture field'), u32(descriptor.mips, 'texture field'), u32(descriptor.samples, 'texture field'),
      u32(descriptor.usage, 'texture field'), format.length, label.length];
    const length = 36 + format.length + label.length;
    const at = this.#reserve(Opcode.CREATE_TEXTURE, length);
    const view = this.#view;
    values.forEach((value, index) => view.setUint32(at + index * 4, value, true));
    for (let i = 0; i < format.length; i++) this.#buf[at + 36 + i] = format.charCodeAt(i);
    this.#buf.set(label, at + 36 + format.length);
    this.#commit(length);
  }

  createSampler(handle, descriptor) {
    const values = [u32(handle, 'handle', true), u32(descriptor.addressU, 'sampler field'), u32(descriptor.addressV, 'sampler field'),
      u32(descriptor.addressW, 'sampler field'), u32(descriptor.mag, 'sampler field'), u32(descriptor.min, 'sampler field'),
      u32(descriptor.mipmap, 'sampler field')];
    const lodMin = descriptor.lodMin, lodMax = descriptor.lodMax;
    const compare = u32(descriptor.compare, 'sampler compare'), anisotropy = u32(descriptor.anisotropy, 'sampler anisotropy');
    if (!Number.isFinite(lodMin) || !Number.isFinite(lodMax)) throw new RangeError('Invalid sampler LOD');
    const at = this.#reserve(Opcode.CREATE_SAMPLER, 44);
    const view = this.#view;
    values.forEach((value, index) => view.setUint32(at + index * 4, value, true));
    view.setFloat32(at + 28, lodMin, true);
    view.setFloat32(at + 32, lodMax, true);
    view.setUint32(at + 36, compare, true);
    view.setUint32(at + 40, anisotropy, true);
    this.#commit(44);
  }

  createBindGroupLayout(handle, entries) {
    const count = entries.length;
    const checked = new Array(count);
    for (let index = 0; index < count; index++) {
      if (!(index in entries)) continue;
      const entry = entries[index];
      checked[index] = [u32(entry.binding, 'layout entry'), u32(entry.visibility, 'layout entry'), u32(entry.kind, 'layout entry'),
        u32(entry.type, 'layout entry'), u32(entry.dimension, 'layout entry'), u32(entry.flags, 'layout entry'),
        u64Value(entry.minSize, 'minimum binding size')];
    }
    const handleChecked = u32(handle, 'handle', true);
    const length = 8 + count * 32;
    const at = this.#reserve(Opcode.CREATE_BIND_GROUP_LAYOUT, length);
    this.#buf.fill(0, at, at + length);
    const view = this.#view;
    view.setUint32(at, handleChecked, true);
    view.setUint32(at + 4, count, true);
    checked.forEach((fields, index) => {
      if (!fields) return;
      const offset = at + 8 + index * 32;
      for (let i = 0; i < 6; i++) view.setUint32(offset + i * 4, fields[i], true);
      setU64(view, offset + 24, fields[6], 'minimum binding size');
    });
    this.#commit(length);
  }

  createBindGroup(handle, layout, entries) {
    const count = entries.length;
    const checked = new Array(count);
    for (let index = 0; index < count; index++) {
      if (!(index in entries)) continue;
      const entry = entries[index];
      checked[index] = [u32(entry.binding, 'binding'), u32(entry.kind, 'binding kind'), u32(entry.handle, 'resource handle', true),
        u64Value(entry.offset, 'buffer offset'), u64Value(entry.size, 'buffer size')];
    }
    const handleChecked = u32(handle, 'handle', true);
    const layoutChecked = u32(layout, 'layout', true);
    const length = 12 + count * 28;
    const at = this.#reserve(Opcode.CREATE_BIND_GROUP, length);
    this.#buf.fill(0, at, at + length);
    const view = this.#view;
    view.setUint32(at, handleChecked, true);
    view.setUint32(at + 4, layoutChecked, true);
    view.setUint32(at + 8, count, true);
    checked.forEach((fields, index) => {
      if (!fields) return;
      const offset = at + 12 + index * 28;
      for (let i = 0; i < 3; i++) view.setUint32(offset + i * 4, fields[i], true);
      setU64(view, offset + 12, fields[3], 'buffer offset');
      setU64(view, offset + 20, fields[4], 'buffer size');
    });
    this.#commit(length);
  }

  createPipelineLayout(handle, layouts) {
    const count = layouts.length;
    const checked = new Array(count);
    for (let index = 0; index < count; index++) {
      if (!(index in layouts)) continue;
      checked[index] = u32(layouts[index], 'layout handle', true);
    }
    const handleChecked = u32(handle, 'handle', true);
    const length = 8 + count * 4;
    const at = this.#reserve(Opcode.CREATE_PIPELINE_LAYOUT, length);
    this.#buf.fill(0, at, at + length);
    const view = this.#view;
    view.setUint32(at, handleChecked, true);
    view.setUint32(at + 4, count, true);
    checked.forEach((layout, index) => view.setUint32(at + 8 + index * 4, layout, true));
    this.#commit(length);
  }

  copyBufferToBuffer(source, sourceOffset, destination, destinationOffset, size) {
    const sourceChecked = u32(source, 'buffer handle', true);
    const sourceOffsetChecked = u64Value(sourceOffset, 'buffer offset');
    const destinationChecked = u32(destination, 'buffer handle', true);
    const destinationOffsetChecked = u64Value(destinationOffset, 'buffer offset');
    const sizeChecked = u64Value(size, 'copy size');
    const at = this.#reserve(Opcode.COPY_BUFFER_TO_BUFFER, 32);
    const view = this.#view;
    view.setUint32(at, sourceChecked, true);
    setU64(view, at + 4, sourceOffsetChecked, 'buffer offset');
    view.setUint32(at + 12, destinationChecked, true);
    setU64(view, at + 16, destinationOffsetChecked, 'buffer offset');
    setU64(view, at + 24, sizeChecked, 'copy size');
    this.#commit(32);
  }

  clearBuffer(handle, offset, size) {
    const handleChecked = u32(handle, 'buffer handle', true);
    const offsetChecked = u64Value(offset, 'buffer offset');
    const sizeChecked = u64Value(size, 'clear size');
    const at = this.#reserve(Opcode.CLEAR_BUFFER, 20);
    const view = this.#view;
    view.setUint32(at, handleChecked, true);
    setU64(view, at + 4, offsetChecked, 'buffer offset');
    setU64(view, at + 12, sizeChecked, 'clear size');
    this.#commit(20);
  }

  // A copy between a buffer and a texture, as COPY_BUFFER_TO_TEXTURE or COPY_TEXTURE_TO_BUFFER.
  bufferTextureCopy(opcode, buffer, texture, extent) {
    const values = [buffer.handle, buffer.bytesPerRow, buffer.rowsPerImage, texture.handle, texture.mip, texture.x, texture.y, texture.layer,
      texture.aspect, extent.width, extent.height, extent.layers].map(value => u32(value, 'copy field'));
    const offset = u64Value(buffer.offset, 'buffer offset');
    const at = this.#reserve(opcode, 56);
    const view = this.#view;
    values.forEach((value, index) => view.setUint32(at + index * 4, value, true));
    setU64(view, at + 48, offset, 'buffer offset');
    this.#commit(56);
  }

  copyTextureToTexture(source, destination, extent) {
    const fields = texture => [texture.handle, texture.mip, texture.x, texture.y, texture.layer, texture.aspect];
    this.words(Opcode.COPY_TEXTURE_TO_TEXTURE, [...fields(source), ...fields(destination), extent.width, extent.height, extent.layers]);
  }

  debug(opcode, label = '') {
    this.#appendBytes(opcode, encodeUtf8(label));
  }

  requestDevice(descriptor) {
    this.#appendBytes(Opcode.REQUEST_DEVICE, encodeUtf8(JSON.stringify(descriptor)));
  }

  createRenderPipeline(handle, descriptor) {
    const bytes = encodeUtf8(JSON.stringify(descriptor));
    const handleChecked = u32(handle, 'handle', true);
    const length = 4 + bytes.length;
    const at = this.#reserve(Opcode.CREATE_RENDER_PIPELINE, length);
    this.#view.setUint32(at, handleChecked, true);
    this.#buf.set(bytes, at + 4);
    this.#commit(length);
  }

  // `timestamps` is a pass's timestampWrites as { querySet, begin, end } handles and indexes, or null.
  beginRenderPass(colors, depth, timestamps = null) {
    const count = colors.length;
    const attachments = new Array(count);
    for (let index = 0; index < count; index++) {
      if (!(index in colors)) continue;
      const color = colors[index];
      if (color === null) continue;
      const clear = new Float64Array(4);
      const components = color.clear;
      if (components.length !== 4) throw new RangeError('Invalid clear color');
      for (let i = 0; i < 4; i++) {
        if (!(i in components)) continue;
        const component = components[i];
        if (!Number.isFinite(component)) throw new RangeError('Invalid clear color');
        clear[i] = component;
      }
      const resolve = color.resolve;
      attachments[index] = {
        flags: 1 | (resolve === null ? 0 : 2),
        view: u32(color.view, 'view handle'),
        resolve: u32(resolve ?? 0, 'resolve handle'),
        load: u32(color.load, 'load operation'),
        store: u32(color.store, 'store operation'),
        clear,
      };
    }
    let depthValues = null;
    if (depth !== null) {
      depthValues = {
        view: u32(depth.view, 'depth view', true),
        flags: u32(depth.flags, 'depth flags'),
        depthLoad: u32(depth.depthLoad, 'depth load'),
        depthStore: u32(depth.depthStore, 'depth store'),
        depthClear: depth.depthClear,
        stencilLoad: u32(depth.stencilLoad, 'stencil load'),
        stencilStore: u32(depth.stencilStore, 'stencil store'),
        stencilClear: u32(depth.stencilClear, 'stencil clear'),
      };
      if (!Number.isFinite(depthValues.depthClear)) throw new RangeError('Invalid depth clear value');
    }
    const stamp = readTimestampWrites(timestamps);
    const length = 4 + count * 52 + 44;
    const at = this.#reserve(Opcode.BEGIN_RENDER_PASS, length);
    const view = this.#view;
    // A null or absent attachment, an absent depth block and absent timestamps record as zero bytes,
    // as the fresh payload this used to allocate left them.
    this.#buf.fill(0, at, at + length);
    view.setUint32(at, count, true);
    attachments.forEach((color, index) => {
      if (!color) return;
      const offset = at + 4 + index * 52;
      view.setUint32(offset, color.flags, true);
      view.setUint32(offset + 4, color.view, true);
      view.setUint32(offset + 8, color.resolve, true);
      view.setUint32(offset + 12, color.load, true);
      view.setUint32(offset + 16, color.store, true);
      for (let i = 0; i < 4; i++) view.setFloat64(offset + 20 + i * 8, color.clear[i], true);
    });
    if (depthValues !== null) {
      const offset = at + 4 + count * 52;
      view.setUint32(offset, depthValues.view, true);
      view.setUint32(offset + 4, depthValues.flags, true);
      view.setUint32(offset + 8, depthValues.depthLoad, true);
      view.setUint32(offset + 12, depthValues.depthStore, true);
      view.setFloat32(offset + 16, depthValues.depthClear, true);
      view.setUint32(offset + 20, depthValues.stencilLoad, true);
      view.setUint32(offset + 24, depthValues.stencilStore, true);
      view.setUint32(offset + 28, depthValues.stencilClear, true);
    }
    timestampWrites(view, at + 4 + count * 52 + 32, stamp);
    this.#commit(length);
  }

  beginComputePass(timestamps = null) {
    const stamp = readTimestampWrites(timestamps);
    const at = this.#reserve(Opcode.BEGIN_COMPUTE_PASS, 12);
    this.#buf.fill(0, at, at + 12);
    timestampWrites(this.#view, at, stamp);
    this.#commit(12);
  }

  createComputePipeline(handle, descriptor) {
    const label = encodeUtf8(descriptor.label);
    const entry = encodeUtf8(descriptor.entryPoint ?? '');
    const values = [u32(handle, 'handle', true), u32(descriptor.layout, 'layout'), u32(descriptor.module, 'shader', true), label.length, entry.length];
    const length = 20 + label.length + entry.length;
    const at = this.#reserve(Opcode.CREATE_COMPUTE_PIPELINE, length);
    const view = this.#view;
    values.forEach((value, index) => view.setUint32(at + index * 4, value, true));
    this.#buf.set(label, at + 20);
    this.#buf.set(entry, at + 20 + label.length);
    this.#commit(length);
  }

  dispatchIndirect(buffer, offset) {
    const bufferChecked = u32(buffer, 'buffer handle', true);
    const offsetChecked = u64Value(offset, 'indirect offset');
    const at = this.#reserve(Opcode.DISPATCH_INDIRECT, 12);
    const view = this.#view;
    view.setUint32(at, bufferChecked, true);
    setU64(view, at + 4, offsetChecked, 'indirect offset');
    this.#commit(12);
  }

  createQuerySet(handle, type, count, label = '') {
    const name = encodeUtf8(label);
    const values = [u32(handle, 'handle', true), u32(type, 'query type'), u32(count, 'query count'), name.length];
    const length = 16 + name.length;
    const at = this.#reserve(Opcode.CREATE_QUERY_SET, length);
    const view = this.#view;
    values.forEach((value, index) => view.setUint32(at + index * 4, value, true));
    this.#buf.set(name, at + 16);
    this.#commit(length);
  }

  resolveQuerySet(querySet, first, count, buffer, offset) {
    const values = [u32(querySet, 'query set handle', true), u32(first, 'first query'), u32(count, 'query count'), u32(buffer, 'buffer handle', true)];
    const offsetChecked = u64Value(offset, 'buffer offset');
    const at = this.#reserve(Opcode.RESOLVE_QUERY_SET, 24);
    const view = this.#view;
    values.forEach((value, index) => view.setUint32(at + index * 4, value, true));
    setU64(view, at + 16, offsetChecked, 'buffer offset');
    this.#commit(24);
  }

  mapBuffer(request, handle, mode, offset, size) {
    const values = [u32(request, 'request', true), u32(handle, 'handle', true), u32(mode, 'map mode')];
    const offsetChecked = u64Value(offset, 'map offset');
    const sizeChecked = u64Value(size, 'map size');
    const at = this.#reserve(Opcode.MAP_BUFFER, 28);
    const view = this.#view;
    values.forEach((value, index) => view.setUint32(at + index * 4, value, true));
    setU64(view, at + 12, offsetChecked, 'map offset');
    setU64(view, at + 20, sizeChecked, 'map size');
    this.#commit(28);
  }

  // Records sit contiguously in the flat buffer, so a copy is one splice of already-encoded bytes.
  // A bundle carries its own copy of CommandEncoder, so the splice goes through a registered symbol both copies share.
  copyTo(destination) {
    if (this.#count === 0) return;
    destination[APPEND_RAW](this.#buf.subarray(HEADER_SIZE, this.#offset), this.#count);
  }

  drainTo(destination) {
    this.copyTo(destination);
    this.#offset = HEADER_SIZE;
    this.#count = 0;
    this.#releaseOversizeBuffer();
  }

  words(opcode, values) {
    const count = values.length;
    const checked = this.#readValues(count, (index, read) => {
      if (index in values) read[index] = u32(values[index], 'command field');
    });
    const length = count * 4;
    const at = this.#reserve(opcode, length);
    const view = this.#view;
    for (let index = 0; index < count; index++) view.setUint32(at + index * 4, checked[index], true);
    this.#commit(length);
  }

  floats(opcode, values, size) {
    const count = values.length;
    const checked = this.#readValues(count, (index, read) => {
      if (!(index in values)) return;
      const value = values[index];
      if (!Number.isFinite(value)) throw new RangeError('Invalid command float');
      read[index] = value;
    });
    const length = count * size;
    const at = this.#reserve(opcode, length);
    const view = this.#view;
    for (let index = 0; index < count; index++) {
      if (size === 4) view.setFloat32(at + index * size, checked[index], true);
      else view.setFloat64(at + index * size, checked[index], true);
    }
    this.#commit(length);
  }

  bufferRange(opcode, first, handle, offset, size) {
    const firstChecked = u32(first, 'slot or format');
    const handleChecked = u32(handle, 'buffer handle', true);
    const offsetChecked = u64Value(offset, 'buffer offset');
    const sizeChecked = u64Value(size, 'buffer size');
    const at = this.#reserve(opcode, 24);
    const view = this.#view;
    view.setUint32(at, firstChecked, true);
    view.setUint32(at + 4, handleChecked, true);
    setU64(view, at + 8, offsetChecked, 'buffer offset');
    setU64(view, at + 16, sizeChecked, 'buffer size');
    this.#commit(24);
  }

  // The draw-path commands, written straight into the stream. A frame makes thousands of these and
  // none needs an intermediate array. Each reads and validates its values into locals before it
  // reserves, so a nested command lands ahead of the record being built.
  setPipeline(handle) {
    const checked = u32(handle, 'command field');
    const at = this.#reserve(Opcode.SET_PIPELINE, 4);
    this.#view.setUint32(at, checked, true);
    this.#commit(4);
  }

  setBindGroup(index, handle, offsets) {
    // WebGPU reads the offsets through their iterator. Materialize here, where the value enters the
    // recorder, unless it is an ordinary array whose iterator is the index order, which the draw
    // path then reads without allocating anything.
    if (!Array.isArray(offsets) || offsets[Symbol.iterator] !== Array.prototype[Symbol.iterator]) {
      offsets = Array.from(offsets);
    }
    const count = offsets.length;
    // The offsets spread into words at the base, so a hole arrived as undefined and u32 rejected it.
    const checked = this.#readValues(count, (i, read) => {
      read[i] = u32(offsets[i], 'command field');
    });
    const indexChecked = u32(index, 'command field');
    const handleChecked = u32(handle, 'command field');
    const length = 12 + count * 4;
    const at = this.#reserve(Opcode.SET_BIND_GROUP, length);
    const view = this.#view;
    view.setUint32(at, indexChecked, true);
    view.setUint32(at + 4, handleChecked, true);
    view.setUint32(at + 8, count, true);
    for (let i = 0; i < count; i++) view.setUint32(at + 12 + i * 4, checked[i], true);
    this.#commit(length);
  }

  draw(vertices, instances, firstVertex, firstInstance) {
    const verticesChecked = u32(vertices, 'command field');
    const instancesChecked = u32(instances, 'command field');
    const firstVertexChecked = u32(firstVertex, 'command field');
    const firstInstanceChecked = u32(firstInstance, 'command field');
    const at = this.#reserve(Opcode.DRAW, 16);
    const view = this.#view;
    view.setUint32(at, verticesChecked, true);
    view.setUint32(at + 4, instancesChecked, true);
    view.setUint32(at + 8, firstVertexChecked, true);
    view.setUint32(at + 12, firstInstanceChecked, true);
    this.#commit(16);
  }

  drawIndexed(indices, instances, firstIndex, baseVertex, firstInstance) {
    const indicesChecked = u32(indices, 'command field');
    const instancesChecked = u32(instances, 'command field');
    const firstIndexChecked = u32(firstIndex, 'command field');
    const baseVertexChecked = u32(baseVertex, 'command field');
    const firstInstanceChecked = u32(firstInstance, 'command field');
    const at = this.#reserve(Opcode.DRAW_INDEXED, 20);
    const view = this.#view;
    view.setUint32(at, indicesChecked, true);
    view.setUint32(at + 4, instancesChecked, true);
    view.setUint32(at + 8, firstIndexChecked, true);
    view.setUint32(at + 12, baseVertexChecked, true);
    view.setUint32(at + 16, firstInstanceChecked, true);
    this.#commit(20);
  }

  setViewport(x, y, width, height, minDepth, maxDepth) {
    if (!Number.isFinite(x) || !Number.isFinite(y) || !Number.isFinite(width) || !Number.isFinite(height) ||
        !Number.isFinite(minDepth) || !Number.isFinite(maxDepth)) throw new RangeError('Invalid command float');
    const at = this.#reserve(Opcode.SET_VIEWPORT, 24);
    const view = this.#view;
    view.setFloat32(at, x, true);
    view.setFloat32(at + 4, y, true);
    view.setFloat32(at + 8, width, true);
    view.setFloat32(at + 12, height, true);
    view.setFloat32(at + 16, minDepth, true);
    view.setFloat32(at + 20, maxDepth, true);
    this.#commit(24);
  }

  setScissor(x, y, width, height) {
    const xChecked = u32(x, 'command field');
    const yChecked = u32(y, 'command field');
    const widthChecked = u32(width, 'command field');
    const heightChecked = u32(height, 'command field');
    const at = this.#reserve(Opcode.SET_SCISSOR, 16);
    const view = this.#view;
    view.setUint32(at, xChecked, true);
    view.setUint32(at + 4, yChecked, true);
    view.setUint32(at + 8, widthChecked, true);
    view.setUint32(at + 12, heightChecked, true);
    this.#commit(16);
  }

  setStencilReference(reference) {
    const checked = u32(reference, 'command field');
    const at = this.#reserve(Opcode.SET_STENCIL_REFERENCE, 4);
    this.#view.setUint32(at, checked, true);
    this.#commit(4);
  }

  dispatch(x, y, z) {
    const xChecked = u32(x, 'command field');
    const yChecked = u32(y, 'command field');
    const zChecked = u32(z, 'command field');
    const at = this.#reserve(Opcode.DISPATCH, 12);
    const view = this.#view;
    view.setUint32(at, xChecked, true);
    view.setUint32(at + 4, yChecked, true);
    view.setUint32(at + 8, zChecked, true);
    this.#commit(12);
  }

  createTextureView(handle, texture, descriptor) {
    const values = [u32(handle, 'handle', true), u32(texture, 'texture', true), u32(descriptor.baseMip, 'view field'),
      u32(descriptor.mips, 'view field'), u32(descriptor.baseLayer, 'view field'), u32(descriptor.layers, 'view field'),
      u32(descriptor.dimension, 'view field'), u32(descriptor.aspect, 'view field'), u32(descriptor.usage, 'view field')];
    const at = this.#reserve(Opcode.CREATE_TEXTURE_VIEW, 36);
    const view = this.#view;
    values.forEach((value, index) => view.setUint32(at + index * 4, value, true));
    this.#commit(36);
  }

  writeTexture(handle, descriptor, data) {
    if (!(data instanceof Uint8Array)) throw new TypeError('Texture data must be a Uint8Array');
    const values = [u32(handle, 'handle', true), u32(descriptor.mip, 'texture field'), u32(descriptor.x, 'texture field'),
      u32(descriptor.y, 'texture field'), u32(descriptor.layer, 'texture field'), u32(descriptor.bytesPerRow, 'texture field'),
      u32(descriptor.rowsPerImage, 'texture field'), u32(descriptor.width, 'texture field'), u32(descriptor.height, 'texture field'),
      u32(descriptor.layers, 'texture field')];
    const length = 40 + data.length;
    const at = this.#reserve(Opcode.WRITE_TEXTURE, length);
    const view = this.#view;
    values.forEach((value, index) => view.setUint32(at + index * 4, value, true));
    this.#buf.set(data, at + 40);
    this.#commit(length);
  }

  readTexture(request, handle, descriptor) {
    const values = [u32(request, 'request', true), u32(handle, 'handle', true), u32(descriptor.mip, 'texture field'),
      u32(descriptor.x, 'texture field'), u32(descriptor.y, 'texture field'), u32(descriptor.layer, 'texture field'),
      u32(descriptor.width, 'texture field'), u32(descriptor.height, 'texture field')];
    const at = this.#reserve(Opcode.READ_TEXTURE, 32);
    const view = this.#view;
    values.forEach((value, index) => view.setUint32(at + index * 4, value, true));
    this.#commit(32);
  }

  destroyTexture(handle) {
    const checked = u32(handle, 'handle', true);
    const at = this.#reserve(Opcode.DESTROY_TEXTURE, 4);
    this.#view.setUint32(at, checked, true);
    this.#commit(4);
  }

  createBuffer(handle, size, usage, label = '') {
    const name = encodeUtf8(label);
    const handleChecked = u32(handle, 'handle', true);
    const sizeChecked = u64Value(size, 'size');
    const usageChecked = u32(usage, 'usage');
    const length = 20 + name.length;
    const at = this.#reserve(Opcode.CREATE_BUFFER, length);
    const view = this.#view;
    view.setUint32(at, handleChecked, true);
    setU64(view, at + 4, sizeChecked, 'size');
    view.setUint32(at + 12, usageChecked, true);
    view.setUint32(at + 16, name.length, true);
    this.#buf.set(name, at + 20);
    this.#commit(length);
  }

  writeBuffer(handle, offset, data) {
    if (!(data instanceof Uint8Array)) throw new TypeError('Buffer data must be a Uint8Array');
    const handleChecked = u32(handle, 'handle', true);
    const offsetChecked = u64Value(offset, 'offset');
    const length = 12 + data.byteLength;
    const at = this.#reserve(Opcode.WRITE_BUFFER, length);
    const view = this.#view;
    view.setUint32(at, handleChecked, true);
    setU64(view, at + 4, offsetChecked, 'offset');
    this.#buf.set(data, at + 12);
    this.#commit(length);
  }

  // An unmap, with the data written to the mapped range from `offset` on, which a range mapped for reading has none of.
  unmapBuffer(handle, offset, data) {
    if (!(data instanceof Uint8Array)) throw new TypeError('Buffer data must be a Uint8Array');
    const handleChecked = u32(handle, 'handle', true);
    const offsetChecked = u64Value(offset, 'unmap offset');
    const length = 12 + data.byteLength;
    const at = this.#reserve(Opcode.UNMAP_BUFFER, length);
    const view = this.#view;
    view.setUint32(at, handleChecked, true);
    setU64(view, at + 4, offsetChecked, 'unmap offset');
    this.#buf.set(data, at + 12);
    this.#commit(length);
  }

  readBuffer(request, handle, offset, size) {
    const requestChecked = u32(request, 'request', true);
    const handleChecked = u32(handle, 'handle', true);
    const offsetChecked = u64Value(offset, 'offset');
    const sizeChecked = u64Value(size, 'size');
    const at = this.#reserve(Opcode.READ_BUFFER, 24);
    const view = this.#view;
    view.setUint32(at, requestChecked, true);
    view.setUint32(at + 4, handleChecked, true);
    setU64(view, at + 8, offsetChecked, 'offset');
    setU64(view, at + 16, sizeChecked, 'size');
    this.#commit(24);
  }

  destroyResource(handle) {
    const checked = u32(handle, 'handle', true);
    const at = this.#reserve(Opcode.DESTROY_RESOURCE, 4);
    this.#view.setUint32(at, checked, true);
    this.#commit(4);
  }

  destroyBuffer(handle) {
    const checked = u32(handle, 'handle', true);
    const at = this.#reserve(Opcode.DESTROY_BUFFER, 4);
    this.#view.setUint32(at, checked, true);
    this.#commit(4);
  }

  finish(frame = 0) {
    const frameValue = u32(frame, 'frame');
    const size = this.#offset;
    const view = this.#view;
    view.setUint32(0, MAGIC, true);
    view.setUint16(4, VERSION, true);
    view.setUint16(6, 0, true);
    view.setUint32(8, size, true);
    view.setUint32(12, frameValue, true);
    view.setUint32(16, this.#count, true);
    const bytes = this.#buf.slice(0, size);
    this.#offset = HEADER_SIZE;
    this.#count = 0;
    this.#releaseOversizeBuffer();
    return bytes;
  }
}

export function streamFrame(bytes) {
  return new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength).getUint32(12, true);
}

export function decodeCommands(bytes) {
  if (!(bytes instanceof Uint8Array)) throw new TypeError('Command stream must be a Uint8Array');
  if (bytes.byteLength < HEADER_SIZE) throw new RangeError('Truncated command stream header');
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  if (view.getUint32(0, true) !== MAGIC) throw new Error('Invalid command stream magic');
  const version = view.getUint16(4, true);
  if (version !== VERSION) throw new Error(`Command stream version ${version} is not supported: this decoder reads version ${VERSION}`);
  if (view.getUint16(6, true) !== 0) throw new Error('Unsupported command stream flags');
  if (view.getUint32(8, true) !== bytes.byteLength) throw new RangeError('Invalid command stream length');
  const count = view.getUint32(16, true);
  const records = [];
  let offset = HEADER_SIZE;
  for (let i = 0; i < count; i++) {
    if (offset + RECORD_SIZE > bytes.byteLength) throw new RangeError('Truncated command record');
    const opcode = view.getUint16(offset, true);
    if (!validOpcodes.has(opcode)) throw new Error('Unknown GPU opcode');
    if (view.getUint16(offset + 2, true) !== 0) throw new Error('Unsupported command flags');
    const size = view.getUint32(offset + 4, true);
    offset += RECORD_SIZE;
    if (size > bytes.byteLength - offset) throw new RangeError('Truncated command payload');
    records.push({ opcode, payload: bytes.slice(offset, offset + size) });
    offset += size;
  }
  if (offset !== bytes.byteLength) throw new RangeError('Trailing command stream data');
  return records;
}
