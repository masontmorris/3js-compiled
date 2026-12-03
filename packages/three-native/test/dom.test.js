import test from 'node:test';
import assert from 'node:assert/strict';
import { createOptionConstructor, Document, HTMLOptionElement, HTMLOptionsCollection, HTMLSelectElement, setLog } from '../src/platform/dom.js';
import { Event, EventTarget, InputRouter, KeyboardEvent, keyCode, addEventListener, dispatchEvent } from '../src/platform/events.js';

function page() {
  const window = { addEventListener, dispatchEvent, innerWidth: 1280, innerHeight: 720 };
  const document = new Document(window);
  window.document = document;
  return { window, document };
}

test('Option is a legacy factory with separate default and current selectedness', () => {
  const { document } = page();
  const Option = createOptionConstructor(document);
  assert.equal(Option.prototype, HTMLOptionElement.prototype);
  assert.throws(() => Option('Hi'), TypeError);
  const empty = new Option();
  assert.equal(Object.getPrototypeOf(empty), HTMLOptionElement.prototype);
  assert.equal(empty instanceof Option, true);
  assert.equal(empty.ownerDocument, document);
  assert.equal(empty.text, '');
  assert.equal(empty.value, '');
  assert.equal(empty.index, 0);
  assert.equal(empty.form, null);
  assert.equal(empty.disabled, false);
  const option = new Option('  some\n  text\t ', undefined, true);
  assert.equal(option.textContent, '  some\n  text\t ');
  assert.equal(option.text, 'some text');
  assert.equal(option.label, option.text);
  assert.equal(option.value, option.text);
  assert.equal(option.hasAttribute('value'), false);
  assert.equal(option.defaultSelected, true);
  assert.equal(option.selected, false);
  option.defaultSelected = false;
  option.setAttribute('selected', '');
  assert.equal(option.selected, true);
  option.selected = false;
  option.removeAttribute('selected');
  option.defaultSelected = true;
  assert.equal(option.selected, false);
  option.disabled = true;
  option.label = 'Different';
  option.value = '';
  assert.equal(option.hasAttribute('disabled'), true);
  assert.equal(option.getAttribute('label'), 'Different');
  option.label = '';
  assert.equal(option.label, '');
  assert.equal(option.value, '');
  const selected = new Option(42, 7, false, true);
  assert.equal(selected.text, '42');
  assert.equal(selected.value, '7');
  assert.equal(selected.defaultSelected, false);
  assert.equal(selected.selected, true);
});

