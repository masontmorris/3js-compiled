import test from 'node:test';
import assert from 'node:assert/strict';
import { setFlagsFromString } from 'node:v8';
import { runInNewContext } from 'node:vm';
import { Document, createStyleResolver, declarationBase, getComputedStyle, overlayRevision, overlayStyleResolver } from '../src/platform/dom.js';
import { FontFace, setCanvasHost } from '../src/platform/canvas2d.js';
import { layoutOverlay, overlayLayout, viewport } from '../src/platform/overlay-layout.js';
import { overlayScrollLayout } from '../src/platform/overlay-scroll.js';
import { createOverlayPainter, dirtyRects } from '../src/platform/overlay-paint.js';
import { Blob as ShimBlob, URL as ShimURL, setHost } from '../src/platform/images.js';
import { applyDocumentMarkup } from '../src/platform/dom-markup.js';
import { InputRouter, OVERLAY_HIT, addEventListener, dispatchEvent } from '../src/platform/events.js';

function page() {
  const window = { addEventListener, dispatchEvent, innerWidth: 200, innerHeight: 120 };
  const document = new Document(window);
  window.document = document;
  return { window, document };
}

test('overlay styles reuse text-only mutations and invalidate selector and cascade inputs', () => {
  const { window, document } = page();
  const sheet = document.createElement('style');
  const css = `
    div { color: navy; }
    .hot > .item { color: red; }
    [data-on] + .item { color: blue; }
    #special[data-emphasis] { color: orange; }
    .item:empty { color: teal; }
    .item:first-child { color: gold; }
    button:focus { color: lime; }
    option:checked { color: purple; }
    @media (min-width: 300px) { .item { font-size: 22px; } }
  `;
  sheet.textContent = css;
  document.head.append(sheet);
  const link = document.createElement('link');
  link.setAttribute('rel', 'stylesheet');
  document.head.append(link);
  document.body.innerHTML = '<section><div></div><div class="item">10</div><div class="item">11</div>'
    + '<button class="item">12</button><select><option>13</option><option>14</option></select></section>';
  const parent = document.querySelector('section');
  const [before, item, other, button, select] = parent.children;
  const check = () => {
    const resolve = overlayStyleResolver(document);
    const fresh = createStyleResolver(document);
    for (const el of document.querySelectorAll('*')) {
      assert.equal(resolve(el).cssText, getComputedStyle(el).cssText, el.outerHTML);
      assert.equal(getComputedStyle(el).cssText, fresh(el).cssText, el.outerHTML);
    }
    return resolve;
  };
  const first = check();
  item.textContent = '20';
  item.firstChild.data = '21';
  assert.equal(check(), first);
  item.textContent = '';
  assert.notEqual(check(), first);
  assert.equal(overlayStyleResolver(document)(item).color, 'teal');
  item.textContent = '22';
  assert.equal(check()(item).color, 'navy');
  const withText = check();
  item.replaceChild(document.createTextNode('23'), item.firstChild);
  assert.equal(check(), withText);
  item.id = 'special';
  item.setAttribute('data-emphasis', '');
  assert.equal(check()(item).color, 'orange');
  item.style.color = 'black';
  assert.equal(check()(item).color, 'black');
  item.removeAttribute('style');
  item.removeAttribute('data-emphasis');
  item.removeAttribute('id');
  sheet.firstChild.data = css + '.item { background-color: black; }';
  assert.equal(check()(item).backgroundColor, 'black');
  sheet.textContent = css;
  assert.equal(check()(item).backgroundColor, '');
  document.setLinkedStylesheet(link, '.item { background-color: white; }', 'https://example.test/');
  assert.equal(check()(item).backgroundColor, 'white');
  document.setLinkedStylesheet(link, null);
  assert.equal(check()(item).backgroundColor, '');
  window.innerWidth = 310;
  assert.equal(check()(item).fontSize, '22px');
  button.focus();
  assert.equal(check()(button).color, 'lime');
  button.blur();
  check();
  select.selectedIndex = 1;
  assert.equal(check()(select.options[1]).color, 'purple');
  const mutations = [
    () => parent.classList.toggle('hot'),
    () => before.toggleAttribute('data-on'),
    () => { parent.style.fontSize = parent.style.fontSize ? '' : '18px'; },
    () => parent.prepend(other),
    () => parent.append(other),
    () => item.classList.toggle('item'),
    () => { item.textContent = item.textContent ? '' : '23'; },
    () => sheet.isConnected ? sheet.remove() : document.head.append(sheet),
    () => { window.innerWidth = window.innerWidth === 310 ? 200 : 310; },
  ];
  let seed = 38;
  for (let i = 0; i < 72; i++) {
    seed = (Math.imul(1664525, seed) + 1013904223) >>> 0;
    mutations[seed % mutations.length]();
    check();
  }
});

const bounds = element => {
  const { x, y, width, height } = element.getBoundingClientRect();
  return [x, y, width, height];
};

test('reused styles and layout agree with a full rebuild after cascade and tree changes', () => {
  let glyphWidth = 6;
  setCanvasHost({ measure: request => ({ width: request.text.length * glyphWidth }), fontLoad: () => 1 });
  const { window, document } = page();
  document.head.innerHTML = '<style>.item { padding: var(--pad); width: 20vw } .active { color: red } article > .item:first-child { background-color: blue }</style>';
  document.body.innerHTML = '<main style="position: fixed; --pad: 1px"><section><article><div class="item">a</div><p>old</p></article></section></main>';
  const main = document.querySelector('main'), section = document.querySelector('section');
  const article = document.querySelector('article'), item = document.querySelector('.item');
  const check = () => {
    const freshStyle = createStyleResolver(document);
    const fresh = layoutOverlay(document, freshStyle);
    const actual = overlayLayout(document, true);
    const reusedStyle = overlayStyleResolver(document);
    for (const element of document.querySelectorAll('*')) {
      assert.equal(reusedStyle(element).cssText, freshStyle(element).cssText, element.outerHTML);
      const rect = box => box && [box.x, box.y, box.width, box.height];
      assert.deepEqual(rect(actual.boxes.get(element)), rect(fresh.boxes.get(element)), element.outerHTML);
    }
  };
  check();
  item.style.padding = '2px'; check();
  article.querySelector('p').textContent = 'new message'; check();
  item.style.padding = ''; main.style.setProperty('--pad', '3px'); check();
  assert.equal(getComputedStyle(item).paddingTop, '3px');
  section.style.setProperty('--pad', '4px'); check();
  assert.equal(getComputedStyle(item).paddingTop, '4px');
  article.style.setProperty('--pad', '5px'); check();
  assert.equal(getComputedStyle(item).paddingTop, '5px');
  document.querySelector('style').textContent += '.item { height: 17px }'; check();
  assert.equal(getComputedStyle(item).height, '17px');
  glyphWidth = 9;
  document.fonts.add(new FontFace('Test', new Uint8Array([0]))); check();
  window.innerWidth = 300; check();
  assert.equal(bounds(item)[2], 70);
  const added = document.createElement('div'); article.prepend(added); check();
  assert.equal(getComputedStyle(item).backgroundColor, '');
  added.remove(); check();
  assert.equal(getComputedStyle(item).backgroundColor, 'blue');
  item.classList.add('active'); check();
  assert.equal(getComputedStyle(item).color, 'red');
  const link = document.createElement('link');
  link.setAttribute('rel', 'stylesheet');
  document.head.append(link);
  document.setLinkedStylesheet(link, '.item { background-image: url("tile.png") }', 'https://one.test/');
  check();
  document.setLinkedStylesheet(link, '.item { background-image: url("tile.png") }', 'https://two.test/');
  check();
  assert.equal(declarationBase(overlayStyleResolver(document)(item), 'background-image'), 'https://two.test/');
});

test('overflow clips hit targets even when the scroll offset is zero', () => {
  const { document } = page();
  document.body.innerHTML = '<section style="width:50px;max-height:30px;overflow:auto">'
    + '<div style="height:20px"></div><button style="height:20px"></button></section>';
  const button = document.querySelector('button');
  assert.equal(document[OVERLAY_HIT](10, 25), button);
  assert.notEqual(document[OVERLAY_HIT](10, 35), button);
});

test('body overflow propagates to the viewport when root overflow is visible', () => {
  const { document } = page();
  document.body.style.cssText = 'position:relative;height:30px;overflow:hidden';
  document.body.innerHTML = '<div style="height:40px"></div><button style="height:20px"></button>';
  const button = document.querySelector('button');
  assert.equal(document[OVERLAY_HIT](10, 45), button);
  document.documentElement.style.overflow = 'hidden';
  assert.notEqual(document[OVERLAY_HIT](10, 45), button);
});

test('an absolute box escapes intervening scrollports outside its containing block', () => {
  const { document } = page();
  document.body.innerHTML = `<div style="position:fixed;width:100px;height:100px">
    <section style="width:50px;height:30px;overflow:auto">
      <div style="height:100px"></div>
      <div id="escape" style="position:absolute;left:10px;top:60px;width:20px;height:20px">
        <button style="height:20px"></button>
      </div>
    </section>
  </div>`;
  const port = document.querySelector('section');
  const escaping = document.getElementById('escape'), button = document.querySelector('button');
  assert.deepEqual(bounds(escaping), [10, 60, 20, 20]);
  port.scrollTop = 20;
  assert.equal(port.scrollTop, 20);
  assert.deepEqual(bounds(escaping), [10, 60, 20, 20]);
  assert.deepEqual(bounds(button), [10, 60, 20, 20]);
  assert.equal(document[OVERLAY_HIT](15, 65), button);
});

