const font = new FontFace('Hud', 'url(../../../examples/canvas2d/fonts/Nunito-wght.ttf)');
document.fonts.add(await font.load());

document.body.innerHTML = `<canvas></canvas>
  <section style="position:fixed;left:8px;top:8px;width:64px;height:32px;display:flex;gap:6px;
                  border:2px solid red;padding:4px;background:#204060;color:white;font-family:Hud;font-size:14px">
    <div style="width:24px;height:16px;background:green"></div>
    <button style="width:24px;height:16px;background:blue">Hi</button>
    <span style="position:absolute;right:2px;bottom:2px;width:8px;height:8px;background:yellow"></span>
  </section>
  <div style="position:absolute;right:1px;bottom:1px;width:8px;height:12px;background:rgba(255,0,0,0.5)"></div>`;

const [canvas, hud, tint] = document.body.children;
globalThis.overlayClicks = [];
hud.addEventListener('click', event => overlayClicks.push(`${event.target.localName}:${event.offsetX}:${event.isTrusted}`));
canvas.addEventListener('click', () => overlayClicks.push('canvas'));
addEventListener('hide-hud', () => { hud.remove(); tint.remove(); });