test('select exposes live options and selected options, including optgroups', () => {
  const { document } = page();
  const Option = createOptionConstructor(document);
  const select = document.createElement('select');
  document.body.append(select);
  assert.ok(select instanceof HTMLSelectElement);
  assert.equal(select.tabIndex, 0);
  const options = select.options;
  const selected = select.selectedOptions;
  assert.ok(options instanceof HTMLOptionsCollection);
  assert.equal(select.options, options);
  assert.equal(select.selectedOptions, selected);
  assert.equal(select.selectedIndex, -1);
  assert.equal(select.value, '');
  assert.equal(select.type, 'select-one');
  assert.equal(options.length, 0);
  assert.equal(options.item(0), null);
  assert.equal(options[0], undefined);
  assert.equal(options.namedItem('missing'), null);
  const group = document.createElement('optgroup');
  const unavailable = new Option('Unavailable');
  group.disabled = true;
  group.append(unavailable);
  select.add(group);
  assert.equal(select.selectedIndex, -1);
  const first = new Option('First', 'first');
  const last = new Option('Last', 'last', true, true);
  first.id = 'first';
  last.setAttribute('name', 'named');
  options.add(first, 0);
  assert.equal(first.parentElement, group);
  assert.equal(select.selectedIndex, -1);
  group.disabled = false;
  select.add(last);
  assert.equal(select.item(1), unavailable);
  assert.equal(options[2], last);
  assert.equal(last.index, 2);
  assert.equal(select.namedItem('first'), first);
  assert.equal(options.namedItem('named'), last);
  assert.equal(options.named, last);
  assert.deepEqual([...selected], [last]);
  select.value = 'first';
  assert.equal(options.selectedIndex, 0);
  assert.equal(select.value, 'first');
  assert.equal(first.matches(':checked'), true);
  assert.equal(last.selected, false);
  select.multiple = true;
  assert.equal(select.type, 'select-multiple');
  last.selected = true;
  assert.deepEqual([...selected], [first, last]);
  select.multiple = false;
  assert.deepEqual([...selected], [first]);
  options.selectedIndex = 1;
  assert.deepEqual([...selected], [unavailable]);
  select.value = 'missing';
  assert.equal(select.selectedIndex, -1);
  assert.equal(selected.length, 0);
  select.selectedIndex = 2;
  select.selectedIndex = -1;
  assert.equal(select.value, '');
  select.add(new Option('Before'), last);
  assert.equal(select.length, 4);
  assert.equal(select.value, 'first');
  select.remove(0);
  assert.equal(first.parentElement, null);
  assert.equal(select.value, 'Unavailable');
  options.remove(0);
  assert.equal(select.value, 'Before');
  assert.throws(() => options.remove(), TypeError);
  select.remove(80);
  assert.equal(select.length, 2);
  options.length = 3;
  assert.equal(select.length, 3);
  assert.equal(options[2].value, '');
  select.length = 1;
  assert.equal(options.length, 1);
  assert.throws(() => select.add(document.createElement('div')), TypeError);
  assert.throws(() => select.add(first, last), { name: 'NotFoundError' });
  select.remove();
  assert.equal(select.isConnected, false);
  assert.equal(options.length, 1);
});

test('indexed option assignment replaces, pads, appends and removes options', () => {
  const { document } = page();
  const Option = createOptionConstructor(document);
  const select = document.createElement('select');
  const group = document.createElement('optgroup');
  group.append(new Option('old'));
  select.add(group);
  const options = select.options;
  const replacement = new Option('replacement');
  options[0] = replacement;
  assert.equal(group.firstChild, replacement);
  assert.equal(select.value, 'replacement');
  assert.throws(() => { options[0] = group; }, TypeError);
  assert.equal(options[0], replacement);
  options[3] = new Option('padded');
  options[4] = new Option('appended');
  assert.deepEqual([...options].map(option => option.text), ['replacement', '', '', 'padded', 'appended']);
  options[0] = null;
  assert.equal(group.firstChild, null);
  assert.equal(select.selectedIndex, 0);
  options[8] = null;
  assert.equal(options.length, 4);
});

test('option list follows subtree changes without including options owned by a nested select', () => {
  const { document } = page();
  const Option = createOptionConstructor(document);
  const select = document.createElement('select');
  const nested = document.createElement('select');
  nested.append(new Option('nested'));
  const wrapper = document.createElement('div');
  const first = new Option('first');
  first.disabled = true;
  wrapper.append(nested, first);
  select.append(wrapper);
  assert.deepEqual([...select.options], [first]);
  assert.equal(select.selectedIndex, -1);
  first.disabled = false;
  assert.equal(select.value, 'first');
  wrapper.replaceChildren(nested, new Option('second'));
  assert.equal(select.value, 'second');
  wrapper.remove();
  assert.equal(select.selectedIndex, -1);
  assert.equal(nested.value, 'nested');
});