test('scrollIntoView aligns both axes through nested scrollports and updates hit rectangles', () => {
  const { document } = page();
  document.body.innerHTML = `
    <div id="outer" style="position:fixed;left:20px;top:10px;width:100px;height:80px;overflow:auto">
      <div id="inner" style="position:absolute;left:40px;top:60px;width:80px;height:60px;overflow:auto">
        <div style="width:240px;height:230px"></div>
        <div id="target" style="position:absolute;left:160px;top:120px;width:30px;height:20px"></div>
      </div>
      <div style="width:200px;height:180px"></div>
    </div>`;
  const outer = document.getElementById('outer'), inner = document.getElementById('inner');
  const target = document.getElementById('target');
  assert.equal(inner.scrollWidth, 240);
  assert.equal(inner.scrollHeight, 230);
  target.scrollIntoView({ block: 'center', inline: 'end' });
  assert.deepEqual([inner.scrollLeft, inner.scrollTop], [110, 100]);
  assert.deepEqual([outer.scrollLeft, outer.scrollTop], [20, 50]);
  assert.deepEqual(bounds(target), [90, 40, 30, 20]);
  assert.equal(document[OVERLAY_HIT](110, 45), target);
  target.scrollIntoView({ block: 'nearest' });
  assert.deepEqual([inner.scrollLeft, inner.scrollTop, outer.scrollLeft, outer.scrollTop], [110, 100, 20, 50]);
  inner.scrollLeft = 999;
  assert.equal(inner.scrollLeft, 160);
  inner.scrollLeft = 90;
  outer.scrollLeft = 40;
  assert.equal(document[OVERLAY_HIT](95, 45), target);
  assert.notEqual(document[OVERLAY_HIT](105, 45), target);
  assert.equal(document.scrollingElement.scrollTop, 0);
});

test('scrollIntoView handles the viewport, boolean defaults, fixed and unboxed elements', () => {
  const { document } = page();
  document.body.innerHTML = `
    <div style="position:relative;left:230px;top:200px;width:40px;height:20px" id="target"></div>
    <div style="position:relative;left:250px;top:400px;width:15px;height:10px"></div>
    <div style="position:fixed;left:3px;top:5px;width:10px;height:10px" id="fixed"></div>
    <div hidden id="hidden"></div>`;
  const target = document.getElementById('target'), root = document.scrollingElement;
  target.scrollIntoView(false);
  assert.deepEqual([root.scrollLeft, root.scrollTop], [70, 100]);
  assert.deepEqual(bounds(target), [160, 100, 40, 20]);
  target.scrollIntoView(true);
  assert.deepEqual([root.scrollLeft, root.scrollTop], [70, 200]);
  target.scrollIntoView();
  const fixed = document.getElementById('fixed');
  fixed.scrollIntoView();
  document.getElementById('hidden').scrollIntoView();
  document.createElement('div').scrollIntoView();
  assert.deepEqual([root.scrollLeft, root.scrollTop], [70, 200]);
  assert.deepEqual(bounds(fixed), [3, 5, 10, 10]);
  assert.throws(() => target.scrollIntoView({ block: 'middle' }), TypeError);
  assert.throws(() => target.scrollIntoView({ inline: null }), TypeError);
  assert.throws(() => target.scrollIntoView({ behavior: 'fast' }), TypeError);
});

test('smooth scrollIntoView progresses over animation frames', () => {
  const { document, window } = page();
  const pending = [];
  window.requestAnimationFrame = callback => pending.push(callback);
  document.body.innerHTML = '<div style="position:fixed;height:30px;width:30px;overflow:auto">'
    + '<div style="height:120px"></div><div id="target" style="height:30px"></div></div>';
  const target = document.getElementById('target');
  const port = target.parentElement;
  target.scrollIntoView({ behavior: 'smooth' });
  assert.equal(port.scrollTop, 0);
  pending.shift()(0);
  pending.shift()(125);
  assert.equal(port.scrollTop, 60);
  pending.shift()(250);
  assert.equal(port.scrollTop, 120);
  assert.equal(pending.length, 0);
});

test('scrollIntoView reaches ordinary children in a max-height scroll container', () => {
  const { document } = page();
  document.body.innerHTML = '<section style="width:50px;max-height:30px;overflow-y:auto">'
    + '<div style="height:100px"></div><button style="height:20px"></button></section>';
  const target = document.querySelector('button');
  target.scrollIntoView({ block: 'nearest', behavior: 'instant' });
  assert.equal(target.parentElement.scrollTop, 90);
  assert.deepEqual(bounds(target), [0, 10, 50, 20]);
});

test('overflow-x auto enables vertical scrolling in a max-height scroll container', () => {
  const { document } = page();
  document.body.innerHTML = '<section style="width:50px;max-height:30px;overflow-x:auto">'
    + '<div style="height:100px"></div><button style="height:20px"></button></section>';
  const target = document.querySelector('button'), port = target.parentElement;
  assert.equal(port.clientHeight, 30);
  target.scrollIntoView({ block: 'nearest' });
  assert.equal(port.scrollTop, 90);
  assert.deepEqual(bounds(target), [0, 10, 50, 20]);
});

test('detached scrolled panels can be collected while another scrollport remains', async () => {
  setFlagsFromString('--expose-gc');
  const gc = runInNewContext('gc');
  const { document } = page();
  document.body.innerHTML = '<section style="height:20px;overflow:auto"><div style="height:60px"></div></section>'.repeat(2);
  const detached = (() => {
    const panel = document.querySelector('section');
    panel.scrollTop = 10;
    assert.equal(panel.scrollTop, 10);
    panel.remove();
    return new WeakRef(panel);
  })();
  const remaining = document.querySelector('section');
  document[OVERLAY_HIT](5, 5);
  for (let i = 0; i < 5; i++) {
    await new Promise(resolve => setTimeout(resolve, 10));
    gc();
  }
  assert.equal(remaining.isConnected, true);
  assert.equal(detached.deref(), undefined, 'scroll state must not retain detached panels');
});

test('multiline CSS functions keep responsive dimensions and explicit grid columns', () => {
  const { document } = page();
  document.head.innerHTML = `<style>
    section { position: fixed; width: min(
      130px,
      50vw
    ); padding: calc(
      2px * 2
    ); }
    article { display: grid; grid-template-columns: repeat(
      2,
      minmax(0, 1fr)
    ); gap: 4px; }
    span { height: 12px; }
  </style>`;
  document.body.innerHTML = '<section><article><span id="left"></span><span id="right"></span></article></section>';
  const elements = ['section', '#left', '#right'];
  assert.deepEqual(elements.map(selector => bounds(document.querySelector(selector))), [
    [0, 0, 108, 20], [4, 4, 48, 12], [56, 4, 48, 12],
  ]);
});

test('document markup replaces the default root and preserves wrapper attributes and raw text', () => {
  const { document } = page();
  const oldBody = document.body;
  applyDocumentMarkup(document, `<!DOCTYPE html>
    <html lang=en><head data-mode="game">
      <title>Game &amp; HUD</title><style>.hud::before { content: "<test>"; }</style>
    <body id="game"><p class=hud>Score &lt; 10</p>
    <script type="module">const raw = "&amp;<div>";</script></body></html>`);
  assert.equal(oldBody.isConnected, false);
  assert.deepEqual(document.childNodes.map(node => node.localName), ['html']);
  assert.equal(document.documentElement.getAttribute('lang'), 'en');
  assert.equal(document.head.getAttribute('data-mode'), 'game');
  assert.equal(document.body.id, 'game');
  assert.equal(document.title, 'Game & HUD');
  assert.equal(document.head.querySelector('style').textContent, '.hud::before { content: "<test>"; }');
  assert.equal(document.body.querySelector('p').textContent, 'Score < 10');
  assert.equal(document.body.querySelector('script').textContent, 'const raw = "&amp;<div>";');
});

test('document markup supplies missing head and body wrappers, even for an empty page', () => {
  const { document } = page();
  applyDocumentMarkup(document, '<!doctype html><!-- ignored --><title>HUD</title><link rel="stylesheet" href="hud.css"><main>Play</main>');
  assert.equal(document.title, 'HUD');
  assert.deepEqual(document.head.children.map(node => node.localName), ['title', 'link']);
  assert.deepEqual(document.body.children.map(node => node.localName), ['main']);
  applyDocumentMarkup(document, '');
  assert.equal(document.title, '');
  assert.deepEqual(document.head.childNodes, []);
  assert.deepEqual(document.body.childNodes, []);
});

test('omitted end tags leave options, list items, paragraphs and table cells as siblings', () => {
  const { document } = page();
  applyDocumentMarkup(document, '<select><option>a<option>b<optgroup label=g><option>c</select>' +
    '<ul><li>one<ul><li>nested</ul><li>two</ul><p>before<div>after</div>' +
    '<dl><dt>term<dd>definition</dl><table><tr><td>a<th>b<tr><td>c</table>');
  const select = document.querySelector('select');
  assert.deepEqual([...select.options].map(option => option.text), ['a', 'b', 'c']);
  assert.equal(select.options[2].parentElement.label, 'g');
  assert.deepEqual(document.querySelectorAll('body > ul > li').map(item => item.textContent), ['onenested', 'two']);
  assert.equal(document.querySelector('p').textContent, 'before');
  assert.deepEqual(document.querySelectorAll('dl > *').map(item => item.localName), ['dt', 'dd']);
  assert.deepEqual(document.querySelectorAll('tr').map(row => row.children.length), [2, 1]);
});

