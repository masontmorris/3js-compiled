const font = new FontFace('Hud', 'url(../../../examples/canvas2d/fonts/Nunito-wght.ttf)');
document.fonts.add(await font.load());

// A HUD whose panel declares a CSS transition and an infinite CSS animation, and whose lamp declares an
// infinite animation. `start` adds the class a browser would transition from, `tick` keeps the timer
// running, and `animate` moves the lamp for 30 frames from a script, the way an animation runs in a game.
document.head.innerHTML = `<style>
  #panel { transition: background-color 120ms linear, left 120ms; animation: panel-pulse 1s ease-in-out infinite; }
  #lamp { animation: lamp-blink 500ms steps(2, end) infinite; }
  #panel { position: fixed; left: 4px; top: 4px; width: 150px; height: 44px;
          background: rgba(32,64,96,.6); border: 3px solid rgba(255,0,0,.5); }
  #panel.on { background: teal; left: 30px; }
  @keyframes panel-pulse { 50% { border-color: lime } }
  @keyframes lamp-blink { 50% { opacity: 0 } }
</style>`;
document.body.innerHTML = `<canvas></canvas>
  <div id="panel"></div>
  <div id="label" style="position:fixed;left:8px;top:52px;width:80px;font:16px serif;color:yellow">Lap 3</div>
  <div id="timer" style="position:fixed;left:170px;bottom:6px;width:120px;height:30px;font:36px Hud;color:white">00:14.832</div>
  <div id="lamp" style="position:fixed;left:0px;top:60px;width:12px;height:12px;background:red"></div>`;
const byId = id => document.getElementById(id);
const [panel, timer, lamp] = ['panel', 'timer', 'lamp'].map(byId);
const times = ['00:14.849', '00:14.999', '0:00.000', '1:23.456'];
addEventListener('start', () => panel.classList.add('on'));
addEventListener('tick', event => { timer.textContent = times[event.step % times.length]; });
addEventListener('animate', () => {
  let frame = 0;
  const step = () => {
    lamp.style.left = `${4 + frame * 4}px`;
    if (++frame < 30) requestAnimationFrame(step);
  };
  requestAnimationFrame(step);
});