test('closed select keys skip disabled options and fire trusted input then change only for user changes', () => {
  const { window, document } = page();
  const router = new InputRouter(window, document);
  const select = document.createElement('select');
  const Option = createOptionConstructor(document);
  const disabled = new Option('skip');
  disabled.disabled = true;
  const grouped = document.createElement('optgroup');
  grouped.disabled = true;
  grouped.append(new Option('skip too'));
  select.append(new Option('a'), disabled, grouped, new Option('b'), new Option('c'));
  document.body.append(select);
  const events = [];
  for (const type of ['input', 'change']) {
    document.body.addEventListener(type, event => events.push([event.type, event.target, event.isTrusted, event.bubbles, select.value]));
  }
  const key = (name, type = 'keydown') => router.key({ key: name, code: name, type });
  key('ArrowDown');
  assert.equal(select.value, 'a');
  select.focus();
  assert.equal(document.activeElement, select);
  select.value = 'c';
  select.selectedIndex = 0;
  select.options[0].selected = true;
  assert.deepEqual(events, []);
  select.addEventListener('keydown', event => event.preventDefault(), { once: true });
  key('ArrowDown');
  key('ArrowRight', 'keyup');
  select.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown' }));
  assert.deepEqual(events, []);
  for (const name of ['ArrowDown', 'ArrowRight', 'End', 'ArrowLeft', 'ArrowUp', 'Home', 'End']) key(name);
  assert.deepEqual(events, ['b', 'c', 'b', 'a', 'c'].flatMap(value => [
    ['input', select, true, true, value], ['change', select, true, true, value],
  ]));
  events.length = 0;
  select.disabled = true;
  key('Home');
  assert.equal(select.value, 'c');
  assert.deepEqual(events, []);
});

test('querySelector matches type, id, class, attribute and combinators in document order', () => {
  const { document } = page();
  const game = document.createElement('div');
  game.className = 'game is-started';
  const canvas = document.createElement('canvas');
  canvas.classList.add('js-canvas');
  canvas.dataset.quality = 'high';
  const menu = document.createElement('section');
  menu.id = 'menu';
  const input = document.createElement('input');
  input.setAttribute('type', 'text');
  menu.append(input);
  game.append(canvas, menu);
  document.body.append(game);

  assert.equal(document.querySelector('.game'), game);
  assert.equal(document.querySelector('.game .js-canvas'), canvas);
  assert.equal(document.querySelector('div > canvas.js-canvas[data-quality="high"]'), canvas);
  assert.equal(document.querySelector('#menu input[type=text]'), input);
  assert.equal(document.querySelector('canvas + section'), menu);
  assert.equal(document.querySelector('canvas ~ #menu'), menu);
  assert.equal(document.querySelector('.missing'), null);
  assert.deepEqual(document.querySelectorAll('canvas, input'), [canvas, input]);
  assert.equal(input.matches('input, textarea, [contenteditable]'), true);
  assert.equal(canvas.matches('input, textarea, [contenteditable]'), false);
  assert.equal(input.closest('.game'), game);
  assert.equal(document.querySelector('div:not(.menu) canvas'), canvas);
  assert.equal(document.getElementById('menu'), menu);
  assert.throws(() => document.querySelector('div >'), { name: 'SyntaxError' });
});

test('classList edits the class attribute and keeps Edge errors', () => {
  const { document } = page();
  const html = document.documentElement;
  html.classList.add('is-mode-mouse', 'is-gamepad-xbox');
  html.classList.remove('is-mode-mouse');
  assert.equal(html.classList.toggle('input-filter-menu'), true);
  assert.equal(html.classList.toggle('input-filter-menu'), false);
  assert.equal(html.classList.toggle('is-audio-muted', true), true);
  assert.equal(html.classList.replace('is-gamepad-xbox', 'is-gamepad-playstation'), true);
  assert.equal(html.className, 'is-gamepad-playstation is-audio-muted');
  assert.equal(html.classList.length, 2);
  assert.deepEqual([...html.classList], ['is-gamepad-playstation', 'is-audio-muted']);
  assert.throws(() => html.classList.add(''), { name: 'SyntaxError' });
  assert.throws(() => html.classList.add('a b'), { name: 'InvalidCharacterError' });
});