test('template markup stays in detached content until inserted elsewhere', () => {
  const { document } = page();
  applyDocumentMarkup(document, '<body><template><button id=x>inert</button><style>#x { display: none; }</style></template>' +
    '<button id=x style="position: fixed; width: 30px; height: 20px">live</button>');
  const template = document.querySelector('template');
  const live = document.getElementById('x');
  assert.equal(live.textContent, 'live');
  assert.equal(bounds(live)[2], 30);
  assert.deepEqual(document.querySelectorAll('#x'), [live]);
  assert.equal(template.firstChild, null);
  assert.equal(template.content.isConnected, false);
  assert.equal(template.content.firstChild.textContent, 'inert');
  assert.equal(template.querySelector('#x'), null);
  assert.equal(template.content.querySelector('#x'), template.content.firstChild);
  assert.match(template.innerHTML, /^<button id="x">inert<\/button>/);
  assert.equal(template.cloneNode(true).innerHTML, template.innerHTML);
  assert.equal(template.cloneNode().innerHTML, '');
  template.innerHTML = '<span>&amp;</span>';
  assert.equal(template.content.firstChild.textContent, '&');
  assert.equal(template.innerHTML, '<span>&amp;</span>');
  document.body.append(template.content);
  assert.equal(document.querySelector('span').textContent, '&');
  assert.equal(template.innerHTML, '');
});

test('a stylesheet HUD measures identically to the same HUD styled inline', () => {
  const sheet = page().document;
  const inline = page().document;
  sheet.head.innerHTML = `<style>
    /* The ID rule wins even though it is first. */
    #hud { width: 240px; }
    section { position: fixed; left: 12px; top: 8px; width: 200px; }
    .hud { display: flex; align-items: flex-start; box-sizing: border-box; padding: 4px; gap: 6px; font: 20px/1.5 sans-serif; color: gold; }
    .hud > article { width: 32px; }
    .hud span { position: relative; left: 2px; }
  </style>`;
  sheet.body.innerHTML = '<section id="hud" class="hud"><article><span>Go</span></article><article>HUD</article></section>';
  inline.body.innerHTML = `<section id="hud" class="hud" style="width:240px;position:fixed;left:12px;top:8px;display:flex;align-items:flex-start;box-sizing:border-box;padding:4px;gap:6px;font:20px/1.5 sans-serif;color:gold"><article style="width:32px"><span style="position:relative;left:2px">Go</span></article><article style="width:32px">HUD</article></section>`;
  assert.deepEqual(sheet.body.querySelectorAll('*').map(bounds), inline.body.querySelectorAll('*').map(bounds));
  assert.deepEqual(bounds(sheet.querySelector('#hud')), [12, 8, 240, 38]);
  const text = sheet.querySelector('span');
  assert.deepEqual(bounds(text), [18, 12, 32, 30]);
  const computed = getComputedStyle(text);
  assert.deepEqual([computed.font, computed.fontSize, computed['font-size'], computed.getPropertyValue('color')], ['20px/1.5 sans-serif', '20px', '20px', 'gold']);
  assert.equal(computed.letterSpacing, '');
  assert.equal(text.style.color, '');
  assert.throws(() => { computed.color = 'red'; }, { name: 'NoModificationAllowedError' });
  assert.throws(() => computed.removeProperty('color'), { name: 'NoModificationAllowedError' });
  assert.throws(() => getComputedStyle(null), TypeError);
});

test('matching specificity, importance, shorthand order and sheet order decide the cascade', () => {
  const { document } = page();
  document.head.innerHTML = `<style>
    #missing, button { width: 1px; }
    .item { width: 2px; color: red; }
    button[data-kind="a + b,c"]:first-child { width: 3px; }
    :where(#item) { width: 4px; }
    :is(#missing, .item) { width: 5px; }
    #item { width: 6px; height: 20px !important; height: 1px; padding-left: 1px; }
    @import 'ignored.css';
    @media (min-width: 0px) { #item { color: purple !important; } }
    #item:unsupported { color: orange !important; }
  </style><style>#item { height: 24px !important; } .item { color: blue; }</style>`;
  document.body.innerHTML = '<button id="item" class="item" data-kind="a + b,c"></button>';
  const button = document.body.firstElementChild;
  const values = () => {
    const { width, height, paddingLeft, color } = getComputedStyle(button);
    return [width, height, paddingLeft, color];
  };
  assert.deepEqual(values(), ['6px', '24px', '1px', 'purple']);
  button.style.cssText = 'width: 10px; height: 30px; padding: 3px; color: green !important; color: red';
  assert.deepEqual(values(), ['10px', '24px', '3px', 'green']);
  button.style.setProperty('height', '32px', 'important');
  assert.deepEqual(values(), ['10px', '32px', '3px', 'green']);
  button.removeAttribute('style');
  document.head.lastElementChild.remove();
  button.id = 'other';
  assert.deepEqual(values(), ['5px', '', '', 'red']);
  button.className = '';
  assert.deepEqual(values(), ['3px', '', '', '']);
});

test('selector buckets preserve source order and recheck ancestors and siblings', () => {
  const { document } = page();
  document.head.innerHTML = `<style>
    .active button, button[data-variant] { color: red; }
    div > .target { color: blue; }
    .enabled + button { color: green; }
    #absent, [data-variant] { width: 20px; }
    button::unsupported { color: black !important; }
  </style>`;
  document.body.innerHTML = '<div class="active"><span></span><button class="target"></button></div>';
  const button = document.querySelector('button');
  const values = () => {
    const { color, width } = getComputedStyle(button);
    return [color, width];
  };
  assert.deepEqual(values(), ['blue', '']);
  button.previousElementSibling.className = 'enabled';
  assert.deepEqual(values(), ['green', '']);
  button.previousElementSibling.remove();
  button.className = '';
  assert.deepEqual(values(), ['red', '']);
  button.parentElement.className = '';
  assert.deepEqual(values(), ['', '']);
  button.setAttribute('data-variant', '');
  assert.deepEqual(values(), ['red', '20px']);
});

test('only connected stylesheet sources apply, and edits show up in the next style and layout pass', () => {
  const { document } = page();
  document.head.innerHTML = '<link rel="stylesheet" href="hud.css"><style></style>';
  document.body.innerHTML = '<main><canvas></canvas></main>';
  const [link, style] = document.head.children;
  const canvas = document.querySelector('canvas');
  assert.deepEqual(bounds(canvas), [0, 0, 200, 120]);
  document.setLinkedStylesheet(link, 'main { display: none; color: red }');
  assert.deepEqual(bounds(canvas), [0, 0, 0, 0]);
  assert.equal(getComputedStyle(canvas).color, 'red');
  style.textContent = 'main { display: block; color: navy }';
  assert.deepEqual(bounds(canvas), [0, 0, 200, 120]);
  assert.equal(getComputedStyle(canvas).color, 'navy');
  style.remove();
  link.setAttribute('href', 'other.css');
  assert.equal(getComputedStyle(canvas).color, '');
  document.setLinkedStylesheet(link, 'main { color: blue }');
  assert.equal(getComputedStyle(canvas).color, 'blue');
  link.remove();
  assert.equal(getComputedStyle(canvas).color, '');
});

test('stylesheet media follows viewport changes for computed style, layout and hit testing', () => {
  const { window, document } = page();
  const router = new InputRouter(window, document);
  document.head.innerHTML = `<style media="print">#hud { display: none !important; }</style>
    <link rel="stylesheet" href="hud.css" media="screen and (min-width: 100px)">
    <style>@media (min-width: 180px) {
      @media print { #hud { display: none; } }
      @media (max-height: 150px) { #hud { width: 80px; } }
    }</style>`;
  document.body.innerHTML = '<button id=hud></button>';
  const hud = document.getElementById('hud');
  const link = document.querySelector('link');
  document.setLinkedStylesheet(link, '#hud { position: fixed; width: 40px; height: 20px; }');
  assert.deepEqual(bounds(hud), [0, 0, 80, 20]);
  assert.equal(router.hit(5, 5), hud);
  window.innerWidth = 150;
  assert.deepEqual(bounds(hud), [0, 0, 40, 20]);
  assert.equal(getComputedStyle(hud).position, 'fixed');
  window.innerWidth = 90;
  assert.equal(getComputedStyle(hud).position, '');
  assert.equal(link.media, 'screen and (min-width: 100px)');
  link.media = '';
  assert.equal(link.getAttribute('media'), '');
  assert.deepEqual(bounds(hud), [0, 0, 40, 20]);
  const style = document.querySelector('style');
  assert.equal(style.media, 'print');
  style.media = 'all';
  assert.equal(style.getAttribute('media'), 'all');
  assert.deepEqual(bounds(hud), [0, 0, 0, 0]);
  assert.notEqual(router.hit(5, 5), hud);
});

test('innerHTML creates editable text and element nodes with inert script content', () => {
  const { document } = page();
  const menu = document.createElement('section');
  menu.innerHTML = 'Score &amp; <button class="primary" data-id="a>b">go &#x2192;</button><!-- note --><script>let x = "<div>";</script>';
  const button = menu.querySelector('button.primary');
  assert.equal(menu.firstChild.data, 'Score & ');
  assert.equal(button.getAttribute('data-id'), 'a>b');
  assert.equal(button.textContent, 'go →');
  assert.equal(menu.querySelector('script').textContent, 'let x = "<div>";');
  assert.equal(menu.querySelector('div'), null);
  button.classList.remove('primary');
  button.textContent = 'Play';
  menu.removeChild(menu.lastChild);
  assert.equal(menu.innerHTML, 'Score &amp; <button class="" data-id="a>b">Play</button>');
  menu.innerHTML = '';
  assert.equal(button.parentNode, null);
  assert.equal(menu.childNodes.length, 0);
});

