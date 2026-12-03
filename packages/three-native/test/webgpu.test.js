import assert from 'node:assert/strict';
import test from 'node:test';
import { setImmediate } from 'node:timers/promises';
import { setFlagsFromString } from 'node:v8';
import { runInNewContext } from 'node:vm';
import { decodeCommands, Opcode } from '../src/commands.js';
import { OffscreenCanvas, setCanvasWebGPU } from '../src/platform/canvas2d.js';
import { Document } from '../src/platform/dom.js';
import { createGPU, RecordingCanvasContext } from '../src/platform/webgpu.js';

test('GPU adapter exposes capabilities and validates the device descriptor', async () => {
  const gpu = createGPU({ maxTextureDimension2D: 16384 }, ['core-features-and-limits', 'timestamp-query']);
  const adapter = await gpu.requestAdapter();
  assert.equal(gpu.getPreferredCanvasFormat(), 'bgra8unorm');
  assert.equal(await gpu.requestAdapter({ forceFallbackAdapter: true }), null);
  assert.ok(adapter.features.has('timestamp-query'));
  assert.equal(adapter.limits.maxTextureDimension2D, 16384);
  assert.equal(typeof adapter.info.vendor, 'string');
  await assert.rejects(adapter.requestDevice({ requiredFeatures: ['shader-f16'] }), TypeError);
  await assert.rejects(adapter.requestDevice({ requiredLimits: { maxTextureDimension2D: 32768 } }), { name: 'OperationError' });
  const device = await adapter.requestDevice({
    requiredFeatures: ['timestamp-query'],
    requiredLimits: { maxTextureDimension2D: 16384 },
    label: 'test device',
  });
  try {
    assert.equal(device.label, 'test device');
    assert.ok(device.features.has('timestamp-query'));
    assert.equal(device.limits.maxTextureDimension2D, 16384);
    assert.equal(device.adapterInfo, adapter.info);
    await assert.rejects(adapter.requestDevice(), { name: 'OperationError' });
  } finally {
    device.destroy();
  }
});

test('WebGPU canvases acquire one texture per frame and submit recorded work', async () => {
  setCanvasWebGPU(RecordingCanvasContext);
  const gpu = createGPU({});
  const adapter = await gpu.requestAdapter();
  const device = await adapter.requestDevice();
  const frames = [];
  globalThis.submitGpuCommands = bytes => frames.push(decodeCommands(bytes));
  try {
    const document = new Document({});
    assert.ok(document.createElement('canvas').getContext('webgpu') instanceof GPUCanvasContext);
    const canvas = new OffscreenCanvas(40, 30);
    const context = canvas.getContext('webgpu');
    assert.equal(canvas.getContext('webgpu'), context);
    assert.equal(canvas.getContext('2d'), null);
    const canvas2D = document.createElement('canvas');
    assert.ok(canvas2D.getContext('2d'));
    assert.equal(canvas2D.getContext('webgpu'), null);

    assert.equal(context.getConfiguration(), null);
    assert.throws(() => context.getCurrentTexture(), { name: 'InvalidStateError' });
    const format = gpu.getPreferredCanvasFormat();
    assert.throws(() => context.configure({ device, format, usage: GPUTextureUsage.COPY_DST }), { name: 'NotSupportedError' });
    assert.equal(context.getConfiguration(), null);
    context.configure({ device, format });
    const configuration = context.getConfiguration();
    assert.equal(configuration.device, device);
    assert.equal(configuration.format, format);
    configuration.format = 'rgba8unorm';
    const texture = context.getCurrentTexture();
    assert.equal(texture.format, format);
    assert.equal(texture.usage, GPUTextureUsage.RENDER_ATTACHMENT);
    assert.equal(texture.width, 40);
    assert.equal(texture.height, 30);
    assert.equal(context.getCurrentTexture(), texture);

    const encoder = device.createCommandEncoder();
    encoder.beginRenderPass({
      colorAttachments: [{ view: texture.createView(), loadOp: 'clear', clearValue: [0, 1, 0, 1], storeOp: 'store' }],
    }).end();
    device.queue.submit([encoder.finish()]);
    globalThis.__gpuFrameEnd();
    assert.equal(frames.length, 1);
    const opcodes = frames[0].map(record => record.opcode);
    assert.ok(opcodes.includes(Opcode.ACQUIRE_SURFACE));
    assert.ok(opcodes.includes(Opcode.BEGIN_RENDER_PASS));
    assert.equal(opcodes.at(-1), Opcode.SUBMIT);

    const next = context.getCurrentTexture();
    assert.notEqual(next, texture);
    canvas.width = 25;
    assert.equal(context.getCurrentTexture().width, 25);
    context.unconfigure();
    assert.equal(context.getConfiguration(), null);
    assert.throws(() => next.createView(), /destroyed/);
    assert.throws(() => context.getCurrentTexture(), { name: 'InvalidStateError' });
    globalThis.__gpuFrameEnd();
    assert.ok(frames[1].some(record => record.opcode === Opcode.UNCONFIGURE_SURFACE));
    globalThis.__gpuFrameEnd();
    assert.equal(frames.length, 2);
  } finally {
    device.destroy();
    delete globalThis.submitGpuCommands;
  }
});