test('style and dataset reflect their declarations and attributes', () => {
  const { document } = page();
  const element = document.createElement('div');
  element.style.backgroundColor = 'red';
  element.style.setProperty('--progress', '0.5');
  element.style.setProperty('margin-top', '4px');
  assert.equal(element.style.getPropertyValue('background-color'), 'red');
  assert.equal(element.style.marginTop, '4px');
  assert.equal(element.style.cssText, 'background-color: red; --progress: 0.5; margin-top: 4px;');
  element.dataset.achievementId = 'driver';
  assert.equal(element.getAttribute('data-achievement-id'), 'driver');
  assert.deepEqual(Object.keys(element.dataset), ['achievementId']);
  delete element.dataset.achievementId;
  assert.equal(element.hasAttribute('data-achievement-id'), false);
});

test('listeners run in capture, target and bubble order, each in the order it was added', () => {
  const { window, document } = page();
  const canvas = document.createElement('canvas');
  document.body.append(canvas);
  const order = [];
  const log = name => event => order.push(`${name}:${event.eventPhase}`);
  window.addEventListener('click', log('window-capture'), true);
  window.addEventListener('click', log('window'));
  document.addEventListener('click', log('document-capture'), { capture: true });
  document.body.addEventListener('click', log('body'));
  canvas.addEventListener('click', log('canvas-bubble'));
  canvas.addEventListener('click', log('canvas-capture'), true);
  canvas.onclick = log('canvas-handler');
  canvas.addEventListener('click', log('canvas-once'), { once: true });
  canvas.dispatchEvent(new Event('click', { bubbles: true }));
  assert.deepEqual(order, ['window-capture:1', 'document-capture:1', 'canvas-capture:2', 'canvas-bubble:2', 'canvas-handler:2', 'canvas-once:2', 'body:3', 'window:3']);
  order.length = 0;
  canvas.dispatchEvent(new Event('click'));
  assert.deepEqual(order, ['window-capture:1', 'document-capture:1', 'canvas-capture:2', 'canvas-bubble:2', 'canvas-handler:2']);
});

test('stopImmediatePropagation, a duplicate listener, removal during dispatch and preventDefault', () => {
  const target = new EventTarget();
  const order = [];
  const first = () => order.push('first');
  const second = () => { order.push('second'); target.removeEventListener('x', third); };
  const third = () => order.push('third');
  target.addEventListener('x', first);
  target.addEventListener('x', first);
  target.addEventListener('x', second);
  target.addEventListener('x', third);
  target.dispatchEvent(new Event('x'));
  assert.deepEqual(order, ['first', 'second']);
  const stopper = new EventTarget();
  stopper.addEventListener('y', event => { event.stopImmediatePropagation(); event.preventDefault(); });
  stopper.addEventListener('y', () => assert.fail('a stopped event reached the next listener'));
  assert.equal(stopper.dispatchEvent(new Event('y', { cancelable: true })), false);
  const passive = new EventTarget();
  passive.addEventListener('wheel', event => event.preventDefault(), { passive: true });
  assert.equal(passive.dispatchEvent(new Event('wheel', { cancelable: true })), true);
});

test('a missing DOM method logs once and returns undefined, and other missing names stay undefined', () => {
  const messages = [];
  setLog(message => messages.push(message));
  const { document } = page();
  const canvas = document.createElement('canvas');
  assert.equal(canvas.requestFullscreen(), undefined);
  assert.equal(canvas.requestFullscreen(), undefined);
  assert.equal('requestPointerLock' in canvas, true);
  assert.equal(canvas.notAMethod, undefined);
  assert.equal(canvas.then, undefined);
  canvas.width = 640;
  assert.equal(canvas.width, 640);
  assert.equal(canvas.height, 150);
  assert.deepEqual(messages, ['DOM method not implemented: HTMLCanvasElement.requestFullscreen']);
});