test('fixed boxes use the viewport while absolute descendants use their positioned ancestor', () => {
  const { document, window } = page();
  document.body.innerHTML = `<section style="position:fixed;right:10px;top:12px;width:50%;height:40px;padding:4px;border:2px solid red;display:flex;align-items:center;gap:8px">
    <div style="width:18px;height:10px"></div><div style="width:20px;height:12px"></div>
    <div id="absolute" style="position:absolute;right:3px;bottom:5px;width:20px;height:10px"></div>
    <div id="fixed" style="position:fixed;left:4px;bottom:0;width:8px;height:6px"></div></section>`;
  const menu = document.body.firstElementChild;
  assert.deepEqual(bounds(menu), [78, 12, 112, 52]);
  assert.deepEqual(bounds(menu.children[0]), [84, 33, 18, 10]);
  assert.deepEqual(bounds(menu.children[1]), [110, 32, 20, 12]);
  assert.deepEqual(bounds(menu.children[2]), [165, 47, 20, 10]);
  assert.deepEqual(bounds(menu.children[3]), [4, 114, 8, 6]);
  window.innerWidth = 240;
  assert.deepEqual(bounds(menu), [98, 12, 132, 52]);
  menu.remove();
  assert.deepEqual(bounds(menu.children[0]), [0, 0, 0, 0]);
});

test('host pointer facts target the frontmost overlay box, bubble, and fall through to the canvas', () => {
  const { document, window } = page();
  document.body.innerHTML = `<canvas></canvas>
    <section style="position:fixed;inset:0;pointer-events:none">
      <button style="position:absolute;left:8px;top:8px;width:30px;height:30px;pointer-events:auto;z-index:1">front</button>
      <button style="position:absolute;left:8px;top:8px;width:30px;height:30px;pointer-events:auto">back</button>
    </section><canvas hidden></canvas>`;
  const [canvas, menu] = document.body.children;
  const [front, back] = menu.children;
  const router = new InputRouter(window, document);
  const seen = [];
  front.addEventListener('pointerdown', event => seen.push(['down', event.target.textContent, event.offsetX, event.isTrusted]));
  menu.addEventListener('click', event => seen.push(['bubble', event.target.textContent]));
  canvas.addEventListener('click', () => seen.push(['canvas']));
  const click = (clientX, clientY) => {
    for (const type of ['pointerdown', 'pointerup']) router.pointer({ type, clientX, clientY, button: 0 });
  };
  click(12, 12);
  front.style.display = 'none';
  click(12, 12);
  menu.removeChild(back);
  click(12, 12);
  assert.deepEqual(seen, [['down', 'front', 4, true], ['bubble', 'front'], ['bubble', 'back'], ['canvas']]);
});

test('reverse flex places the first child at the main-axis end and inherits font shorthand', () => {
  const { document } = page();
  document.body.innerHTML = `<section style="display:flex;flex-direction:column-reverse;align-items:flex-start;gap:2px;width:40px;height:50px;font:20px sans-serif">
    <div>Hi</div><div style="width:8px;height:12px"></div></section>`;
  const [first, second] = document.body.firstElementChild.children;
  assert.deepEqual(bounds(first), [0, 26, 24, 24]);
  assert.deepEqual(bounds(second), [0, 12, 8, 12]);
});

test('an unstyled game canvas inside a flex wrapper still fills the viewport and receives clicks', () => {
  const { document, window } = page();
  document.body.innerHTML = `<main style="display:flex;width:80px;height:60px"><canvas></canvas>
    <button style="width:20px;height:20px">HUD</button></main>`;
  const canvas = document.querySelector('canvas');
  const router = new InputRouter(window, document);
  const seen = [];
  canvas.addEventListener('click', () => seen.push('canvas'));
  document.querySelector('button').addEventListener('click', () => seen.push('button'));
  for (const [clientX, clientY] of [[150, 100], [5, 5]]) {
    for (const type of ['pointerdown', 'pointerup']) router.pointer({ type, clientX, clientY, button: 0 });
  }
  assert.deepEqual(seen, ['canvas', 'button']);
  assert.deepEqual(bounds(canvas), [0, 0, 200, 120]);
});

test('host clicks do not focus or activate disabled HUD buttons', () => {
  const { document, window } = page();
  document.body.innerHTML = `<button disabled style="position:fixed;left:20px;top:20px;width:60px;height:30px"><span>Play</span></button>`;
  const button = document.querySelector('button');
  const router = new InputRouter(window, document);
  const seen = [];
  button.addEventListener('click', event => seen.push(event.isTrusted));
  function click() {
    for (const type of ['pointerdown', 'pointerup']) router.pointer({ type, clientX: 22, clientY: 22, button: 0 });
  }
  click();
  assert.deepEqual(seen, []);
  assert.equal(document.activeElement, document.body);
  button.disabled = false;
  click();
  assert.deepEqual(seen, [true]);
  assert.equal(document.activeElement, button);
});

test('an absolute HUD control uses its non-flex relative wrapper as the containing block', () => {
  const { document } = page();
  document.body.innerHTML = `<section style="position:relative;left:40px;top:25px;width:80px;height:40px;padding:3px;border:2px solid black">
    <div><button style="position:absolute;right:5px;bottom:4px;width:20px;height:10px">Go</button></div>
    <span style="position:fixed;right:0;top:0;width:8px;height:8px"></span></section>`;
  assert.deepEqual(bounds(document.querySelector('button')), [103, 59, 20, 10]);
  assert.deepEqual(bounds(document.querySelector('section')), [40, 25, 90, 50]);
  assert.deepEqual(bounds(document.querySelector('span')), [192, 0, 8, 8]);
});

test('a flex row stretches auto-height items to its content height by default', () => {
  const { document } = page();
  document.body.innerHTML = `<section style="position:fixed;left:10px;top:20px;width:80px;height:40px;padding:4px;border:2px solid black;display:flex">
    <button style="width:20px;padding:2px;border:1px solid black"></button>
    <div style="width:12px;height:8px"></div>
    <div style="width:10px;align-self:flex-start"></div>
    <div style="width:18px;height:0"></div></section>`;
  const [button, fixedHeight, start, zeroHeight] = document.querySelector('section').children;
  assert.deepEqual(bounds(button), [16, 26, 26, 40]);
  assert.deepEqual(bounds(fixedHeight), [42, 26, 12, 8]);
  assert.deepEqual(bounds(start), [54, 26, 10, 0]);
  assert.deepEqual(bounds(zeroHeight), [64, 26, 18, 0]);
});

test('a game canvas stays viewport-sized with position relative and no CSS size', () => {
  const { document, window } = page();
  document.body.innerHTML = `<canvas style="position:relative"></canvas>
    <section style="position:relative;width:200px;height:120px;pointer-events:none">
      <button style="position:absolute;width:30px;height:30px;pointer-events:auto">HUD</button>
    </section>`;
  const router = new InputRouter(window, document);
  const [canvas, panel] = document.body.children;
  const seen = [];
  canvas.addEventListener('click', () => seen.push('canvas'));
  panel.addEventListener('click', event => seen.push(event.target.localName));
  for (const [clientX, clientY] of [[150, 100], [5, 5]]) {
    for (const type of ['pointerdown', 'pointerup']) router.pointer({ type, clientX, clientY, button: 0 });
  }
  assert.deepEqual(bounds(canvas), [0, 0, 200, 120]);
  assert.deepEqual(seen, ['canvas', 'button']);
});

test('a relative wrapper with auto z-index does not trap its fixed child below other overlays', () => {
  const { document, window } = page();
  document.body.innerHTML = `<section style="position:relative;width:100px;height:80px">
    <button id="high" style="position:fixed;left:0;top:0;width:20px;height:20px;z-index:5">High</button>
    </section><button id="low" style="position:fixed;left:0;top:0;width:20px;height:20px;z-index:1">Low</button>`;
  const router = new InputRouter(window, document);
  const seen = [];
  document.body.addEventListener('click', event => seen.push(event.target.id));
  function click() {
    for (const type of ['pointerdown', 'pointerup']) router.pointer({ type, clientX: 5, clientY: 5, button: 0 });
  }
  click();
  assert.deepEqual(seen, ['high']);
  document.querySelector('section').style.zIndex = '0';
  click();
  assert.deepEqual(seen, ['high', 'low']);
});

test('relative block siblings stack in flow without reserving their visual offsets', () => {
  const { document } = page();
  document.body.innerHTML = `<main>
    <section id="first" style="position:relative;top:7px;width:80px;height:20px"></section>
    <span id="fixed" style="position:fixed;top:2px;width:8px;height:8px"></span>
    <div><section id="second" style="position:relative;width:80px;height:30px"></section></div>
    <section id="third" style="position:relative;top:-4px;width:80px;height:20px"></section>
    </main>`;
  assert.deepEqual(bounds(document.getElementById('first')), [0, 7, 80, 20]);
  assert.deepEqual(bounds(document.getElementById('second')), [0, 20, 80, 30]);
  assert.deepEqual(bounds(document.getElementById('third')), [0, 46, 80, 20]);
  assert.deepEqual(bounds(document.getElementById('fixed')), [0, 2, 8, 8]);
});

test('inline style assignment and setProperty trim z-index before hit testing', () => {
  const { document, window } = page();
  document.body.innerHTML = `<button id="high" style="position:fixed;width:20px;height:20px"></button>
    <button id="low" style="position:fixed;width:20px;height:20px;z-index:1"></button>`;
  const high = document.getElementById('high');
  const router = new InputRouter(window, document);
  high.style.zIndex = ' 5 ';
  assert.equal(high.style.zIndex, '5');
  assert.equal(router.hit(5, 5), high);
  high.style.setProperty('z-index', '\t 6 ');
  assert.equal(high.style.getPropertyValue('z-index'), '6');
  assert.equal(router.hit(5, 5), high);
});

