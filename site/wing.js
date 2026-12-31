'use strict';

// Each scene is a local illustration. Commands stay plain text.
for (const demo of document.querySelectorAll('[data-demo]')) {
  const steps = demo.querySelectorAll('.step');
  const controls = demo.querySelector('.controls');
  const button = controls.querySelector('button');
  const labels = button.dataset.labels.split('|');
  let index = 0;
  function render() {
    demo.dataset.step = index + 1;
    steps.forEach((step, i) => { step.hidden = i !== index; });
    controls.querySelector('span').textContent = `Step ${index + 1}/${steps.length}`;
    button.textContent = labels[index];
  }
  button.addEventListener('click', () => {
    index = (index + 1) % steps.length;
    render();
  });
  render();
  controls.hidden = false;
}

const message = document.querySelector('.message');
let messageTimer;
function announce(button, content, duration = 4200) {
  clearTimeout(messageTimer);
  message.classList.remove('above');
  message.replaceChildren(content);
  if (button.getBoundingClientRect().bottom >= message.getBoundingClientRect().top) {
    message.classList.add('above');
  }
  messageTimer = setTimeout(() => { message.textContent = ''; }, duration);
}

for (const button of document.querySelectorAll('.copy')) {
  const code = button.closest('section').querySelector('.command code');
  const label = button.querySelector('span');
  const icon = button.querySelector('use');
  let reset;
  button.addEventListener('click', async () => {
    clearTimeout(reset);
    label.textContent = 'Copy install';
    icon.setAttribute('href', '#copy');
    try {
      await navigator.clipboard.writeText(code.textContent);
      label.textContent = 'Copied';
      icon.setAttribute('href', '#tick');
      const hint = document.querySelector('#first-run').cloneNode(true);
      hint.removeAttribute('id');
      hint.prepend('Copied. ');
      announce(button, hint, 8000);
      reset = setTimeout(() => {
        label.textContent = 'Copy install';
        icon.setAttribute('href', '#copy');
      }, 2200);
    } catch {
      const range = document.createRange();
      range.selectNodeContents(code);
      const selection = window.getSelection();
      selection.removeAllRanges();
      selection.addRange(range);
      announce(button, 'Command selected. Use your device’s Copy action.');
    }
  });
  button.hidden = false;
}

const header = document.querySelector('header');
function syncHeader() { header.classList.toggle('scrolled', window.scrollY > 12); }
window.addEventListener('scroll', syncHeader, { passive: true });
syncHeader();

// Paint directly on the illustration's pixel grid. Each small bird has a
// downstroke, a bent return stroke and a glide, with a slightly different phase.
const sky = document.querySelector('#embers').getContext('2d');
const swift = document.querySelector('.swift');
const flock = document.querySelector('#team').getContext('2d');
const tau = Math.PI * 2;
function bird(ctx, x, y, size, phase) {
  const flap = Math.sin(phase) * .67 + .33;
  const bend = Math.cos(phase) * .27;
  ctx.save();
  ctx.translate(Math.round(x), Math.round(y));
  ctx.scale(size, size);
  ctx.rotate(-.22);
  ctx.beginPath();
  ctx.moveTo(-11, 2);
  ctx.lineTo(-1, -1);
  ctx.quadraticCurveTo(-3, -4 * flap, -10, -8 * flap + 3 * bend);
  ctx.quadraticCurveTo(-2, -6 * flap - 1, 1, -1);
  ctx.quadraticCurveTo(4, -5 * flap - 2, 12, -6 * flap + 2 * bend);
  ctx.quadraticCurveTo(7, -4 * flap, 4, -1);
  ctx.lineTo(7, -.6);
  ctx.lineTo(9, 0);
  ctx.quadraticCurveTo(3, 2, -4, 1);
  ctx.lineTo(-9, 4);
  ctx.lineTo(-6, 1.5);
  ctx.closePath();
  ctx.fillStyle = '#100b11';
  ctx.strokeStyle = '#ff8548';
  ctx.lineWidth = size < 1.2 ? 1.15 : .8;
  ctx.stroke();
  ctx.fill();
  ctx.restore();
}

const companions = [
  [508, 243, .83], [536, 218, 1.15], [560, 235, .63],
  [883, 219, .76], [904, 195, 1.03],
];
const embers = Array.from({ length: 78 }, (_, i) => ({
  x: (i * 119) % 431,
  y: (i * 61) % 155,
  size: i % 11 === 0 ? 2 : 1,
}));
function drawHero(t) {
  sky.clearRect(0, 0, 960, 540);
  swift.style.transform = `translateY(${Math.sin(t * 1.07) * .9}%)`;
  for (const { x, y, size } of embers) {
    const u = (x + t * (6 + x % 7)) % 431;
    const v = (y + t * 4) % 155;
    const brightness = Math.sin(Math.PI * u / 431) * Math.sin(Math.PI * v / 155);
    sky.fillStyle = `rgba(255, ${130 + x % 98}, 91, ${brightness})`;
    sky.fillRect(903 - Math.round(u), 435 - Math.round(v), size, size);
  }
  for (const [x, y, size] of companions) {
    const phase = t * 3 + x;
    bird(sky, x + Math.sin(phase / 9) * 8, y + Math.cos(phase / 6) * 4, size, phase);
  }
}

const formation = [
  [411, 127], [366, 105], [356, 148], [320, 79], [315, 172],
  [264, 65], [265, 185], [240, 112], [222, 158], [216, 212],
  [175, 74], [165, 135], [142, 182], [149, 237], [111, 100],
  [81, 135], [86, 209], [69, 257], [30, 174], [32, 87],
];
function drawTeam(t) {
  flock.clearRect(0, 0, 480, 300);
  formation.forEach(([x, y], i) => {
    const phase = i * 8.1 + t * (3 + i % 3 * .17);
    bird(flock, x + Math.sin(phase / 8) * 7, y + Math.cos(phase / 5) * 7, 1.85 - i * .053, phase);
  });
}

// No continuous work when paused, offscreen, or in a background tab.
const motion = document.querySelector('.motion');
const reduced = matchMedia('(prefers-reduced-motion: reduce)');
const visible = new Set();
let moving = !reduced.matches;
let time = 0;
let frame;
let previous;
function animate(now) {
  if (now - previous >= 1000 / 24) {
    time += Math.min(now - previous, 100) / 1000;
    previous = now;
    for (const draw of visible) draw(time);
  }
  frame = requestAnimationFrame(animate);
}
function refresh() {
  cancelAnimationFrame(frame);
  if (moving && !document.hidden && visible.size) {
    previous = performance.now();
    frame = requestAnimationFrame(animate);
  }
}
function setMotion(enabled) {
  moving = enabled;
  motion.title = enabled ? 'Pause motion' : 'Play motion';
  motion.setAttribute('aria-label', motion.title);
  motion.querySelector('use').setAttribute('href', enabled ? '#pause' : '#play');
  document.documentElement.classList.toggle('moving', enabled);
  refresh();
}
for (const [canvas, draw] of [[sky.canvas, drawHero], [flock.canvas, drawTeam]]) {
  draw(time);
  new IntersectionObserver(([entry]) => {
    if (entry.isIntersecting) visible.add(draw);
    else visible.delete(draw);
    refresh();
  }).observe(canvas);
}
motion.addEventListener('click', () => setMotion(!moving));
reduced.addEventListener('change', () => setMotion(!reduced.matches));
document.addEventListener('visibilitychange', refresh);
setMotion(moving);
motion.hidden = false;