test('focus moves the active element with blur, focusout, focus and focusin', () => {
  const { document } = page();
  const order = [];
  const a = document.createElement('input');
  const b = document.createElement('div');
  b.tabIndex = 0;
  document.body.append(a, b);
  for (const type of ['focus', 'blur', 'focusin', 'focusout']) {
    a.addEventListener(type, () => order.push(`a:${type}`));
    b.addEventListener(type, () => order.push(`b:${type}`));
  }
  assert.equal(document.activeElement, document.body);
  a.focus();
  b.focus();
  b.blur();
  assert.deepEqual(order, ['a:focus', 'a:focusin', 'a:blur', 'a:focusout', 'b:focus', 'b:focusin', 'b:blur', 'b:focusout']);
  assert.equal(document.activeElement, document.body);
  const plain = document.createElement('div');
  document.body.append(plain);
  plain.focus();
  assert.equal(document.activeElement, document.body);
});

test('the router turns a click into pointer, mouse and click events on the canvas', () => {
  const { window, document } = page();
  const canvas = document.createElement('canvas');
  document.body.append(canvas);
  const router = new InputRouter(window, document);
  const order = [];
  for (const type of ['pointerover', 'pointerenter', 'mouseover', 'mouseenter', 'pointermove', 'mousemove', 'pointerdown', 'mousedown', 'pointerup', 'mouseup', 'click', 'contextmenu', 'auxclick', 'gotpointercapture', 'lostpointercapture']) {
    canvas.addEventListener(type, event => order.push(`${type}(${event.button},${event.buttons},${event.clientX},${event.isTrusted})`));
  }
  canvas.addEventListener('pointerdown', event => canvas.setPointerCapture(event.pointerId));
  router.pointer({ type: 'pointermove', clientX: 10, clientY: 20, button: 0 });
  router.pointer({ type: 'pointerdown', clientX: 10, clientY: 20, button: 0 });
  router.pointer({ type: 'pointerup', clientX: 10, clientY: 20, button: 0 });
  assert.deepEqual(order, [
    'pointerover(-1,0,10,true)', 'pointerenter(-1,0,10,true)', 'mouseover(0,0,10,true)', 'mouseenter(0,0,10,true)',
    'pointermove(-1,0,10,true)', 'mousemove(0,0,10,true)', 'pointerdown(0,1,10,true)', 'mousedown(0,1,10,true)',
    'gotpointercapture(-1,0,10,true)', 'pointerup(0,0,10,true)', 'lostpointercapture(0,0,10,true)', 'mouseup(0,0,10,true)',
    'click(0,0,10,true)',
  ]);
});

test('keys reach the focused element with Edge codes, and printable keys add keypress', () => {
  const { window, document } = page();
  const router = new InputRouter(window, document);
  const seen = [];
  window.addEventListener('keydown', event => seen.push(`down ${event.key} ${event.code} ${event.keyCode} ${event.location} ${event.repeat} ${event.target.localName}`));
  window.addEventListener('keypress', event => seen.push(`press ${event.key} ${event.charCode}`));
  router.key({ type: 'keydown', code: 'KeyW', key: 'w', repeat: false });
  router.key({ type: 'keydown', code: 'KeyW', key: 'w', repeat: true });
  router.key({ type: 'keydown', code: 'ShiftLeft', key: 'Shift', repeat: false, shift: true });
  router.key({ type: 'keydown', code: 'KeyA', key: 'a', ctrl: true });
  assert.deepEqual(seen, ['down w KeyW 87 0 false body', 'press w 119', 'down w KeyW 87 0 true body', 'press w 119', 'down Shift ShiftLeft 16 1 false body', 'down a KeyA 65 0 false body']);
  assert.equal(keyCode('F12'), 123);
  assert.equal(keyCode('Numpad7'), 103);
  assert.equal(keyCode('Semicolon'), 186);
});

