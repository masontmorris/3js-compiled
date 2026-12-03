import test from 'node:test';
import assert from 'node:assert/strict';
import { serialize, deserialize } from 'node:v8';
import { createNavigation, HashChangeEvent, PopStateEvent } from '../src/platform/navigation.js';

function session(href = 'file:///C:/game/page.js', contentRoot) {
  const tasks = [];
  const events = [];
  const requests = [];
  const config = {
    href, contentRoot, serialize, deserialize,
    enqueue: task => tasks.push(task),
    dispatch: event => events.push(event),
    navigate: (entry, saved) => requests.push({ entry, saved }),
  };
  return {
    ...createNavigation(config), events, requests,
    drain: () => { while (tasks.length) tasks.shift()(); },
    restore: saved => createNavigation({ ...config, saved }),
  };
}

test('History keeps cloned state and a cursor; traversal is asynchronous', () => {
  const { history, location, events, drain } = session();
  assert.equal(history.length, 1);
  assert.equal(history.state, null);
  const data = { map: new Map([[1, 'a']]) };
  data.self = data;
  history.replaceState(data, '', '?start=1');
  data.map.set(1, 'changed');
  assert.equal(history.state.self, history.state);
  assert.equal(history.state.map.get(1), 'a');
  assert.equal(history.length, 1);
  history.scrollRestoration = 'manual';
  history.pushState({ at: 1 }, '', '#first');
  history.pushState({ at: 2 }, '', '#second');
  history.scrollRestoration = 'auto';
  history.back();
  assert.equal(history.state.at, 2);
  assert.deepEqual(events, []);
  drain();
  assert.equal(location.search, '?start=1');
  assert.equal(location.hash, '#first');
  assert.equal(history.scrollRestoration, 'manual');
  assert.ok(events[0] instanceof PopStateEvent);
  assert.equal(events[0].state, history.state);
  assert.ok(events[1] instanceof HashChangeEvent);
  assert.equal(events[1].oldURL, 'file:///C:/game/page.js?start=1#second');
  assert.equal(events[1].newURL, location.href);
  history.forward();
  drain();
  assert.equal(history.state.at, 2);
  history.go(-2);
  drain();
  assert.equal(history.state.map.get(1), 'a');
  history.pushState(null, '', '#new');
  assert.equal(history.length, 2);
  history.forward();
  history.go(99);
  drain();
  assert.equal(location.hash, '#new');
});

test('invalid History changes leave the URL and stack alone', () => {
  const { history, location, drain, events } = session();
  assert.throws(() => history.pushState({ fn() {} }, ''), { name: 'DataCloneError' });
  assert.throws(() => history.replaceState({}, '', 'https://example.com/'), { name: 'SecurityError' });
  assert.throws(() => history.pushState({}, '', 'other.js'), { name: 'SecurityError' });
  drain();
  assert.equal(history.length, 1);
  assert.equal(history.state, null);
  assert.equal(location.pathname, '/C:/game/page.js');
  assert.deepEqual(events, []);
});

test('fragment navigation updates the current document, captures event URLs, and respects replacement', () => {
  const { history, location, drain, events, requests } = session();
  location.assign('#one');
  location.hash = 'two';
  location.replace('#three');
  location.hash = '';
  assert.equal(history.length, 4);
  assert.equal(location.hash, '');
  assert.deepEqual(events, []);
  drain();
  assert.deepEqual(events.map(({ oldURL, newURL }) => [oldURL.split('#')[1], newURL.split('#')[1]]), [
    [undefined, 'one'], ['one', 'two'], ['two', 'three'], ['three', undefined],
  ]);
  assert.deepEqual(requests, []);
});

test('cross-document Location requests preserve the stack and distinguish reload from replace', () => {
  const start = session();
  start.history.replaceState({ first: true }, '', '#saved');
  start.location.search = 'track=2';
  let { entry, saved } = start.requests.pop();
  assert.equal(entry.href, 'file:///C:/game/page.js?track=2#saved');
  const second = start.restore(saved);
  assert.equal(second.history.length, 2);
  assert.equal(second.history.state, null);
  second.location.pathname = 'C:/game/next.js';
  ({ entry, saved } = start.requests.pop());
  assert.equal(entry.source, 'file:///C:/game/next.js?track=2');
  second.location.replace('last.js?track=3');
  ({ entry, saved } = start.requests.pop());
  assert.equal(entry.href, 'file:///C:/game/last.js?track=3');
  const third = start.restore(saved);
  assert.equal(third.history.length, 2);
  third.history.replaceState({ third: true }, '');
  third.location.reload();
  ({ saved } = start.requests.pop());
  assert.deepEqual(start.restore(saved).history.state, { third: true });
  third.history.go();
  assert.equal(start.requests.pop().entry.href, third.location.href);
  third.history.back();
  assert.deepEqual(start.requests, []);
  start.drain();
  ({ saved } = start.requests.pop());
  assert.equal(saved.traverse, true);
  assert.deepEqual(start.restore(saved).history.state, { first: true });
});

test('Location and History resolve root-relative URLs from the content root', () => {
  for (const root of ['file:///game/', 'file:///C:/game/']) {
    const { location, history, requests } = session(`${root}nested/page.js`, root);
    history.pushState('saved', '', '/nested/page.js?mode=2');
    history.replaceState('updated', '', '/nested/page.js?mode=2#saved');
    assert.equal(history.state, 'updated');
    assert.equal(location.href, `${root}nested/page.js?mode=2#saved`);
    assert.throws(() => history.pushState(null, '', '/other.js'), { name: 'SecurityError' });
    location.assign('/next.js?mode=3');
    assert.equal(requests.pop().entry.source, `${root}next.js?mode=3`);
    location.replace('/next.js#replaced');
    assert.equal(requests.pop().entry.href, `${root}next.js#replaced`);
  }
});

test('History accepts the current file pathname without rebasing it twice', () => {
  const { location, history } = session('file:///my%20game/nested/page.js', 'file:///my%20game/');
  history.replaceState('updated', '', location.pathname + '?mode=2');
  assert.equal(history.state, 'updated');
  assert.equal(location.href, 'file:///my%20game/nested/page.js?mode=2');
});

test('Location rebases origin-relative URLs even when they begin with the content directory', () => {
  const { location, requests } = session('file:///app/main.js', 'file:///app/');
  location.assign('/app/main.js');
  assert.equal(requests.pop().entry.href, 'file:///app/app/main.js');
});
