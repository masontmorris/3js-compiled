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
// A one-off upload can grow the buffer past this; `finish` then shrinks it, so steady-state memory
// stays at what an ordinary frame needs.
const RETAINED_CAPACITY = 4 * 1024 * 1024;
const EMPTY = new Uint8Array(0);
const APPEND_RAW = Symbol.for('threejsc.commandEncoder.appendRaw');
const validOpcodes = new Set(Object.values(Opcode));

function u32(value, name, nonzero = false) {
  if (!Number.isInteger(value) || value < (nonzero ? 1 : 0) || value > 0xffffffff) {
    throw new RangeError(`Invalid ${name}`);
  }
  return value;
}

// Writes an unsigned 64-bit value little-endian. A safe integer converts through its low and high
// 32-bit halves, which avoids the BigInt allocation a per-draw buffer range would otherwise make.
function setU64(view, offset, value, name) {
  if (typeof value === 'bigint') {
    if (value < 0n || value > 0xffffffffffffffffn) throw new RangeError(`Invalid ${name}`);
    view.setBigUint64(offset, value, true);
  } else if (typeof value === 'number' && Number.isSafeInteger(value) && value >= 0) {
    view.setUint32(offset, value >>> 0, true);
    view.setUint32(offset + 4, Math.floor(value / 0x100000000), true);
  } else {
    throw new RangeError(`Invalid ${name}`);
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

// A pass's timestampWrites: the query set handle, or 0 for none, and the two write indexes, each 0xffffffff when absent.
function timestampWrites(view, offset, timestamps) {
  if (timestamps === null) return;
  const index = value => value === undefined ? 0xffffffff : u32(value, 'timestamp write index');
  view.setUint32(offset, u32(timestamps.querySet, 'query set handle', true), true);
  view.setUint32(offset + 4, index(timestamps.begin), true);
  view.setUint32(offset + 8, index(timestamps.end), true);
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

  [APPEND_RAW](bytes, count) {
    const end = this.#offset + bytes.byteLength;
    if (end > 0xffffffff) throw new RangeError('Command stream is too large');
    this.#grow(end);
    this.#buf.set(bytes, this.#offset);
    this.#offset = end;
    this.#count += count;
  }

  createShader(handle, label, code, request = 0) {
    if (typeof label !== 'string' || typeof code !== 'string') throw new TypeError('Shader label and code must be strings');
    const name = encodeUtf8(label);
    const source = encodeUtf8(code);
    const length = 16 + name.length + source.length;
    const at = this.#reserve(Opcode.CREATE_SHADER, length);
    const view = this.#view;
    view.setUint32(at, u32(handle, 'handle', true), true);
    view.setUint32(at + 4, name.length, true);
    view.setUint32(at + 8, source.length, true);
    view.setUint32(at + 12, u32(request, 'request'), true);
    this.#buf.set(name, at + 16);
    this.#buf.set(source, at + 16 + name.length);
    this.#commit(length);
  }

  createTexture(handle, descriptor) {
    const format = descriptor.format;
    if (typeof format !== 'string' || !/^[a-z0-9-]+$/.test(format)) throw new TypeError('Invalid texture format');
    const label = encodeUtf8(descriptor.label ?? '');
    const length = 36 + format.length + label.length;
    const at = this.#reserve(Opcode.CREATE_TEXTURE, length);
    const view = this.#view;
    const values = [u32(handle, 'handle', true), descriptor.width, descriptor.height, descriptor.layers, descriptor.mips, descriptor.samples, descriptor.usage, format.length, label.length];
    values.forEach((value, index) => view.setUint32(at + index * 4, u32(value, 'texture field'), true));
    for (let i = 0; i < format.length; i++) this.#buf[at + 36 + i] = format.charCodeAt(i);
    this.#buf.set(label, at + 36 + format.length);
    this.#commit(length);
  }

  createSampler(handle, descriptor) {
    const at = this.#reserve(Opcode.CREATE_SAMPLER, 44);
    const view = this.#view;
    const values = [u32(handle, 'handle', true), descriptor.addressU, descriptor.addressV, descriptor.addressW, descriptor.mag, descriptor.min, descriptor.mipmap];
    values.forEach((value, index) => view.setUint32(at + index * 4, u32(value, 'sampler field'), true));
    if (!Number.isFinite(descriptor.lodMin) || !Number.isFinite(descriptor.lodMax)) throw new RangeError('Invalid sampler LOD');
    view.setFloat32(at + 28, descriptor.lodMin, true);
    view.setFloat32(at + 32, descriptor.lodMax, true);
    view.setUint32(at + 36, u32(descriptor.compare, 'sampler compare'), true);
    view.setUint32(at + 40, u32(descriptor.anisotropy, 'sampler anisotropy'), true);
    this.#commit(44);
  }

  createBindGroupLayout(handle, entries) {
    const length = 8 + entries.length * 32;
    const at = this.#reserve(Opcode.CREATE_BIND_GROUP_LAYOUT, length);
    const view = this.#view;
    view.setUint32(at, u32(handle, 'handle', true), true);
    view.setUint32(at + 4, u32(entries.length, 'entry count'), true);
    entries.forEach((entry, index) => {
      const offset = at + 8 + index * 32;
      [entry.binding, entry.visibility, entry.kind, entry.type, entry.dimension, entry.flags].forEach((value, i) =>
        view.setUint32(offset + i * 4, u32(value, 'layout entry'), true));
      setU64(view, offset + 24, entry.minSize, 'minimum binding size');
    });
    this.#commit(length);
  }

  createBindGroup(handle, layout, entries) {
    const length = 12 + entries.length * 28;
    const at = this.#reserve(Opcode.CREATE_BIND_GROUP, length);
    const view = this.#view;
    view.setUint32(at, u32(handle, 'handle', true), true);
    view.setUint32(at + 4, u32(layout, 'layout', true), true);
    view.setUint32(at + 8, u32(entries.length, 'entry count'), true);
    entries.forEach((entry, index) => {
      const offset = at + 12 + index * 28;
      view.setUint32(offset, u32(entry.binding, 'binding'), true);
      view.setUint32(offset + 4, u32(entry.kind, 'binding kind'), true);
      view.setUint32(offset + 8, u32(entry.handle, 'resource handle', true), true);
      setU64(view, offset + 12, entry.offset, 'buffer offset');
      setU64(view, offset + 20, entry.size, 'buffer size');
    });
    this.#commit(length);
  }

  createPipelineLayout(handle, layouts) {
    const length = 8 + layouts.length * 4;
    const at = this.#reserve(Opcode.CREATE_PIPELINE_LAYOUT, length);
    const view = this.#view;
    view.setUint32(at, u32(handle, 'handle', true), true);
    view.setUint32(at + 4, u32(layouts.length, 'layout count'), true);
    layouts.forEach((layout, index) => view.setUint32(at + 8 + index * 4, u32(layout, 'layout handle', true), true));
    this.#commit(length);
  }

  copyBufferToBuffer(source, sourceOffset, destination, destinationOffset, size) {
    const at = this.#reserve(Opcode.COPY_BUFFER_TO_BUFFER, 32);
    const view = this.#view;
    view.setUint32(at, u32(source, 'buffer handle', true), true);
    setU64(view, at + 4, sourceOffset, 'buffer offset');
    view.setUint32(at + 12, u32(destination, 'buffer handle', true), true);
    setU64(view, at + 16, destinationOffset, 'buffer offset');
    setU64(view, at + 24, size, 'copy size');
    this.#commit(32);
  }

  clearBuffer(handle, offset, size) {
    const at = this.#reserve(Opcode.CLEAR_BUFFER, 20);
    const view = this.#view;
    view.setUint32(at, u32(handle, 'buffer handle', true), true);
    setU64(view, at + 4, offset, 'buffer offset');
    setU64(view, at + 12, size, 'clear size');
    this.#commit(20);
  }

  // A copy between a buffer and a texture, as COPY_BUFFER_TO_TEXTURE or COPY_TEXTURE_TO_BUFFER.
  bufferTextureCopy(opcode, buffer, texture, extent) {
    const at = this.#reserve(opcode, 56);
    const view = this.#view;
    [buffer.handle, buffer.bytesPerRow, buffer.rowsPerImage, texture.handle, texture.mip, texture.x, texture.y, texture.layer,
      texture.aspect, extent.width, extent.height, extent.layers]
      .forEach((value, index) => view.setUint32(at + index * 4, u32(value, 'copy field'), true));
    setU64(view, at + 48, buffer.offset, 'buffer offset');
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
    const length = 4 + bytes.length;
    const at = this.#reserve(Opcode.CREATE_RENDER_PIPELINE, length);
    this.#view.setUint32(at, u32(handle, 'handle', true), true);
    this.#buf.set(bytes, at + 4);
    this.#commit(length);
  }

  // `timestamps` is a pass's timestampWrites as { querySet, begin, end } handles and indexes, or null.
  beginRenderPass(colors, depth, timestamps = null) {
    const length = 4 + colors.length * 52 + 44;
    const at = this.#reserve(Opcode.BEGIN_RENDER_PASS, length);
    const view = this.#view;
    // A null attachment, an absent depth block and absent timestamps record as zero bytes, as the
    // fresh payload this used to allocate left them.
    this.#buf.fill(0, at, at + length);
    view.setUint32(at, u32(colors.length, 'color attachment count'), true);
    colors.forEach((color, index) => {
      const offset = at + 4 + index * 52;
      if (color === null) return;
      view.setUint32(offset, 1 | (color.resolve === null ? 0 : 2), true);
      view.setUint32(offset + 4, u32(color.view, 'view handle'), true);
      view.setUint32(offset + 8, u32(color.resolve ?? 0, 'resolve handle'), true);
      view.setUint32(offset + 12, u32(color.load, 'load operation'), true);
      view.setUint32(offset + 16, u32(color.store, 'store operation'), true);
      if (color.clear.length !== 4) throw new RangeError('Invalid clear color');
      color.clear.forEach((component, i) => {
        if (!Number.isFinite(component)) throw new RangeError('Invalid clear color');
        view.setFloat64(offset + 20 + i * 8, component, true);
      });
    });
    if (depth !== null) {
      const offset = at + 4 + colors.length * 52;
      view.setUint32(offset, u32(depth.view, 'depth view', true), true);
      view.setUint32(offset + 4, u32(depth.flags, 'depth flags'), true);
      view.setUint32(offset + 8, u32(depth.depthLoad, 'depth load'), true);
      view.setUint32(offset + 12, u32(depth.depthStore, 'depth store'), true);
      if (!Number.isFinite(depth.depthClear)) throw new RangeError('Invalid depth clear value');
      view.setFloat32(offset + 16, depth.depthClear, true);
      view.setUint32(offset + 20, u32(depth.stencilLoad, 'stencil load'), true);
      view.setUint32(offset + 24, u32(depth.stencilStore, 'stencil store'), true);
      view.setUint32(offset + 28, u32(depth.stencilClear, 'stencil clear'), true);
    }
    timestampWrites(view, at + 4 + colors.length * 52 + 32, timestamps);
    this.#commit(length);
  }

  beginComputePass(timestamps = null) {
    const at = this.#reserve(Opcode.BEGIN_COMPUTE_PASS, 12);
    this.#buf.fill(0, at, at + 12);
    timestampWrites(this.#view, at, timestamps);
    this.#commit(12);
  }

  createComputePipeline(handle, descriptor) {
    const label = encodeUtf8(descriptor.label);
    const entry = encodeUtf8(descriptor.entryPoint ?? '');
    const length = 20 + label.length + entry.length;
    const at = this.#reserve(Opcode.CREATE_COMPUTE_PIPELINE, length);
    const view = this.#view;
    [u32(handle, 'handle', true), u32(descriptor.layout, 'layout'), u32(descriptor.module, 'shader', true), label.length, entry.length]
      .forEach((value, index) => view.setUint32(at + index * 4, value, true));
    this.#buf.set(label, at + 20);
    this.#buf.set(entry, at + 20 + label.length);
    this.#commit(length);
  }

  dispatchIndirect(buffer, offset) {
    const at = this.#reserve(Opcode.DISPATCH_INDIRECT, 12);
    const view = this.#view;
    view.setUint32(at, u32(buffer, 'buffer handle', true), true);
    setU64(view, at + 4, offset, 'indirect offset');
    this.#commit(12);
  }

  createQuerySet(handle, type, count, label = '') {
    const name = encodeUtf8(label);
    const length = 16 + name.length;
    const at = this.#reserve(Opcode.CREATE_QUERY_SET, length);
    const view = this.#view;
    [u32(handle, 'handle', true), u32(type, 'query type'), u32(count, 'query count'), name.length].forEach((value, index) => view.setUint32(at + index * 4, value, true));
    this.#buf.set(name, at + 16);
    this.#commit(length);
  }

  resolveQuerySet(querySet, first, count, buffer, offset) {
    const at = this.#reserve(Opcode.RESOLVE_QUERY_SET, 24);
    const view = this.#view;
    [u32(querySet, 'query set handle', true), u32(first, 'first query'), u32(count, 'query count'), u32(buffer, 'buffer handle', true)]
      .forEach((value, index) => view.setUint32(at + index * 4, value, true));
    setU64(view, at + 16, offset, 'buffer offset');
    this.#commit(24);
  }

  mapBuffer(request, handle, mode, offset, size) {
    const at = this.#reserve(Opcode.MAP_BUFFER, 28);
    const view = this.#view;
    [u32(request, 'request', true), u32(handle, 'handle', true), u32(mode, 'map mode')].forEach((value, index) => view.setUint32(at + index * 4, value, true));
    setU64(view, at + 12, offset, 'map offset');
    setU64(view, at + 20, size, 'map size');
    this.#commit(28);
  }

  // Records sit contiguously in the flat buffer, so a copy is one splice of already-encoded bytes.
  // A bundle's copy of CommandEncoder can differ from the host shim's, so splice via a registered symbol
  // or fall back to public append() if an older encoder does not expose it.
  copyTo(destination) {
    if (this.#count === 0) return;
    const raw = this.#buf.subarray(HEADER_SIZE, this.#offset);
    if (typeof destination[APPEND_RAW] === 'function') {
      destination[APPEND_RAW](raw, this.#count);
      return;
    }
    const view = this.#view;
    let offset = HEADER_SIZE;
    for (let i = 0; i < this.#count; i++) {
      const opcode = view.getUint16(offset, true);
      const length = view.getUint32(offset + 4, true);
      offset += RECORD_SIZE;
      destination.append(opcode, this.#buf.subarray(offset, offset + length));
      offset += length;
    }
  }

  drainTo(destination) {
    this.copyTo(destination);
    this.#offset = HEADER_SIZE;
    this.#count = 0;
  }

  words(opcode, values) {
    const length = values.length * 4;
    const at = this.#reserve(opcode, length);
    const view = this.#view;
    for (let index = 0; index < values.length; index++) {
      view.setUint32(at + index * 4, u32(values[index], 'command field'), true);
    }
    this.#commit(length);
  }

  floats(opcode, values, size) {
    const length = values.length * size;
    const at = this.#reserve(opcode, length);
    const view = this.#view;
    for (let index = 0; index < values.length; index++) {
      const value = values[index];
      if (!Number.isFinite(value)) throw new RangeError('Invalid command float');
      if (size === 4) view.setFloat32(at + index * size, value, true);
      else view.setFloat64(at + index * size, value, true);
    }
    this.#commit(length);
  }

  bufferRange(opcode, first, handle, offset, size) {
    const at = this.#reserve(opcode, 24);
    const view = this.#view;
    view.setUint32(at, u32(first, 'slot or format'), true);
    view.setUint32(at + 4, u32(handle, 'buffer handle', true), true);
    setU64(view, at + 8, offset, 'buffer offset');
    setU64(view, at + 16, size, 'buffer size');
    this.#commit(24);
  }

  // The draw-path commands, written straight into the stream. A frame makes thousands of these and
  // none needs an intermediate array.
  setPipeline(handle) {
    const at = this.#reserve(Opcode.SET_PIPELINE, 4);
    this.#view.setUint32(at, u32(handle, 'command field'), true);
    this.#commit(4);
  }

  setBindGroup(index, handle, offsets) {
    const length = 12 + offsets.length * 4;
    const at = this.#reserve(Opcode.SET_BIND_GROUP, length);
    const view = this.#view;
    view.setUint32(at, u32(index, 'command field'), true);
    view.setUint32(at + 4, u32(handle, 'command field'), true);
    view.setUint32(at + 8, u32(offsets.length, 'command field'), true);
    for (let i = 0; i < offsets.length; i++) view.setUint32(at + 12 + i * 4, u32(offsets[i], 'command field'), true);
    this.#commit(length);
  }

  draw(vertices, instances, firstVertex, firstInstance) {
    const at = this.#reserve(Opcode.DRAW, 16);
    const view = this.#view;
    view.setUint32(at, u32(vertices, 'command field'), true);
    view.setUint32(at + 4, u32(instances, 'command field'), true);
    view.setUint32(at + 8, u32(firstVertex, 'command field'), true);
    view.setUint32(at + 12, u32(firstInstance, 'command field'), true);
    this.#commit(16);
  }

  drawIndexed(indices, instances, firstIndex, baseVertex, firstInstance) {
    const at = this.#reserve(Opcode.DRAW_INDEXED, 20);
    const view = this.#view;
    view.setUint32(at, u32(indices, 'command field'), true);
    view.setUint32(at + 4, u32(instances, 'command field'), true);
    view.setUint32(at + 8, u32(firstIndex, 'command field'), true);
    view.setUint32(at + 12, u32(baseVertex, 'command field'), true);
    view.setUint32(at + 16, u32(firstInstance, 'command field'), true);
    this.#commit(20);
  }

  setViewport(x, y, width, height, minDepth, maxDepth) {
    const at = this.#reserve(Opcode.SET_VIEWPORT, 24);
    const view = this.#view;
    const values = [x, y, width, height, minDepth, maxDepth];
    for (let index = 0; index < values.length; index++) {
      const value = values[index];
      if (!Number.isFinite(value)) throw new RangeError('Invalid command float');
      view.setFloat32(at + index * 4, value, true);
    }
    this.#commit(24);
  }

  setScissor(x, y, width, height) {
    const at = this.#reserve(Opcode.SET_SCISSOR, 16);
    const view = this.#view;
    view.setUint32(at, u32(x, 'command field'), true);
    view.setUint32(at + 4, u32(y, 'command field'), true);
    view.setUint32(at + 8, u32(width, 'command field'), true);
    view.setUint32(at + 12, u32(height, 'command field'), true);
    this.#commit(16);
  }

  setStencilReference(reference) {
    const at = this.#reserve(Opcode.SET_STENCIL_REFERENCE, 4);
    this.#view.setUint32(at, u32(reference, 'command field'), true);
    this.#commit(4);
  }

  dispatch(x, y, z) {
    const at = this.#reserve(Opcode.DISPATCH, 12);
    const view = this.#view;
    view.setUint32(at, u32(x, 'command field'), true);
    view.setUint32(at + 4, u32(y, 'command field'), true);
    view.setUint32(at + 8, u32(z, 'command field'), true);
    this.#commit(12);
  }

  createTextureView(handle, texture, descriptor) {
    const at = this.#reserve(Opcode.CREATE_TEXTURE_VIEW, 36);
    const view = this.#view;
    const values = [u32(handle, 'handle', true), u32(texture, 'texture', true), descriptor.baseMip, descriptor.mips, descriptor.baseLayer, descriptor.layers, descriptor.dimension, descriptor.aspect, descriptor.usage];
    values.forEach((value, index) => view.setUint32(at + index * 4, u32(value, 'view field'), true));
    this.#commit(36);
  }

  writeTexture(handle, descriptor, data) {
    if (!(data instanceof Uint8Array)) throw new TypeError('Texture data must be a Uint8Array');
    const length = 40 + data.length;
    const at = this.#reserve(Opcode.WRITE_TEXTURE, length);
    const view = this.#view;
    const values = [u32(handle, 'handle', true), descriptor.mip, descriptor.x, descriptor.y, descriptor.layer, descriptor.bytesPerRow, descriptor.rowsPerImage, descriptor.width, descriptor.height, descriptor.layers];
    values.forEach((value, index) => view.setUint32(at + index * 4, u32(value, 'texture field'), true));
    this.#buf.set(data, at + 40);
    this.#commit(length);
  }

  readTexture(request, handle, descriptor) {
    const at = this.#reserve(Opcode.READ_TEXTURE, 32);
    const view = this.#view;
    const values = [u32(request, 'request', true), u32(handle, 'handle', true), descriptor.mip, descriptor.x, descriptor.y, descriptor.layer, descriptor.width, descriptor.height];
    values.forEach((value, index) => view.setUint32(at + index * 4, u32(value, 'texture field'), true));
    this.#commit(32);
  }

  destroyTexture(handle) {
    const at = this.#reserve(Opcode.DESTROY_TEXTURE, 4);
    this.#view.setUint32(at, u32(handle, 'handle', true), true);
    this.#commit(4);
  }

  createBuffer(handle, size, usage, label = '') {
    const name = encodeUtf8(label);
    const length = 20 + name.length;
    const at = this.#reserve(Opcode.CREATE_BUFFER, length);
    const view = this.#view;
    view.setUint32(at, u32(handle, 'handle', true), true);
    setU64(view, at + 4, size, 'size');
    view.setUint32(at + 12, u32(usage, 'usage'), true);
    view.setUint32(at + 16, name.length, true);
    this.#buf.set(name, at + 20);
    this.#commit(length);
  }

  writeBuffer(handle, offset, data) {
    if (!(data instanceof Uint8Array)) throw new TypeError('Buffer data must be a Uint8Array');
    const length = 12 + data.byteLength;
    const at = this.#reserve(Opcode.WRITE_BUFFER, length);
    const view = this.#view;
    view.setUint32(at, u32(handle, 'handle', true), true);
    setU64(view, at + 4, offset, 'offset');
    this.#buf.set(data, at + 12);
    this.#commit(length);
  }

  // An unmap, with the data written to the mapped range from `offset` on, which a range mapped for reading has none of.
  unmapBuffer(handle, offset, data) {
    if (!(data instanceof Uint8Array)) throw new TypeError('Buffer data must be a Uint8Array');
    const length = 12 + data.byteLength;
    const at = this.#reserve(Opcode.UNMAP_BUFFER, length);
    const view = this.#view;
    view.setUint32(at, u32(handle, 'handle', true), true);
    setU64(view, at + 4, offset, 'unmap offset');
    this.#buf.set(data, at + 12);
    this.#commit(length);
  }

  readBuffer(request, handle, offset, size) {
    const at = this.#reserve(Opcode.READ_BUFFER, 24);
    const view = this.#view;
    view.setUint32(at, u32(request, 'request', true), true);
    view.setUint32(at + 4, u32(handle, 'handle', true), true);
    setU64(view, at + 8, offset, 'offset');
    setU64(view, at + 16, size, 'size');
    this.#commit(24);
  }

  destroyResource(handle) {
    const at = this.#reserve(Opcode.DESTROY_RESOURCE, 4);
    this.#view.setUint32(at, u32(handle, 'handle', true), true);
    this.#commit(4);
  }

  destroyBuffer(handle) {
    const at = this.#reserve(Opcode.DESTROY_BUFFER, 4);
    this.#view.setUint32(at, u32(handle, 'handle', true), true);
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
    if (this.#buf.byteLength > RETAINED_CAPACITY) {
      this.#buf = new Uint8Array(INITIAL_CAPACITY);
      this.#view = new DataView(this.#buf.buffer);
    }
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