test('computed styles stay fresh for connected and detached elements across every kind of change', () => {
  const { window, document } = page();
  const sheet = document.createElement('style');
  const css = `
    .item { color: navy; }
    .hot .item { color: red; }
    .item[data-on] { color: blue; }
    button.item:focus { color: lime; }
    @media (min-width: 200px) { .item { font-size: 22px; } }
  `;
  sheet.textContent = css;
  document.head.append(sheet);
  document.body.innerHTML = '<section class="hot"><div id="connected" class="item"></div><button id="focus" class="item"></button></section>';
  const [connected, button] = document.body.firstElementChild.children;
  const detached = document.createElement('div');
  const subtree = document.createElement('div');
  const child = document.createElement('span');
  subtree.append(child);
  // Reading first leaves a cached style behind, which each later read must replace or reuse correctly.
  const color = element => { getComputedStyle(element); return getComputedStyle(element).color; };
  const size = element => { getComputedStyle(element); return getComputedStyle(element).fontSize; };

  assert.equal(color(connected), 'red');
  assert.equal(color(detached), '');
  assert.equal(color(child), '');
  document.body.firstElementChild.className = '';
  assert.equal(color(connected), 'navy');
  document.body.firstElementChild.className = 'hot';
  assert.equal(color(connected), 'red');
  connected.style.color = 'green';
  assert.equal(color(connected), 'green');
  connected.style.setProperty('color', 'blue', 'important');
  assert.equal(color(connected), 'blue');
  connected.style.removeProperty('color');
  assert.equal(color(connected), 'red');
  connected.style.cssText = 'color: black; padding: 2px';
  assert.equal(color(connected), 'black');
  assert.deepEqual([getComputedStyle(connected).paddingTop, connected.style.padding], ['2px', '2px']);
  connected.removeAttribute('style');
  assert.equal(color(connected), 'red');
  connected.toggleAttribute('data-on');
  assert.equal(color(connected), 'blue');
  connected.removeAttribute('data-on');
  assert.equal(color(connected), 'red');
  assert.equal(size(connected), '22px');
  window.innerWidth = 150;
  assert.equal(size(connected), '');
  window.innerWidth = 250;
  assert.equal(size(connected), '22px');
  button.focus();
  assert.equal(color(button), 'lime');
  assert.equal(color(connected), 'red');
  button.blur();
  assert.equal(color(button), 'red');
  sheet.textContent += '.item { background-color: black; }';
  assert.equal(getComputedStyle(connected).backgroundColor, 'black');
  sheet.textContent = css;
  assert.equal(getComputedStyle(connected).backgroundColor, '');

  detached.style.color = 'purple';
  assert.equal(color(detached), 'purple');
  detached.style.color = 'pink';
  assert.equal(color(detached), 'pink');
  detached.style.setProperty('color', 'orange', 'important');
  assert.equal(color(detached), 'orange');
  detached.style.removeProperty('color');
  assert.equal(color(detached), '');
  subtree.style.color = 'olive';
  assert.equal(color(child), 'olive');
  subtree.style.color = 'gray';
  assert.equal(color(child), 'gray');
  subtree.style.removeProperty('color');
  assert.equal(color(child), '');
  // A detached element matches no rule until it joins the document.
  detached.className = 'item';
  assert.equal(color(detached), '');
  document.body.firstElementChild.append(detached, subtree);
  assert.equal(color(child), '');
  assert.equal(color(detached), 'red');
  detached.setAttribute('data-on', '');
  assert.equal(color(detached), 'blue');
});

test('getComputedStyle returns a new object per call over the same resolved values', () => {
  const { document } = page();
  document.body.innerHTML = '<div id="item" style="color: navy"></div>';
  const element = document.getElementById('item');
  const first = getComputedStyle(element);
  const second = getComputedStyle(element);
  assert.notEqual(first, second);
  first.addedByCaller = 'first';
  assert.equal(second.addedByCaller, undefined);
  assert.equal(first.color, 'navy');
  assert.equal(second.color, 'navy');
  assert.equal(overlayStyleResolver(document)(element).color, 'navy');
});

test("a held computed style reads the element's current values", () => {
  const { document } = page();
  document.body.innerHTML = '<div id="item" style="color: navy"></div>';
  const element = document.getElementById('item');
  const style = getComputedStyle(element);
  assert.equal(style.color, 'navy');
  element.style.color = 'red';
  assert.equal(style.color, 'red');
  assert.equal(style.getPropertyValue('color'), 'red');
  assert.equal(style.cssText, getComputedStyle(element).cssText);
});

test("a change through a computed style's own symbols does not reach the next call", () => {
  const { document } = page();
  document.body.innerHTML = '<div id="item" style="color: navy"></div>';
  const element = document.getElementById('item');
  const style = getComputedStyle(element);
  let storages = 0;
  for (const symbol of Object.getOwnPropertySymbols(style)) {
    const storage = style[symbol];
    if (storage && typeof storage.set === 'function') {
      storages++;
      assert.throws(() => storage.set('color', { value: 'POISONED', priority: '' }));
      assert.throws(() => storage.delete('color'));
      assert.throws(() => storage.clear());
    }
  }
  assert.equal(storages, 1);
  assert.equal(getComputedStyle(element).color, 'navy');
  assert.equal(style.color, 'navy');
});

// A fixed panel with a label, a button and a tall scrollable row, over a host that counts text measurements.
function hud() {
  let measures = 0;
  setCanvasHost({
    measure: request => { measures++; return { width: request.text.length * 6 }; },
    text() {},
    fillRect() {},
    drawImage() {},
    unpremultiply: (from, to) => to.set(from),
    fontLoad: () => 1,
  });
  const { window, document } = page();
  document.head.innerHTML = `<style>
    #panel { position: fixed; left: 10px; top: 20px; width: 200px; height: 60px; padding: 4px; overflow: auto; }
    #panel > .row { height: 30px; }
    #tall { height: 90px; width: 50vw; }
    button { position: absolute; left: 20px; top: 5px; width: 30px; height: 10px; }
    button:focus { width: 40px !important; }
    button.wide { width: 90px; }
    @media (min-width: 200px) { button { height: 14px; } }
    #label { position: absolute; left: 0; top: 0; }
  </style>`;
  document.body.innerHTML = `<div id="panel"><div class="row"><span id="label">Speed</span><button id="target"></button></div>
    <div id="tall"></div></div>`;
  const paint = createOverlayPainter(document, () => {});
  const elements = [...document.querySelectorAll('body *')];
  const rect = box => box && [box.x, box.y, box.width, box.height];
  // Each read answers as a layout built with no cache does.
  const check = () => {
    const styleFor = createStyleResolver(document);
    const fresh = layoutOverlay(document, styleFor);
    const ports = fresh.scrollports ?? overlayScrollLayout(document, viewport(document), fresh.paintOrder, styleFor);
    const layout = overlayLayout(document, true);
    for (const element of elements) {
      assert.deepEqual(rect(layout.boxes.get(element)), rect(fresh.boxes.get(element)), element.outerHTML);
      assert.deepEqual(layout.scrollports.get(element)?.position, ports.get(element)?.position, element.id);
      assert.deepEqual(layout.scrollports.get(element)?.max, ports.get(element)?.max, element.id);
    }
    return measures;
  };
  const byId = id => document.getElementById(id);
  return { window, document, paint, check, measures: () => measures,
    panel: byId('panel'), label: byId('label'), target: byId('target'), tall: byId('tall') };
}

test('rectangle, size, scroll and hit reads share one layout, and the overlay paints that same layout', () => {
  const { window, document, paint, check, measures, panel, label, target, tall } = hud();
  document.body.append(document.createElement('canvas'));
  const canvas = document.querySelector('canvas');
  const reads = () => [bounds(panel), bounds(label), bounds(target), bounds(tall), bounds(canvas),
    panel.clientWidth, panel.scrollHeight, panel.scrollTop, label.offsetWidth, document[OVERLAY_HIT](11, 21)];
  const first = reads();
  assert.deepEqual(first, [[10, 20, 208, 68], [10, 20, 30, 19.2], [30, 25, 30, 14], [14, 54, 100, 90],
    [0, 0, 200, 120], 208, 124, 0, 30, label]);
  const before = measures();
  for (let i = 0; i < 3; i++) assert.deepEqual(reads(), first);
  paint();
  assert.deepEqual(reads(), first);
  // The document's one text measures once, and nothing measures again until something changes.
  assert.equal(measures(), before);
  panel.scrollTop = 30;
  let measured = check();
  assert.equal(panel.scrollTop, 30);
  assert.deepEqual(bounds(label), [10, -10, 30, 19.2]);
  label.textContent = 'Speedometer';
  check();
  assert.deepEqual(bounds(label), [10, -10, 66, 19.2]);
  assert.equal(measures(), measured + 1);
  target.focus();
  check();
  assert.deepEqual(bounds(target), [30, -5, 40, 14]);
  target.blur();
  target.classList.toggle('wide');
  check();
  assert.deepEqual(bounds(target), [30, -5, 90, 14]);
  window.innerWidth = 150;
  check();
  assert.deepEqual([bounds(tall), bounds(target)], [[14, 24, 75, 90], [30, -5, 90, 10]]);
  window.innerWidth = 200;
  document.querySelector('style').textContent += '#panel { width: 120px; }';
  check();
  assert.deepEqual(bounds(panel), [10, 20, 128, 68]);
  document.querySelector('style').remove();
  check();
  assert.deepEqual(bounds(panel), [0, 0, 0, 0]);
});

test('a layout refreshes when the fonts or an image it measures change', async () => {
  const { document, label, panel, measures } = hud();
  const measured = measures();
  assert.deepEqual(bounds(label), [10, 20, 30, 19.2]);
  document.fonts.add(new FontFace('Label', new Uint8Array(4)));
  assert.deepEqual(bounds(label), [10, 20, 30, 19.2]);
  assert.ok(measures() > measured);
  document.fonts.delete([...document.fonts][0]);
  assert.deepEqual(bounds(label), [10, 20, 30, 19.2]);

  setHost({ readFile: async () => null, decode: async () => ({ width: 20, height: 10, data: new Uint8Array(800) }) });
  globalThis.location = { href: 'file:///C:/game/index.js', origin: 'null' };
  const image = document.createElement('img');
  panel.append(image);
  assert.deepEqual(bounds(image), [14, 144, 0, 0]);
  const loaded = new Promise(resolve => image.addEventListener('load', resolve));
  image.src = ShimURL.createObjectURL(new ShimBlob([new Uint8Array([1])]));
  await loaded;
  assert.deepEqual(bounds(image), [14, 144, 20, 10]);
});

