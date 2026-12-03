import WebGPU from '../../../node_modules/three/examples/jsm/capabilities/WebGPU.js';
import { Color, PerspectiveCamera, Scene, WebGPURenderer } from '../../../node_modules/three/build/three.webgpu.js';

const renderer = new WebGPURenderer();
await renderer.init();
if (!WebGPU.isAvailable() || !renderer.backend.isWebGPUBackend || renderer.backend.isNativeBackend) {
  throw new Error('three.js did not initialize its WebGPU backend');
}

const scene = new Scene();
scene.background = new Color(0x00ff00);
const camera = new PerspectiveCamera();
renderer.setSize(64, 32);

requestAnimationFrame(() => {
  renderer.render(scene, camera);
  requestAnimationFrame(() => {
    renderer.render(scene, camera);
    globalThis.webgpuRendered = true;
  });
});
