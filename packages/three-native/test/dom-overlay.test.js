import test from 'node:test';
import assert from 'node:assert/strict';
import { setFlagsFromString } from 'node:v8';
import { runInNewContext } from 'node:vm';
import { Document, createStyleResolver, getComputedStyle, overlayStyleResolver } from '../src/platform/dom.js';
import { FontFace, setCanvasHost } from '../src/platform/canvas2d.js';
import { layoutOverlay, overlayLayout, viewport } from '../src/platform/overlay-layout.js';
import { overlayScrollLayout } from '../src/platform/overlay-scroll.js';
import { createOverlayPainter } from '../src/platform/overlay-paint.js';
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