test('routing follows the Edge rows of the event table', () => {
  const { window, document } = page();
  const canvas = document.createElement('canvas');
  document.body.append(canvas);
  const router = new InputRouter(window, document);
  const seen = [];
  document.body.addEventListener('pointerenter', event => seen.push(`enter ${event.target.localName}`));
  window.addEventListener('mousemove', event => seen.push(`mousemove ${event.clientX},${event.clientY}`));
  window.addEventListener('pointermove', event => seen.push(`pointermove ${event.clientX},${event.clientY}`));
  router.pointer({ type: 'pointermove', clientX: 300.5, clientY: 200.25, button: 0 });
  assert.deepEqual(seen, ['enter body', 'pointermove 300.5,200.25', 'mousemove 300,200'], 'enter fires only where it is listened for, and mouse events get whole pixels');
  seen.length = 0;
  for (const type of ['mouseup', 'click', 'auxclick']) window.addEventListener(type, event => seen.push(`${type} ${event.button} ${event.detail}`));
  router.pointer({ type: 'pointerdown', clientX: 10, clientY: 10, button: 0 });
  router.pointer({ type: 'pointerdown', clientX: 10, clientY: 10, button: 2 });
  router.pointer({ type: 'pointerup', clientX: 10, clientY: 10, button: 2 });
  router.pointer({ type: 'pointerup', clientX: 10, clientY: 10, button: 0 });
  assert.deepEqual(seen.filter(line => !line.includes('move')), ['mouseup 2 1', 'auxclick 2 1', 'mouseup 0 0'], 'a chord cancels the first button click');
  const wheels = [];
  window.addEventListener('wheel', event => wheels.push(`${event.cancelable} ${event.wheelDeltaY}`));
  router.wheel({ deltaX: 0, deltaY: 250 });
  canvas.addEventListener('wheel', event => event.preventDefault());
  router.wheel({ deltaX: 0, deltaY: -100 });
  assert.deepEqual(wheels, ['false -120', 'true 120'], 'window wheel listeners are passive by default');
  const field = document.createElement('input');
  document.body.append(field);
  const presses = [];
  window.addEventListener('keydown', () => field.focus());
  window.addEventListener('keypress', event => presses.push(event.target.localName));
  router.key({ type: 'keydown', code: 'KeyF', key: 'f' });
  assert.deepEqual(presses, ['input'], 'keypress goes to the element the keydown focused');
});

test('click, auxclick and contextmenu carry no pressure, as in Edge', () => {
  const { window, document } = page();
  document.body.append(document.createElement('canvas'));
  const router = new InputRouter(window, document);
  const seen = [];
  for (const type of ['auxclick', 'contextmenu']) window.addEventListener(type, event => seen.push(`${type} ${event.buttons} ${event.pressure}`));
  router.pointer({ type: 'pointerdown', clientX: 1, clientY: 1, button: 0 });
  router.pointer({ type: 'pointerdown', clientX: 1, clientY: 1, button: 2 });
  router.pointer({ type: 'pointerup', clientX: 1, clientY: 1, button: 2 });
  assert.deepEqual(seen, ['auxclick 1 0', 'contextmenu 1 0']);
});

test('the router checkpoints promise jobs after each listener it calls, through a whole input sequence', async () => {
  const { setCheckpoint } = await import('../src/platform/events.js');
  const { window, document } = page();
  document.body.append(document.createElement('canvas'));
  const router = new InputRouter(window, document);
  const order = [];
  setCheckpoint(() => order.push('checkpoint'));
  window.addEventListener('keydown', () => order.push('A'));
  window.addEventListener('keydown', () => { order.push('B'); document.body.dispatchEvent(new Event('nested')); });
  document.body.addEventListener('nested', () => order.push('nested'));
  router.key({ type: 'keydown', code: 'KeyZ', key: 'z', ctrl: true });
  assert.deepEqual(order, ['A', 'checkpoint', 'B', 'nested', 'checkpoint'], 'a script dispatch inside a listener does not checkpoint');
  order.length = 0;
  window.addEventListener('pointerdown', () => order.push('pointerdown'));
  window.addEventListener('mousedown', () => order.push('mousedown'));
  router.pointer({ type: 'pointerdown', clientX: 1, clientY: 1, button: 0 });
  assert.deepEqual(order.filter(item => item !== 'checkpoint' || true).slice(0, 4), ['pointerdown', 'checkpoint', 'mousedown', 'checkpoint']);
  setCheckpoint(null);
});

