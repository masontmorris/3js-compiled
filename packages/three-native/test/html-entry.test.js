import test from 'node:test';
import assert from 'node:assert/strict';
import { resolveHtmlAssetUrl } from '../src/platform/html-entry.js';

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