test('percentage padding and gaps follow the box they resolve against', () => {
  const { document } = page();
  document.body.innerHTML = `<div id="outer" style="position:fixed;width:200px">
    <div id="inner" style="position:relative;padding:10%;display:flex;gap:10%">
      <span id="a" style="width:10px;height:10px"></span><span id="b" style="width:10px;height:10px"></span>
    </div></div>`;
  const [outer, inner, a, b] = document.querySelectorAll('body *');
  // A percentage padding and a flex gap are of the width the box is laid out in, here the fixed panel's.
  const state = () => [bounds(inner)[2], bounds(a)[0], bounds(a)[1], bounds(b)[0] - bounds(a)[0] - bounds(a)[2]];
  assert.deepEqual([state(), bounds(inner)[3]], [[200, 20, 20, 20], 50]);
  outer.style.width = '100px';
  assert.deepEqual(state(), [100, 10, 10, 10]);
  inner.style.padding = '4px';
  assert.deepEqual(state(), [100, 4, 4, 10]);
  inner.style.gap = 'calc(50% * 2)';
  assert.deepEqual(state(), [100, 4, 4, 100]);
  inner.style.gap = '2px 3%';
  assert.deepEqual(state(), [100, 4, 4, 3]);
  inner.style.columnGap = '1px';
  assert.deepEqual(state(), [100, 4, 4, 1]);
  inner.style.padding = '';
  assert.deepEqual(bounds(a), [0, 0, 10, 10]);
});

// A canvas host that rasterizes with whole-pixel coverage: a pixel takes a draw when its center lies
// inside the geometry and every clip. Its glyphs paint outside their line box. It shows stale pixels,
// missed repaints and pixels blended twice.
function rasterHost() {
  const draws = { count: 0 };
  const em = font => Number(/(\d+(?:\.\d+)?)px/.exec(font)?.[1] ?? 16);
  // The ink of `text` around its anchor point on that baseline: left, top, right, bottom.
  const ink = (text, font, baseline) => {
    const size = em(font), color = /[^\x00-\x7f]/.test(text) ? size : 0;
    const descent = /[gjpqy]/.test(text) ? size * 0.45 : size * 0.1;
    const top = baseline === 'middle' ? size * 0.9 + color : size * 1.2 + color;
    return [-size * 0.1 - color, -top, text.length * size * 0.5 + (/italic/.test(font) ? size * 0.25 : 0), descent + color];
  };
  const boxOf = ([a, , , d, e, f], [x, y, width, height]) => [a * x + e, d * y + f, a * (x + width) + e, d * (y + height) + f];
  // The rectangle a draw's rectilinear clips leave open, or null for none.
  const open = draw => {
    let open = null;
    for (const { path } of draw.style.clips) {
      const points = path.filter(command => command.length === 3).map(([, x, y]) => [x, y]);
      const [xs, ys] = [points.map(p => p[0]), points.map(p => p[1])];
      const box = [Math.min(...xs), Math.min(...ys), Math.max(...xs), Math.max(...ys)];
      open = open ? [Math.max(open[0], box[0]), Math.max(open[1], box[1]), Math.min(open[2], box[2]), Math.min(open[3], box[3])] : box;
    }
    return open;
  };
  const inside = (x, y, box) => x + 0.5 >= box[0] && x + 0.5 < box[2] && y + 0.5 >= box[1] && y + 0.5 < box[3];
  const blend = (pixels, width, height, box, clip, color, coverage = () => 255) => {
    draws.count++;
    for (let y = Math.max(0, Math.floor(box[1])); y < Math.min(height, Math.ceil(box[3])); y++) {
      for (let x = Math.max(0, Math.floor(box[0])); x < Math.min(width, Math.ceil(box[2])); x++) {
        if (!inside(x, y, box) || (clip && !inside(x, y, clip))) continue;
        const cover = coverage(x, y), at = (y * width + x) * 4;
        for (let c = 0; c < 4; c++) {
          const source = Math.round(color[c] * cover / 255);
          pixels[at + c] = Math.min(255, source + Math.round(pixels[at + c] * (1 - color[3] * cover / 255 / 255)));
        }
      }
    }
  };
  // A straight-alpha color and the global alpha, as premultiplied bytes.
  const colorOf = draw => draw.style.paint.rgba.map(value => Math.round(value * 255 * draw.style.paint.rgba[3] * draw.style.alpha));
  return {
    draws,
    fontLoad: () => 1,
    unpremultiply: (from, to) => to.set(from),
    measure: request => {
      const [left, top, right, bottom] = ink(request.text, request.font, request.baseline);
      return {
        width: request.text.length * em(request.font) * 0.5, actualBoundingBoxLeft: -left, actualBoundingBoxRight: right,
        actualBoundingBoxAscent: -top, actualBoundingBoxDescent: bottom, fontBoundingBoxAscent: em(request.font), fontBoundingBoxDescent: em(request.font) * 0.3,
      };
    },
    fillRect: (pixels, width, height, draw) => blend(pixels, width, height, boxOf(draw.style.transform, draw.rect), open(draw), colorOf(draw)),
    clearRect() {},
    drawImage: (pixels, width, height, image, draw) => blend(pixels, width, height, boxOf(draw.style.transform, draw.dest), open(draw), [...image.slice(0, 4)]),
    text: (pixels, width, height, draw) => {
      const [left, top, right, bottom] = ink(draw.text, draw.font, draw.baseline);
      const box = boxOf(draw.style.transform, [draw.x + left, draw.y + top, right - left, bottom - top]);
      blend(pixels, width, height, box, open(draw), colorOf(draw),
        (x, y) => ((x * 7 + y * 13) % 5 ? 255 : 0) * ((x + y) % 3 ? 1 : 0.5));
    },
  };
}

// A HUD like a racing game's on a 640 by 360 viewport. `paint` repaints only what changed and `check`
// paints the same change with a painter that starts from a cleared canvas, and requires equal pixels.
function patchedHud() {
  const host = rasterHost();
  setCanvasHost(host);
  const { window, document } = page();
  Object.assign(window, { innerWidth: 640, innerHeight: 360, devicePixelRatio: 1 });
  document.body.innerHTML = `<div id="panel" style="position:fixed;left:4px;top:4px;width:150px;height:44px;background:rgba(32,64,96,.6);
      border:3px solid rgba(255,0,0,.5)"></div>
    <div id="timer" style="position:fixed;left:170px;bottom:6px;width:120px;height:30px;font:36px serif;color:white">00:14.832</div>
    <div id="speed" style="position:fixed;right:4px;bottom:4px;width:60px;height:30px;font:italic 20px serif;color:#0f0">128</div>
    <div id="records" style="position:fixed;left:8px;top:52px;width:80px;font:16px serif;color:yellow">Lap 3</div>
    <div id="port" style="position:fixed;left:100.5px;top:50.25px;width:60px;height:30px;overflow:auto;background:rgba(0,255,255,.3)">
      <div id="row" style="height:24px;font:18px serif;color:#fff">gjpqy</div><div style="height:40px;background:blue"></div></div>
    <div id="wide" style="position:fixed;left:200px;top:60px;width:30px;height:12px;font:14px serif;color:white">A long name overflows</div>
    <div id="ghost" style="display:none;font:20px serif;color:red">hidden</div>`;
  const canvases = [], createElement = document.createElement.bind(document);
  document.createElement = tag => {
    const element = createElement(tag);
    if (tag === 'canvas') canvases.push(element);
    return element;
  };
  const frames = [];
  let clears = 0;
  const paint = createOverlayPainter(document,
    (width, height, pixels) => frames.push({ full: true, width, height }),
    () => { clears++; },
    (width, height, rects) => frames.push({ rects: rects.reduce((list, value, i) => { (list[i >> 2] ??= []).push(value); return list; }, []), width, height }));
  paint();
  const hud = Object.fromEntries(['panel', 'timer', 'speed', 'records', 'port', 'row', 'wide', 'ghost'].map(id => [id, document.getElementById(id)]));
  return {
    ...hud, window, document, frames, paint, host, canvases, clears: () => clears,
    check(change) {
      frames.length = 0;
      host.draws.count = 0;
      change(hud);
      paint();
      const draws = host.draws.count;
      let full;
      createOverlayPainter(document, (width, height, pixels) => { full = pixels.slice(); })();
      const patched = canvases[0].getContext('2d').premultipliedPixels().data;
      const differing = [];
      for (let at = 0; at < patched.length; at += 4) {
        const [a, b] = [patched.subarray(at, at + 4), full.subarray(at, at + 4)];
        if (!a.every((value, i) => value === b[i])) differing.push(`${at / 4 % 640},${Math.floor(at / 4 / 640)}: ${a} vs ${b}`);
      }
      assert.equal(differing.length, 0, `${differing.length} pixels differ from a full repaint after ${change}: ${differing.slice(0, 6).join('; ')}`);
      return Object.assign(frames, { draws });
    },
  };
}

test('a color edit preserves an angled oblique label font', () => {
  const hud = patchedHud();
  hud.document.body.innerHTML = '<div style="position:fixed;width:50px;height:30px;top:10px;font:12px serif">A</div>'
    + '<div id="label" style="position:fixed;width:50px;height:30px;top:70px;font-size:20px;font-style:oblique 12deg;color:red">B</div>'
    + '<div id="last" style="position:fixed;width:50px;height:30px;top:140px;font:40px serif">C</div>';
  hud.paint();
  hud.document.getElementById('last').style.color = 'green';
  hud.paint();
  const label = hud.document.getElementById('label');
  const sizes = [], text = hud.host.text;
  hud.host.text = (...args) => { if (args[3].text === 'B') sizes.push(args[3].font.size); text(...args); };
  const frames = hud.check(() => { label.style.color = 'blue'; });
  assert.equal(frames[0].full, undefined);
  assert.deepEqual(sizes, [20, 20]);
});