test('movement, offsets and isPrimary take the values Edge 157 gives the same DevTools input', () => {
  const { window, document } = page();
  document.body.append(document.createElement('canvas'));
  const router = new InputRouter(window, document);
  const seen = [];
  for (const type of ['pointermove', 'mousemove', 'pointerdown', 'mousedown', 'click']) {
    window.addEventListener(type, event => seen.push(`${type} ${event.movementX},${event.movementY} ${event.offsetX} ${event.isPrimary}`));
  }
  router.pointer({ type: 'pointermove', clientX: 100, clientY: 100, button: 0 });
  router.pointer({ type: 'pointermove', clientX: 300.5, clientY: 200.25, button: 0 });
  router.pointer({ type: 'pointerdown', clientX: 640, clientY: 360, button: 0 });
  router.pointer({ type: 'pointermove', clientX: 650, clientY: 370, button: 0 });
  router.pointer({ type: 'pointerup', clientX: 650, clientY: 370, button: 0 });
  assert.deepEqual(seen, [
    'pointermove 0,0 100 true', 'mousemove 0,0 100 undefined',
    'pointermove 200,100 300.5 true', 'mousemove 200,100 301 undefined',
    'pointerdown 0,0 640 true', 'mousedown 0,0 640 undefined',
    'pointermove 10,10 650 true', 'mousemove 10,10 650 undefined',
    'click 0,0 650 false',
  ]);
});

test('an element whose inline style fixes its box measures that box, as in Edge 157 at 1280x720', () => {
  const { document } = page();
  const box = style => {
    const element = document.createElement('div');
    element.style.cssText = style;
    document.body.append(element);
    const rect = element.getBoundingClientRect();
    return [rect.x, rect.y, rect.width, rect.height, element.offsetWidth, element.offsetHeight, element.clientWidth, element.clientHeight].join(',');
  };
  assert.equal(box('position:fixed;inset:0'), '0,0,1280,720,1280,720,1280,720');
  assert.equal(box('position:fixed;top:0;left:0;width:100%;height:100%'), '0,0,1280,720,1280,720,1280,720');
  assert.equal(box('position:absolute;left:10px;top:20px;width:50%;height:100px'), '10,20,640,100,640,100,640,100');
  assert.equal(box('position:fixed;left:5vw;top:10vh;width:50vw;height:25vh'), '64,72,640,180,640,180,640,180');
  assert.equal(box('position:fixed;right:10px;bottom:20px;width:100px;height:50px'), '1170,650,100,50,100,50,100,50');
  assert.equal(box('position:fixed;left:10px;right:30px;top:0;bottom:0'), '10,0,1240,720,1240,720,1240,720');
  assert.equal(box('position:fixed;left:10.5px;top:0;width:100.25px;height:10px'), '10.5,0,100.25,10,100,10,100,10');
  assert.equal(box('width:100px;height:50px'), '0,0,0,0,0,0,0,0', 'a box in the flow needs layout, which the stand-in does not do');
});

