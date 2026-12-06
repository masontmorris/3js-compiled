// A 4 by 3 PNG of opaque red, half-transparent green, blue and yellow pixels.
const stripes = 'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAQAAAADCAYAAAC09K7GAAAAIklEQVR4AQ3BgQHAIADDIHr59PJMEMmhR5NjfTXG6BljuT8c2xL4yCuFBgAAAABJRU5ErkJggg==';
const font = new FontFace('Hud', 'url(../../../examples/canvas2d/fonts/Nunito-wght.ttf)');
document.fonts.add(await font.load());

// A HUD with what makes a partial repaint hard: text that paints outside its box, translucent boxes that
// overlap each other and the text, and a scrollport that clips its content.
document.body.innerHTML = `<canvas></canvas>
  <div id="panel" style="position:fixed;left:4px;top:4px;width:150px;height:44px;background:rgba(32,64,96,.6);
                          border:3px solid rgba(255,0,0,.5)"></div>
  <div id="timer" style="position:fixed;left:170px;bottom:6px;width:120px;height:30px;font:36px Hud;color:white">00:14.832</div>
  <div id="speed" style="position:fixed;right:4px;bottom:4px;width:60px;height:30px;font:italic 20px serif;color:#0f0">128</div>
  <div id="records" style="position:fixed;left:8px;top:52px;width:80px;font:16px serif;color:yellow">Lap 3</div>
  <div id="port" style="position:fixed;left:100.5px;top:50.25px;width:60px;height:30px;overflow:auto;background:rgba(0,255,255,.3)">
    <div id="row" style="height:24px;font:18px serif;color:#fff">gjpqy ÁÉ</div>
    <div style="height:40px;background:blue"></div>
  </div>
  <div id="wide" style="position:fixed;left:200px;top:60px;width:30px;height:12px;font:14px serif;color:white">A long name overflows</div>
  <div id="emoji" style="position:fixed;right:10px;top:8px;font:24px serif;color:white">1st</div>
  <img id="icon" style="position:fixed;left:150.5px;top:92px;width:44px;height:30px" width="4" src="${stripes}">
  <div id="ghost" style="display:none;font:20px serif;color:red">hidden</div>`;
const byId = id => document.getElementById(id);
const [panel, timer, speed, records, port, row, wide, emoji, ghost, icon] =
  ['panel', 'timer', 'speed', 'records', 'port', 'row', 'wide', 'emoji', 'ghost', 'icon'].map(byId);
const body = document.body;

let n = 0;
const times = ['00:14.832', '00:14.849', '00:14.999', '0:00.000', '1:23.456', '9:59.999', '00:00.0'];
const changes = [
  () => { timer.textContent = times[n++ % times.length]; },
  () => { speed.textContent = `${120 + n++ % 9}`; },
  () => { records.textContent = ['Lap 3', 'Lap 4/12, best 0:31.207', 'WORLD RECORD'][n++ % 3]; },
  () => { port.scrollTop = (n++ % 3) * 14; },
  () => { row.textContent = ['gjpqy ÁÉ', 'flat', 'ÆŒ Œ'][n++ % 3]; },
  () => { panel.style.left = `${4 + (n++ % 6) * 9}px`; },
  () => { panel.style.top = `${(n++ % 3) * 30}px`; },
  () => { panel.style.background = `rgba(${n * 8 % 255},64,96,${(3 + n++ % 6) / 10})`; },
  () => { panel.style.borderWidth = `${n++ % 5}px`; },
  () => { panel.style.borderColor = ['rgba(255,0,0,.5)', 'lime', 'transparent'][n++ % 3]; },
  () => { timer.style.fontSize = `${22 + (n++ % 3) * 8}px`; },
  () => { timer.style.fontStyle = n++ % 2 ? 'italic' : 'normal'; },
  () => { timer.style.color = ['#fff', '#4cf', 'rgba(255,255,0,.7)'][n++ % 3]; },
  () => { timer.style.display = n++ % 4 ? '' : 'none'; },
  () => { speed.style.opacity = n++ % 2 ? '0' : ''; },
  () => { wide.textContent = ['A long name overflows', 'g', 'Édé qi'][n++ % 3]; },
  () => { wide.style.width = `${30 + (n++ % 3) * 40}px`; },
  () => { emoji.textContent = ['1st', '🏁 Lap', '😀 ok'][n++ % 3]; },
  () => { emoji.style.fontSize = `${12 + (n++ % 4) * 10}px`; },
  () => { ghost.textContent = `changed while hidden ${n++}`; },
  () => { records.style.zIndex = String(n++ % 3); },
  () => { port.style.overflow = n++ % 2 ? 'hidden' : 'visible'; },
  () => { if (n++ % 2) speed.remove(); else body.append(speed); },
  () => { speed.style.zIndex = String(n++ % 2 * 7); },
  () => { panel.style.right = n++ % 2 ? '2px' : ''; },
  () => { icon.style.left = `${150.5 + (n++ % 4) * 3}px`; },
  () => { icon.style.objectFit = ['fill', 'contain', 'cover', 'none'][n++ % 4]; },
  () => { icon.style.display = n++ % 3 ? '' : 'none'; },
  () => { row.style.color = ['#fff', '#123456', 'rgba(0,0,0,.5)'][n++ % 3]; },
];
addEventListener('patch', event => changes[event.step % changes.length]());
