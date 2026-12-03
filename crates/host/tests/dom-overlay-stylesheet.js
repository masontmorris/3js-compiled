htmlScriptOrder.push('external:start');
const font = new FontFace('Hud', 'url(../../../examples/canvas2d/fonts/Nunito-wght.ttf)');
document.fonts.add(await font.load());
const canvas = document.querySelector('canvas');
const hud = document.querySelector('#hud');
globalThis.overlayClicks = [];
hud.addEventListener('click', event => overlayClicks.push(`${event.target.localName}:${event.offsetX}:${event.isTrusted}`));
canvas.addEventListener('click', () => overlayClicks.push('canvas'));
htmlScriptOrder.push('external:end');
