import { UnsignedByteType, WebGPUBackend } from 'three/webgpu';
import { acquireRecordingDevice, assertSurfaceFree, RecordingCanvasContext } from './platform/webgpu.js';

export { externalImageBytes, RecordingDevice } from './platform/webgpu.js';

export class NativeBackend extends WebGPUBackend {
  // `requested` holds the features and limits the game asks for. WebGPUBackend's own `capabilities` stays.
  constructor(parameters = {}, requested = {}) {
    assertSurfaceFree();
    super({ outputType: UnsignedByteType, ...parameters, context: new RecordingCanvasContext(parameters.canvas) });
    this.requested = requested;
    this.recordingDevice = null;
    this.isNativeBackend = true;
  }

  // The backend takes the host's surface when its renderer initializes, so a renderer disposed before
  // init() holds nothing. Renderer.dispose() awaits before it reaches backend.dispose(), and games
  // often create the next renderer without awaiting it, so calling dispose() releases the surface.
  async init(renderer) {
    // WebGPURenderer retries a failed init() on WebGL, which the host does not have, and rejects with
    // that error in place of this one.
    renderer._getFallback = null;
    // The host sets __gpuAdapterLimits and __gpuAdapterFeatures to its adapter's before the game loads. As three does
    // in a browser, a game that names no features asks for every feature the adapter has.
    const { features = globalThis.__gpuAdapterFeatures ?? [], limits } = this.requested;
    const device = acquireRecordingDevice({ features, limits: { ...this.parameters.requiredLimits, ...limits } });
    this.recordingDevice = this.parameters.device = device;
    const dispose = renderer.dispose;
    renderer.dispose = function () {
      device.destroy();
      return dispose.call(this);
    };
    await super.init(renderer);
  }

  takeFrame() {
    return this.recordingDevice.takeFrame();
  }

  // three does not destroy a device it did not create; this backend created its device.
  async dispose() {
    await super.dispose();
    this.recordingDevice.destroy();
  }

  async copyTextureToBuffer(texture, x, y, width, height, faceIndex = 0) {
    const gpuTexture = this.get(texture).texture;
    const TypedArray = this.textureUtils._getTypedArrayType(gpuTexture.format);
    const bytes = await this.recordingDevice.readTexture(gpuTexture, { mip: 0, x, y, layer: faceIndex, width, height });
    return new TypedArray(bytes);
  }

  async getArrayBufferAsync(attribute, target = null, offset = 0, count = -1) {
    if (target !== null && !(target instanceof ArrayBuffer)) throw new Error('ReadbackBuffer targets are not implemented');
    const buffer = this.get(this.getBufferAttribute(attribute)).buffer;
    const bytes = await this.recordingDevice.readBuffer(buffer, offset, count === -1 ? buffer.size - offset : count);
    if (target === null) return bytes;
    new Uint8Array(target).set(new Uint8Array(bytes));
    return target;
  }

  updateSampler(binding) {
    const { sampler: previous, samplerKey: key } = this.get(binding);
    const result = super.updateSampler(binding);
    if (previous && !this.textureUtils._samplerCache.has(key)) this.recordingDevice.releaseSampler(previous);
    return result;
  }

  destroySampler(binding) {
    const { sampler, samplerKey: key } = this.get(binding);
    super.destroySampler(binding);
    if (sampler && !this.textureUtils._samplerCache.has(key)) this.recordingDevice.releaseSampler(sampler);
  }

  updateBindings(bindGroup, bindings, cacheKey, version) {
    const data = this.get(bindGroup);
    const previous = new Set([data.group, ...Object.values(data.groups ?? {})]);
    super.updateBindings(bindGroup, bindings, cacheKey, version);
    const current = new Set([data.group, ...Object.values(data.groups ?? {})]);
    for (const group of previous) if (!current.has(group)) this.recordingDevice.releaseBindGroup(group);
  }

  deleteBindGroupData(bindGroup) {
    const data = this.get(bindGroup);
    const layout = data.layout;
    const groups = new Set([data.group, ...Object.values(data.groups ?? {})]);
    super.deleteBindGroupData(bindGroup);
    for (const group of groups) this.recordingDevice.releaseBindGroup(group);
    if (layout && layout.usedTimes === 0) this.recordingDevice.releaseBindGroupLayout(layout.layoutGPU);
  }

  destroyProgram(program) {
    const shader = this.get(program).module?.module;
    if (shader) this.recordingDevice.releaseShader(shader);
    super.destroyProgram(program);
  }

  destroyPipeline(pipeline) {
    const gpu = this.get(pipeline).pipeline;
    if (gpu) {
      this.recordingDevice.releasePipeline(gpu);
      this.recordingDevice.releasePipelineLayout(gpu.layout);
    }
    super.destroyPipeline(pipeline);
  }
}