test('an overlay repaints only the dirty rectangles and matches a full repaint', () => {
  const hud = patchedHud();
  const { panel, timer, speed, records, port, row, wide, ghost, document } = hud;
  assert.deepEqual(hud.frames.map(frame => frame.full), [true]);
  // A ticking timer patches a rectangle far smaller than the canvas, and draws only its own pixels.
  for (const text of ['00:14.849', '00:14.999', '0:00.000', '9:59.999']) {
    const frames = hud.check(() => { timer.textContent = text; });
    assert.equal(frames.length, 1);
    const area = frames[0].rects.reduce((sum, [, , w, h]) => sum + w * h, 0);
    assert.ok(area < 640 * 360 * 0.05, `a timer patch covers ${area} pixels`);
    assert.equal(frames.draws, 1, 'a timer change redrew pixels another item owns');
  }
  // Two far-apart elements that change together stay two rectangles, not their bounding box.
  let frames = hud.check(() => { timer.textContent = '1:23.456'; speed.textContent = '99'; });
  assert.equal(frames[0].rects.length, 2);
  assert.ok(frames[0].rects.every(([x, , w]) => x + w < 340 || x > 300), 'a rectangle spans the gap between them');
  // A change inside a hidden node repaints nothing and submits nothing.
  frames = hud.check(() => { ghost.textContent = 'changed while hidden'; });
  assert.equal(frames.length, 0);
  assert.equal(frames.draws, 0);
  // A translucent panel that moves over text blends once in the pixels it leaves and in those it enters.
  hud.check(() => { panel.style.left = '30px'; panel.style.top = '40px'; });
  hud.check(() => { panel.style.background = 'rgba(255,0,0,.4)'; panel.style.borderWidth = '6px'; });
  hud.check(() => { records.style.zIndex = '3'; records.textContent = 'Lap 4/12 best 0:31.207'; });
  hud.check(() => { speed.style.opacity = '0'; });
  hud.check(() => { speed.style.opacity = ''; speed.remove(); });
  hud.check(() => { document.body.append(speed); speed.style.zIndex = '7'; });
  hud.check(() => { wide.textContent = 'g'; wide.style.width = '70px'; });
  hud.check(() => { row.textContent = 'flat'; row.style.color = 'rgba(0,0,0,.5)'; });
  // A scrollport's content repaints inside its clip, and past it once the clip goes.
  hud.check(() => { port.scrollTop = 20; });
  hud.check(() => { port.scrollTop = 0; port.style.overflow = 'visible'; });
  hud.check(() => { port.style.overflow = 'auto'; });
  // Elements that appear and disappear.
  hud.check(() => { timer.style.display = 'none'; });
  hud.check(() => { timer.style.display = ''; });
  hud.check(() => {
    const badge = document.createElement('div');
    badge.style.cssText = 'position:fixed;left:300px;top:300px;width:20px;height:20px;background:lime';
    document.body.append(badge);
  });
  hud.check(() => { document.body.lastElementChild.remove(); });
  // A wider or pixel ratio change repaints in full.
  frames = hud.check(() => { hud.window.innerWidth = 641; });
  assert.deepEqual(frames.map(frame => frame.full), [true]);
  frames = hud.check(() => { hud.window.devicePixelRatio = 2; });
  assert.deepEqual(frames.map(frame => frame.full), [true]);
  assert.equal(frames[0].width, 1282);
  // Change covering past two fifths of the surface repaints in full, instead of as many patches.
  frames = hud.check(() => {
    const backdrop = document.createElement('div');
    backdrop.style.cssText = 'position:fixed;left:0;top:0;width:500px;height:260px;background:rgba(0,0,0,.2)';
    document.body.append(backdrop);
  });
  assert.deepEqual(frames.map(frame => frame.full), [true]);
  // Removing the last element in paint order must still clear its pixels.
  frames = hud.check(() => { document.body.lastElementChild.remove(); });
  assert.deepEqual(frames.map(frame => frame.full), [true]);
  // A change past the patch path keeps its record, so the next change is a patch.
  frames = hud.check(() => { timer.textContent = '3:00.000'; });
  assert.equal(frames[0]?.full, undefined, 'a timer change after an oversized change must be a patch');
  // A resize repaints in full without that record, so the next change repaints in full too. That full
  // repaint keeps one, and the change after it is a patch again.
  frames = hud.check(() => { hud.window.devicePixelRatio = 3; });
  assert.deepEqual(frames.map(frame => frame.full), [true]);
  frames = hud.check(() => { timer.style.left = '171px'; });
  assert.deepEqual(frames.map(frame => frame.full), [true]);
  frames = hud.check(() => { timer.textContent = '3:00.001'; });
  assert.equal(frames.length, 1);
  assert.equal(frames[0].full, undefined, 'a timer change after two full repaints must be a patch');
  assert.equal(frames.draws, 1);
  // Removing everything clears the overlay.
  for (const element of document.body.children) element.remove();
  hud.paint();
  assert.equal(hud.clears(), 1);
});

test('an element that animates over static content patches a small rectangle each frame and matches a full repaint', async () => {
  const hud = patchedHud();
  const { panel, timer, document } = hud;
  document.head.innerHTML = `<style>@keyframes drift { to { left: 200px; top: 60px } }
    #panel { animation: drift 2s linear infinite; transition: background-color 40ms, left 40ms }</style>`;
  // The panel declares a running animation and a transition. Its declaration moves no pixel, so a change
  // elsewhere is a patch.
  let frames = hud.check(() => { timer.textContent = '00:14.849'; });
  assert.equal(frames.length, 1);
  assert.equal(frames[0].full, undefined, 'a timer change must be a patch while the panel declares an animation');
  // The panel then moves across the records text, as a game moves a panel, for 120 frames. Real time
  // passes past the end of the declared 40 ms transition between frames.
  for (let frame = 1; frame <= 120; frame++) {
    frames = hud.check(() => {
      panel.style.left = `${4 + frame * 1.2}px`;
      panel.style.top = `${4 + frame * 0.5}px`;
      panel.style.background = `rgba(${frame * 2},64,96,.6)`;
    });
    assert.equal(frames.length, 1, `frame ${frame} submitted ${frames.length} frames`);
    assert.equal(frames[0].full, undefined, `frame ${frame} repainted in full`);
    assert.equal(frames[0].rects.length, 1, `frame ${frame} patched ${frames[0].rects.length} rectangles`);
    const area = frames[0].rects.reduce((sum, [, , width, height]) => sum + width * height, 0);
    assert.ok(area < 640 * 360 * 0.05, `frame ${frame} patched ${area} pixels`);
    if (frame % 10 === 0) await new Promise(resolve => setTimeout(resolve, 15));
  }
});

test('declared animations on every element keep the patch path, and a change on every element repaints in full', () => {
  const hud = patchedHud();
  const { document, timer } = hud;
  // No element declares an animation, so a timer change is a patch.
  let frames = hud.check(() => { timer.textContent = '00:14.849'; });
  assert.equal(frames[0].full, undefined);
  // Every element now declares a running animation and a transition. The host runs neither, so the timer
  // change is still a patch.
  document.head.innerHTML = `<style>@keyframes blink { 50% { opacity: 0 } }
    body * { animation: blink 1s steps(2, end) infinite; transition: opacity 300ms, background-color 300ms }</style>`;
  frames = hud.check(() => { timer.textContent = '00:14.999'; });
  assert.equal(frames.length, 1);
  assert.equal(frames[0].full, undefined, 'declared animations alone must not repaint the overlay in full');
  // Four cells cover the whole viewport and all change on every frame, so each frame repaints in full.
  document.body.innerHTML = Array.from({ length: 4 }, (_, cell) => `<div class="cell" style="position:fixed;
    left:${cell % 2 * 320}px;top:${cell >> 1 * 180}px;width:320px;height:180px;background:rgb(${cell * 40},0,0)"></div>`).join('');
  hud.paint();
  for (let frame = 1; frame <= 5; frame++) {
    frames = hud.check(() => {
      for (const cell of document.querySelectorAll('.cell')) cell.style.background = `rgb(${frame * 30},20,40)`;
    });
    assert.deepEqual(frames.map(item => item.full), [true], `frame ${frame}`);
  }
});

test('an element stops making the overlay dirty when its animation ends', async () => {
  const hud = patchedHud();
  const { window, speed, document } = hud;
  document.head.innerHTML = `<style>@keyframes leave { to { opacity: 0 } }
    #speed { animation: leave 60ms ease-out forwards; transition: left 60ms }</style>`;
  // A script moves the speed readout on each animation frame for 25 frames, then stops.
  const callbacks = [];
  window.requestAnimationFrame = callback => callbacks.push(callback);
  let frame = 0;
  const move = () => {
    speed.style.left = `${300 + frame * 3}px`;
    if (++frame < 25) window.requestAnimationFrame(move);
  };
  window.requestAnimationFrame(move);
  hud.frames.length = 0;
  const tick = () => { callbacks.shift()?.(0); hud.paint(); };
  for (let frame = 0; frame < 25; frame++) {
    tick();
    assert.equal(hud.frames.length, frame + 1, `moving frame ${frame} submitted ${hud.frames.length} frames`);
    assert.equal(hud.frames[frame].full, undefined);
  }
  for (let frame = 0; frame < 10; frame++) tick();
  await new Promise(resolve => setTimeout(resolve, 150));
  tick();
  assert.equal(hud.frames.length, 25, 'a stopped animation must submit no overlay frame');
});

