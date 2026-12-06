// An 8 by 8 RGBA gradient, drawn as both a background image and an image.
const gradient = 'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAgAAAAICAYAAADED76LAAAAn0lEQVR42hXOAQ3DUAhFUTRMAxqq4Xmohqfha0BDPaChGtAwD3cMEkLIgRARQcYHReK4qBAdNxOGOETkh8xEeeEUlTedZvJA1gIlqQtJWDcl0zqMCvQs8EVayDe2KR/axfgB94LSXrpRGdehquh6mGqod0HfZBv12YWi+qG7mX6hZ8GYnIOm8DzU9M5fZgbmu4BDUoiHfW+7d+tsfvnHD3xanxJUnQdmAAAAAElFTkSuQmCC';

// Two scrollports with fractional edges and content taller than the port. A small indicator behind each
// one changes colour without changing the overlay's pixels, which dirties a rectangle that crosses the
// anti-aliased clip edge and only partly covers the scroll-clipped gradient and image.
document.body.innerHTML = `<canvas></canvas>
  <div id="blink-a" style="position:fixed;left:50px;top:60px;width:16px;height:16px;background:red"></div>
  <div id="port-gradient" style="position:fixed;left:36.3px;top:24.7px;width:72.6px;height:44.4px;overflow:auto">
    <div id="gradient" style="width:72.6px;height:64px;background-image:url(${gradient});background-size:100% 100%"></div>
  </div>
  <div id="blink-b" style="position:fixed;left:130px;top:60px;width:16px;height:16px;background:red"></div>
  <div id="port-image" style="position:fixed;left:116.3px;top:24.7px;width:72.6px;height:44.4px;overflow:auto">
    <img id="image" width="8" height="8" style="width:72.6px;height:64px" src="${gradient}">
  </div>`;
const blinkA = document.getElementById('blink-a');
const blinkB = document.getElementById('blink-b');
addEventListener('patch', () => {
  const red = blinkA.style.background === 'red';
  blinkA.style.background = red ? 'blue' : 'red';
  blinkB.style.background = red ? 'blue' : 'red';
});
