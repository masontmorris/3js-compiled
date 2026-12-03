import test from 'node:test';
import assert from 'node:assert/strict';
import { createHtmlLoader, resolveHtmlAssetUrl } from '../src/platform/html-entry.js';
import { Document } from '../src/platform/dom.js';
import { EventTarget } from '../src/platform/events.js';
import { createImageBitmap, setHost } from '../src/platform/images.js';

test('HTML asset URLs use the content root without rebasing absolute Windows paths', () => {
  for (const root of ['file:///game/', 'file:///C:/game/']) {
    const page = `${root}nested/index.html`;
    assert.equal(resolveHtmlAssetUrl('/assets/main.js', page, root), `${root}assets/main.js`);
    assert.equal(resolveHtmlAssetUrl('./hud.css', page, root), `${root}nested/hud.css`);
    assert.equal(resolveHtmlAssetUrl('', page, root), page);
    assert.throws(() => resolveHtmlAssetUrl('https://example.com/assets.css', page, root), TypeError);
  }

  const root = 'file:///C:/game/';
  const page = `${root}nested/index.html`;
  assert.equal(resolveHtmlAssetUrl('/C:/game/main.js', page, root), `${root}main.js`);
  assert.equal(resolveHtmlAssetUrl('file:///C:/game/main.js', page, root), `${root}main.js`);
  assert.equal(resolveHtmlAssetUrl('/D:/other/main.js', page, root), 'file:///D:/other/main.js');
});

test('HTML window load waits for eager markup images but not lazy images', { timeout: 1000 }, async () => {
  const window = new EventTarget();
  const document = new Document(window);
  const root = 'file:///game/';
  const page = `${root}index.html`;
  globalThis.location = { href: page };
  const eager = Promise.withResolvers();
  const lazy = Promise.withResolvers();
  setHost({
    contentRoot: root,
    readFile: async path => path === '/game/missing.png' ? null : new Uint8Array([path.endsWith('/eager.png') ? 1 : 2]),
    decode: bytes => bytes[0] === 1 ? eager.promise : lazy.promise,
  });
  const events = [];
  let bitmapWidth;
  document.addEventListener('DOMContentLoaded', () => events.push(document.readyState));
  window.addEventListener('load', () => {
    events.push(document.readyState);
    bitmapWidth = createImageBitmap(document.querySelector('#eager')).then(bitmap => bitmap.width, error => error.name);
  });
  const loadHtml = createHtmlLoader(document, root, () => [], () => {});
  const loaded = loadHtml('<img id="eager" src="/eager.png"><img loading="lazy" src="/lazy.png"><img src="/missing.png">', page);
  await new Promise(resolve => setImmediate(resolve));
  const beforeDecode = [...events];
  eager.resolve({ width: 2, height: 1, data: new Uint8Array(8) });
  await loaded;
  assert.equal(await bitmapWidth, 2);
  assert.deepEqual(beforeDecode, ['interactive']);
  assert.deepEqual(events, ['interactive', 'complete']);
});

test('HTML asset URLs rebase paths that begin with the content directory', () => {
  assert.equal(resolveHtmlAssetUrl('/app/main.js', 'file:///app/index.html', 'file:///app/'), 'file:///app/app/main.js');
});
