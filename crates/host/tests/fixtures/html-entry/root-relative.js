globalThis.rootRelativeColors = ['dynamic', 'hud']
  .map(id => getComputedStyle(document.getElementById(id)).color).join(',');

const link = document.createElement('link');
link.rel = 'stylesheet';
link.href = '/dynamic.css';
await new Promise(resolve => {
  const done = event => {
    globalThis.rootRelativeLinkEvent = event.type;
    resolve();
  };
  link.addEventListener('load', done);
  link.addEventListener('error', done);
  document.head.append(link);
});