test('getClientRects exposes the layout box, including zero-area boxes, but not hidden or detached boxes', () => {
  const { window, document } = page();
  const wrapper = document.createElement('div');
  const button = document.createElement('button');
  button.style.cssText = 'position:fixed;left:10.5px;top:20px;width:0;height:30px';
  wrapper.append(button);
  assert.equal(button.getClientRects().length, 0);
  document.body.append(wrapper);

  const rects = button.getClientRects();
  assert.equal(rects.length, 1);
  assert.deepEqual(rects[0].toJSON(), button.getBoundingClientRect().toJSON());
  assert.deepEqual([rects[0].x, rects[0].y, rects[0].width, rects[0].height], [10.5, 20, 0, 30]);
  assert.equal(rects.item(0), rects[0]);
  assert.equal(rects.item(1), null);
  assert.deepEqual([...rects], [rects[0]]);

  const seen = [];
  window.addEventListener('keydown', () => seen.push(button.getClientRects().length));
  const router = new InputRouter(window, document);
  router.key({ type: 'keydown', code: 'ArrowDown', key: 'ArrowDown' });
  wrapper.hidden = true;
  router.key({ type: 'keydown', code: 'ArrowDown', key: 'ArrowDown' });
  wrapper.hidden = false;
  wrapper.style.display = 'none';
  router.key({ type: 'keydown', code: 'ArrowDown', key: 'ArrowDown' });
  assert.deepEqual(seen, [1, 0, 0]);
});

test('click events floor their coordinates, and implicit release fires lostpointercapture right after pointerup', () => {
  const { window, document } = page();
  const canvas = document.createElement('canvas');
  document.body.append(canvas);
  const router = new InputRouter(window, document);
  const seen = [];
  for (const type of ['click', 'auxclick', 'contextmenu', 'pointerup', 'mouseup', 'lostpointercapture', 'gotpointercapture']) {
    window.addEventListener(type, event => seen.push(`${type} ${event.clientX},${event.clientY} ${event.offsetX},${event.offsetY} ${event.button}`));
  }
  router.pointer({ type: 'pointermove', clientX: 150.5, clientY: 120.25, button: 0 });
  router.pointer({ type: 'pointerdown', clientX: 150.5, clientY: 120.25, button: 0 });
  router.pointer({ type: 'pointerup', clientX: 160.75, clientY: 130.5, button: 0 });
  assert.deepEqual(seen.splice(0), ['pointerup 160.75,130.5 160.75,130.5 0', 'mouseup 160,130 161,131 0', 'click 160,130 161,131 0'], 'Edge 157 (lane L3)');
  canvas.addEventListener('pointerdown', event => canvas.setPointerCapture(event.pointerId));
  router.pointer({ type: 'pointerdown', clientX: 210, clientY: 210, button: 2 });
  router.pointer({ type: 'pointerup', clientX: 210, clientY: 210, button: 2 });
  assert.deepEqual(seen.map(line => line.split(' ')[0] + ' ' + line.split(' ').at(-1)), ['gotpointercapture -1', 'pointerup 2', 'lostpointercapture 2', 'mouseup 2', 'auxclick 2', 'contextmenu 2']);
});

test('elements, the document and images have every event handler attribute Edge 157 has', async () => {
  const { EVENT_HANDLERS } = await import('../src/platform/dom-methods.js');
  const { HTMLImageElement } = await import('../src/platform/images.js');
  const { document } = page();
  for (const name of ['error', 'load', 'click', 'transitionend', 'animationend', 'change', 'input', 'focusin']) assert.ok(EVENT_HANDLERS.element.includes(name) === (name !== 'focusin'), name);
  const image = document.createElement('img');
  assert.ok(image instanceof HTMLImageElement);
  for (const name of EVENT_HANDLERS.element) assert.ok(`on${name}` in HTMLImageElement.prototype, `on${name}`);
  for (const name of EVENT_HANDLERS.document) assert.ok(`on${name}` in Object.getPrototypeOf(document), `document.on${name}`);
  const seen = [];
  image.onerror = event => seen.push(event.type);
  image.onload = event => seen.push(event.type);
  image.dispatchEvent(new Event('error'));
  image.dispatchEvent(new Event('load'));
  assert.deepEqual(seen, ['error', 'load']);
});