test('WebGPU releases unreachable resources after their queued commands can use them', async () => {
  setFlagsFromString('--expose-gc');
  const gc = runInNewContext('gc');
  const device = await (await createGPU({}).requestAdapter()).requestDevice();
  const records = [];
  globalThis.submitGpuCommands = bytes => records.push(...decodeCommands(bytes));
  const released = opcode => new Set(records.filter(record => record.opcode === opcode)
    .map(record => new DataView(record.payload.buffer).getUint32(0, true)));
  async function collectUntil(predicate) {
    for (let i = 0; i < 20 && !predicate(); i++) {
      await setImmediate();
      gc();
      await setImmediate();
      globalThis.__gpuFrameEnd();
    }
    assert.ok(predicate(), 'unreachable resources were not released');
  }
  function encode() {
    const module = device.createShaderModule({ code: '@compute @workgroup_size(1) fn main() {}' });
    const layout = device.createBindGroupLayout({ entries: [] });
    const group = device.createBindGroup({ layout, entries: [] });
    const pipelineLayout = device.createPipelineLayout({ bindGroupLayouts: [layout] });
    const pipeline = device.createComputePipeline({ layout: pipelineLayout, compute: { module, entryPoint: 'main' } });
    const encoder = device.createCommandEncoder();
    const pass = encoder.beginComputePass();
    pass.setPipeline(pipeline);
    pass.setBindGroup(0, group);
    pass.dispatchWorkgroups(1);
    pass.end();
    return encoder.finish();
  }
  try {
    const command = encode();
    globalThis.__gpuFrameEnd();
    const [shader] = released(Opcode.CREATE_SHADER);
    const [pipeline] = released(Opcode.CREATE_COMPUTE_PIPELINE);
    const [group] = released(Opcode.CREATE_BIND_GROUP);
    await collectUntil(() => released(Opcode.DESTROY_RESOURCE).has(shader));
    assert.ok(!released(Opcode.DESTROY_RESOURCE).has(pipeline));
    assert.ok(!released(Opcode.DESTROY_RESOURCE).has(group));
    device.queue.submit([command]);
    globalThis.__gpuFrameEnd();
    await collectUntil(() => [pipeline, group].every(handle => released(Opcode.DESTROY_RESOURCE).has(handle)));
    const submit = records.findIndex(record => record.opcode === Opcode.SUBMIT);
    for (const handle of [pipeline, group]) {
      const release = records.findIndex(record => record.opcode === Opcode.DESTROY_RESOURCE &&
        new DataView(record.payload.buffer).getUint32(0, true) === handle);
      assert.ok(release > submit);
    }
  } finally {
    device.destroy();
    delete globalThis.submitGpuCommands;
  }
});