test('dirty rectangles merge what touches and stay apart otherwise', () => {
  assert.deepEqual(dirtyRects([[0, 0, 10, 10], [12, 0, 20, 10], [100, 100, 110, 110]], 200, 100), [[0, 0, 20, 10], [100, 100, 10, 10]]);
  const bridge = [[0, 0, 40, 5], [0, 20, 10, 30], [35, 4, 45, 35]];
  assert.deepEqual(dirtyRects(bridge, 200, 100), [[0, 0, 45, 35]]);
  assert.deepEqual(dirtyRects(bridge, 100, 40), [[0, 0, 45, 35]]);
  // Too many rectangles merge in pairs until few remain, and never overlap.
  const many = Array.from({ length: 40 }, (_, i) => [(i % 8) * 20, Math.floor(i / 8) * 20, (i % 8) * 20 + 5, Math.floor(i / 8) * 20 + 5]);
  const merged = dirtyRects(many, 200, 100);
  assert.ok(merged.length <= 8);
  for (let i = 0; i < merged.length; i++) {
    for (let j = i + 1; j < merged.length; j++) {
      const [a, b] = [merged[i], merged[j]];
      assert.ok(a[0] + a[2] <= b[0] || b[0] + b[2] <= a[0] || a[1] + a[3] <= b[1] || b[1] + b[3] <= a[1], 'dirty rectangles overlap');
    }
  }
  // A rectangle past two fifths of the surface, or too many boxes to merge, repaints in full.
  assert.equal(dirtyRects([[0, 0, 200, 60]], 200, 100), null);
  assert.equal(dirtyRects(Array.from({ length: 65 }, () => [0, 0, 1, 1]), 200, 100), null);
});

test('editing clipped rows submits no frame', () => {
  const hud = patchedHud();
  const { document, paint, frames } = hud;
  const port = document.createElement('div');
  port.style.cssText = 'position:fixed;left:300px;top:40px;width:100px;height:10px;overflow:hidden';
  port.innerHTML = '<div style="height:20px"></div>' + Array.from({ length: 33 }, () => '<div style="height:5px;background:red"></div>').join('');
  document.body.append(port);
  paint();
  const before = frames.length;
  for (const row of [...port.children].slice(1)) row.style.background = 'blue';
  paint();
  assert.equal(frames.length, before);
});

test('a clipped background starts no decode and keeps an existing decode pending', async () => {
  let calls = 0, release;
  setHost({ readFile: async () => null, decode: () => { calls++; return new Promise(resolve => { release = resolve; }); } });
  setCanvasHost(rasterHost());
  const { document } = page();
  document.body.innerHTML = '<div id="port" style="position:fixed;top:50px;width:100px;height:20px;overflow:auto">'
    + '<div id="bg" style="height:20px;background-image:url(data:,first)"></div><div style="height:80px"></div></div>';
  const port = document.getElementById('port'), bg = document.getElementById('bg');
  const paint = createOverlayPainter(document, () => {}, () => {}, () => {});
  const initial = paint();
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(calls, 1);
  port.scrollTop = 40;
  bg.style.backgroundImage = 'url(data:,second)';
  const pending = paint();
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(calls, 1, 'a clipped background must not start a decode');
  assert.ok([...initial].every(promise => pending.has(promise)), 'an in-flight decode remains pending');
  release({ width: 1, height: 1, data: new Uint8Array(4) });
  await Promise.all(initial);
});

test('a background image that finishes decoding while scrolled out still paints when it scrolls back', async () => {
  const decoded = { width: 6, height: 4, data: new Uint8Array(96).fill(7) };
  let decodeCalls = 0, release;
  setHost({
    readFile: async () => null,
    decode: () => { decodeCalls++; return new Promise(resolve => { release = () => resolve(decoded); }); },
  });
  const draws = [];
  setCanvasHost({
    measure: request => ({ width: request.text.length * 6 }),
    text() {},
    fillRect() {},
    drawImage: (...args) => draws.push(args[3]),
    unpremultiply: (from, to) => to.set(from),
    fontLoad: () => 1,
  });
  const { window, document } = page();
  document.body.innerHTML = '<div id="port" style="position:fixed;left:0;top:50px;width:100px;height:40px;overflow:auto">'
    + '<div id="bg" style="height:20px;background-image:url(&quot;data:image/png;base64,AA==&quot;)"></div>'
    + '<div style="height:60px"></div></div>';
  const port = document.getElementById('port');
  const paint = createOverlayPainter(document, () => {});
  const settled = () => new Promise(resolve => setImmediate(resolve));
  const loading = paint();
  await settled();
  assert.equal(decodeCalls, 1, 'the first paint starts the background decode');
  // A resize forces a full frame with no item descriptions, and the scroll moves the background out
  // of its scrollport but leaves it inside the viewport, so the frame skips its draw.
  port.scrollTop = 40;
  window.innerWidth = 210;
  paint();
  await settled();
  const scrolledOut = document.getElementById('bg').getBoundingClientRect();
  assert.ok(scrolledOut.y + scrolledOut.height > 0 && scrolledOut.y < 50,
    `the background must be viewport-visible but above its scrollport, not ${scrolledOut.y}`);
  const revision = overlayRevision(document);
  release();
  await Promise.all(loading);
  assert.equal(overlayRevision(document), revision + 1, 'the finished decode invalidates the overlay');
  // The element scrolls back with no other DOM change, and the repaint paints the decoded image
  // without starting the decode again.
  port.scrollTop = 0;
  paint();
  await settled();
  assert.equal(decodeCalls, 1, 'scrolling back must reuse the finished decode');
  assert.ok(draws.some(data => data === decoded.data), 'the repaint after scrolling back paints the image');
});

test('swapping an image and a background while both load patches what a full repaint paints', async () => {
  const hud = patchedHud();
  const { document, paint, canvases, frames } = hud;
  // Each data URL decodes to pixels of its own size once the test releases it by name.
  const releases = new Map();
  const images = {
    A: { width: 2, height: 2, data: new Uint8Array(16).fill(1) },
    A2: { width: 2, height: 2, data: new Uint8Array([255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255]) },
    B1: { width: 4, height: 4, data: new Uint8Array(64).fill(3) },
    B2: { width: 12, height: 8, data: Uint8Array.from({ length: 384 }, (_, i) => i % 4 === 3 ? 255 : i % 4 === 2 ? 255 : 0) },
  };
  setHost({
    readFile: async () => null,
    decode: async bytes => {
      const key = new TextDecoder().decode(bytes);
      await new Promise(resolve => releases.set(key, resolve));
      return images[key];
    },
  });
  const settled = () => new Promise(resolve => setImmediate(resolve));
  const release = key => releases.get(key)();
  const shot = document.createElement('img');
  shot.style.cssText = 'position:fixed;left:300px;top:200px;width:40px;height:30px';
  const skin = document.createElement('div');
  skin.style.cssText = 'position:fixed;left:400px;top:100px;width:50px;height:40px;'
    + 'background-repeat:no-repeat;background-image:url("data:,B1")';
  document.body.append(shot);
  document.body.append(skin);
  shot.src = 'data:,A';
  paint();
  await settled();
  assert.equal(frames.at(-1).full, undefined, 'loading images patch the overlay');
  // Both swap while still loading. Nothing painted changes, so nothing submits.
  shot.src = 'data:,A2';
  skin.style.backgroundImage = 'url("data:,B2")';
  const swapped = frames.length;
  paint();
  await settled();
  assert.equal(frames.length, swapped, 'a swap between blank images submits nothing');
  // The stale decodes finish first and change no painted pixel either.
  release('A');
  release('B1');
  await settled();
  paint();
  assert.equal(frames.length, swapped, 'stale decodes submit nothing');
  // The current decodes finish and patch both images in.
  release('A2');
  release('B2');
  await settled();
  paint();
  const patched = frames.at(-1);
  assert.equal(patched.full, undefined, 'loaded images patch the overlay');
  assert.ok(patched.rects.length > 0);
  // A painter that starts from a cleared canvas decodes the background itself, so it paints twice.
  let full;
  const fullPaint = createOverlayPainter(document, (width, height, pixels) => { full = pixels.slice(); });
  fullPaint();
  await settled();
  release('B2');
  await settled();
  fullPaint();
  const pixels = canvases[0].getContext('2d').premultipliedPixels().data;
  const differing = [];
  for (let at = 0; at < pixels.length; at += 4) {
    const [a, b] = [pixels.subarray(at, at + 4), full.subarray(at, at + 4)];
    if (!a.every((value, i) => value === b[i])) differing.push(`${at / 4 % 640},${Math.floor(at / 4 / 640)}: ${a} vs ${b}`);
  }
  assert.equal(differing.length, 0, `${differing.length} pixels differ from a full repaint: ${differing.slice(0, 6).join('; ')}`);
  assert.deepEqual([...pixels.subarray((205 * 640 + 305) * 4, (205 * 640 + 305) * 4 + 4)], [255, 0, 0, 255]);
  // Inside the 12 by 8 replacement but outside the 4 by 4 image it replaced.
  assert.deepEqual([...pixels.subarray((102 * 640 + 405) * 4, (102 * 640 + 405) * 4 + 4)], [0, 0, 255, 255]);
});

test('a reused style follows the inline declarations a namespaced style attribute hides', () => {
  const { document } = page();
  const item = document.createElement('div');
  document.body.append(item);
  item.setAttributeNS('http://www.w3.org/2000/svg', 'style', 'color: blue');
  item.setAttribute('style', 'color: red');
  assert.equal(overlayStyleResolver(document)(item).cssText, 'color: red;');
  item.setAttribute('style', 'color: green');
  assert.equal(overlayStyleResolver(document)(item).cssText, createStyleResolver(document)(item).cssText);
  assert.equal(getComputedStyle(item).color, 'green');
});
