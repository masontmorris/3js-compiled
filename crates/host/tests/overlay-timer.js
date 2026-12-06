// A frame callback turns the panel red and sets a timer that turns it green. The frame that ran the
// callback must show red: the timer's change belongs to the next frame, with the commands it records.
document.body.innerHTML = '<div id="hud" style="position:fixed;left:0;top:0;width:16px;height:16px;background:blue"></div>';
const hud = document.getElementById('hud');
let frames = 0;
function frame() {
  frames++;
  if (frames === 2) {
    hud.style.background = 'red';
    setTimeout(() => { hud.style.background = 'green'; }, 0);
  }
  requestAnimationFrame(frame);
}
requestAnimationFrame(frame);
