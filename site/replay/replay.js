'use strict';
const $ = s => document.querySelector(s);
$('.stage').hidden = false;
$('#trace').hidden = false;
const sample = JSON.parse($('#capture').textContent);
const { shared, bOnly, midA, files, rejoined } = sample;
const historyMessages = rejoined.messages;
const stars = JSON.parse(files.before).stars;
const hasGull = JSON.parse(files.after).gulls > 0;
const chunks = shared.filter(e => e.type === 'text').map(e => e.content);
const reduced = matchMedia('(prefers-reduced-motion: reduce)');
const steps = [
  {
    name: 'Stream', next: 'Take over in B', delay: 5000,
    caption: 'Both get the Read result and four matching text fragments.',
    source: 'A + B · WebSocket', data: shared,
    context: 'Both connections received the same events shown below, including turn_result and done. The two views show one request. Only A sent it.',
  },
  {
    name: 'Handoff', next: 'Reconnect A', delay: 3900,
    caption: 'A disconnects. B can just say “Add one.”',
    source: 'B · WebSocket', data: bOnly,
    context: 'B posted a follow-up to session one-sky through /api/session/send. A was disconnected before the send.',
  },
  {
    name: 'Rejoin', next: 'Disconnect both', delay: 4300,
    caption: 'A returns mid-turn. Its snapshot includes “Adding one.”',
    source: 'A · WebSocket snapshot', data: midA,
    context: 'A subscribed again with replay enabled. Five messages are committed. The assistant fragment is still in uncommitted. A did not receive the earlier live text frame.',
  },
  {
    name: 'Offline', next: 'Reconnect both', delay: 4500,
    caption: 'Both sockets close. Wing edits sky.json and finishes.',
    source: 'File on disk · No WebSockets', data: files,
    context: 'The script waited for both sockets to close before releasing the Edit request. It checked the file directly and waited for idle via HTTP. No client received a live edit event.',
  },
  {
    name: 'History', next: 'Replay', delay: 0,
    caption: 'Same eight messages. Same diff. One edit.',
    source: 'A + B · WebSocket snapshot', data: rejoined,
    context: 'Both clients resubscribed. Each received sync_session with the same eight messages as /api/session/get, plus a diff_content event. Missed text and done frames did not stream again.',
  },
];

const icon = d => `<svg viewBox="0 0 24 24" aria-hidden="true"><path d="${d}"/></svg>`;
const terminal = icon('M3 5h18v14H3z M7 9l3 3-3 3m6 0h4');
const unplug = icon('M9 9l-4 4v3l3 3h3l4-4m-9 3-4 4m13-7 4-4V8l-3-3h-3l-4 4m9-3 4-4M2 2l20 20');
const arrow = icon('M4 12h16m-6-6 6 6-6 6');
const replay = icon('M4 10a8.5 8.5 0 1 1 2 8M4 4v6h6');
const last = steps.length - 1;
const play = $('#play');
const modal = $('dialog');
let index = 0, part = 0, playing = false, paused = false;
let streamTimer, advanceTimer, flightTimer;

const clients = ['A', 'B'].map(id => {
  const el = document.createElement('section');
  el.className = 'client';
  el.innerHTML = `<div class="row"><h2>${terminal}Client ${id}</h2><small></small></div><div class="stream"></div>`;
  $('.terminals').append(el);
  return el;
});
const tabs = steps.map(({ name }, i) => {
  const tab = document.createElement('button');
  tab.innerHTML = `<span class="n">0${i + 1}</span>${name}`;
  tab.onclick = () => go(i);
  $('nav').append(tab);
  return tab;
});

function drawClient(el, i) {
  const off = index === 3 || (index === 1 && i === 0);
  el.classList.toggle('off', off);
  const messages = el.querySelector('.stream');
  const status = el.querySelector('small');
  if (off) {
    status.textContent = 'Disconnected';
    messages.innerHTML = unplug + '<p>Socket closed</p>';
    return;
  }
  messages.replaceChildren();
  function add(name, text) {
    const p = document.createElement('p');
    p.className = name;
    p.textContent = text;
    messages.append(p);
  }
  if (index === 0) {
    const busy = part < chunks.length;
    status.textContent = i ? 'Subscribed' : 'Sent request';
    add('prompt', historyMessages[0].content);
    add('tool', `${shared[1].tool_name} ${shared[1].tool_args.path}  ✓`);
    add(busy ? 'answer busy' : 'answer', chunks.slice(0, part).join(''));
    add('detail', busy ? `text × ${part}` : 'turn_result · done');
    return;
  }
  add('prompt', historyMessages[4].content);
  if (index === last) {
    status.textContent = 'History restored';
    add('tool', historyMessages[5].tool_calls[0].name + ' sky.json  ✓');
    add('answer', historyMessages[7].content);
    add('detail', 'sync_session · idle');
  } else {
    status.textContent = i ? 'Sent request' : 'Reconnected';
    add('answer busy', i ? bOnly[1].content : midA.uncommitted.content);
    add('detail', i ? 'text · streaming' : 'sync_session · working');
  }
}

function draw() {
  const done = index >= 3;
  const file = done ? files.after : files.before;
  const value = $('.file code');
  const gulls = document.createElement('em');
  gulls.textContent = JSON.parse(file).gulls;
  value.textContent = file.slice(0, -1 - gulls.textContent.length);
  value.append(gulls, '}');
  $('.file').classList.toggle('changed', done);
  clients.forEach(drawClient);
  const count = clients.filter(el => !el.classList.contains('off')).length;
  const working = part < chunks.length || index === 1 || index === 2;
  $('.status').textContent = `${count} ${count === 1 ? 'client' : 'clients'} · ${working ? 'working' : 'idle'}`;
}

function updatePlayback() {
  clearTimeout(advanceTimer);
  clearInterval(streamTimer);
  clearInterval(flightTimer);
  play.innerHTML = playing ? icon('M8 5v14M16 5v14') : icon('M6 4v16l14-8z');
  play.title = playing ? 'Pause' : paused ? 'Resume' : 'Play all';
  play.setAttribute('aria-label', play.title);
  if (paused) return;
  if (playing) advanceTimer = setTimeout(() => go(index + 1, true), steps[index].delay);
  if (part < chunks.length) {
    streamTimer = setInterval(() => {
      part++;
      draw();
      if (part === chunks.length) clearInterval(streamTimer);
    }, 420);
  }
  if (index >= 3 && !reduced.matches) {
    flightTimer = setInterval(() => {
      if (!document.hidden && !modal.open) {
        frame++;
        paint();
      }
      if (frame >= 55 || reduced.matches) clearInterval(flightTimer);
    }, 80);
  }
}

function go(i, run = false) {
  index = i;
  frame = 0;
  part = i === 0 && !reduced.matches ? 1 : chunks.length;
  playing = run && i < last;
  paused = false;
  tabs.forEach((tab, n) => {
    tab.classList.toggle('past', n < i);
    if (i === n) tab.setAttribute('aria-current', 'step');
    else tab.removeAttribute('aria-current');
  });
  $('#note').textContent = steps[i].caption;
  $('#next').innerHTML = steps[i].next + (i === last ? replay : arrow);
  draw();
  updatePlayback();
  paint();
}

$('#next').onclick = () => go((index + 1) % steps.length);
play.onclick = () => {
  if (!paused && !playing) return go(0, true);
  paused = playing;
  playing = !playing;
  updatePlayback();
};
$('#trace').onclick = () => {
  if (playing) {
    playing = false;
    paused = true;
    updatePlayback();
  }
  const step = steps[index];
  $('#context').textContent = step.context;
  $('#commit').textContent = sample.gateway.commit;
  $('#source').textContent = step.source;
  $('pre').textContent = JSON.stringify(step.data, null, 2);
  modal.showModal();
  $('pre').scrollTop = 0;
};
$('#close').onclick = () => modal.close();

// Paint a small pixel grid. The fixture drives the star count and the gull's arrival.
const canvas = $('canvas'), ctx = canvas.getContext('2d');
let W, H, horizon, sky, frame = 0;
function scenery() {
  W = canvas.width = Math.round(canvas.clientWidth/2);
  H = canvas.height = Math.round(canvas.clientHeight/2);
  horizon = Math.floor(H*.71);
  let seed = 808;
  const rand = () => ((seed = 48271*seed%2147483647)/2147483647);
  const gradient = (y, to, colors) => {
    const g = ctx.createLinearGradient(0, y, 0, to);
    colors.forEach(([p, c]) => g.addColorStop(p, c));
    ctx.fillStyle = g;
    ctx.fillRect(0, y, W, to-y);
  };
  const rect = (x, y, w, h, c) => {
    ctx.fillStyle = c;
    ctx.fillRect(Math.floor(x), Math.floor(y), w, h);
  };
  gradient(0, horizon, [[0, '#0a1639'], [.33, '#243976'], [.63, '#7356a3'], [.86, '#ec8294'], [1, '#ffbe87']]);
  const moonX = Math.floor(W*.78), moonY = Math.floor(H*.3), r = Math.floor(H*.124);
  const glow = ctx.createRadialGradient(moonX, moonY, 1, moonX, moonY, 4*r);
  glow.addColorStop(0, '#ffba7f60');
  glow.addColorStop(1, '#ffb89000');
  ctx.fillStyle = glow;
  ctx.fillRect(0, 0, W, H);
  for (let j = -r; j <= r; j++) {
    const s = Math.round(Math.sqrt(r*r-j*j));
    rect(moonX-s, moonY+j, 2*s+1, 1, j>r*.5?'#ffd594':'#fff5c3');
  }
  for (let i = 0; i < stars; i++) {
    let x = Math.floor(rand()*(W-6)+3), y = Math.floor(rand()*(horizon*.66-6)+3);
    if (Math.abs(x-moonX)<r+3 && Math.abs(y-moonY)<r+3) x-=3*r;
    if (i%8 === 0) {rect(x-1, y, 3, 1, '#adc9f6'); rect(x, y-1, 1, 3, '#adc9f6')}
    rect(x, y, 1, 1, ['#fffad5', '#d9e4ff', '#bfbef6'][i%3]);
  }
  for (let i = 0; i<13; i++) {
    const x = rand()*W, y = horizon*(.43+rand()*.43), l = Math.round(4+rand()*W/10);
    for (let j = 0; j<5; j++) rect(x+rand()*l, y+rand()*3, Math.ceil(l*rand()), 1, y<horizon*.58?'#b993cb44':'#ffb9aa72');
  }
  gradient(horizon, H, [[0, '#93558f'], [.34, '#454380'], [1, '#14234d']]);
  for (let i = 0; i<W*.7; i++) rect(rand()*W, horizon+rand()*(H-horizon), 1+Math.floor(rand()*9), 1, i%2?'#a4bbef36':'#18276055');
  for (let i = 0; i<65; i++) rect(moonX-5+(rand()-.5)*r*3, horizon+rand()*(H-horizon), 1+Math.floor(rand()*9), 1, rand()<.5?'#ffba8277':'#ffcbc070');
  for (let tier = 0; tier<3; tier++) {
    let h = 0;
    for (let x = 0; x<W; x++) {
      const v = x/W;
      const edge = Math.max(0, 1-v*3.7, 1-(1-v)*5);
      const sea = Math.sin(x*.084+tier*8)*2+Math.sin(x*.19)*1+Math.sin(x*.042)*4;
      h = h*.92+(rand()-.5)*1.6;
      let height = H*.14*edge+sea+h+4-tier*3;
      if (tier === 0) height = Math.max(1, height*.85);
      else if (tier === 2) height = H*.16*edge+Math.sin(v*32)*2+h-4;
      if (height>0) rect(x, horizon-height, 1, Math.ceil(height)+tier*2, ['#875383', '#463971', '#19234c'][tier]);
    }
  }
  const x = Math.round(.133*W), y = horizon-Math.round(.31*H);
  for (let i = -Math.ceil(W*.16); i <= W*.15; i++) {
    const d = i/(W*.15);
    const t = Math.floor(10*Math.exp(-d*d*4)+Math.cos(d*13)+rand()*.8-1.6);
    if (t >= 0) rect(x+i, horizon-t, 1, t+6, '#111b3b');
  }
  for (let i = 0; i<horizon-y-5; i++) {
    const s = i<9?2:3;
    rect(x-s, y+i, s*2+1, 1, i>4 && i<10?'#bd506c':'#ffddae');
    rect(x-s, y+i, 2, 1, i>4 && i<10?'#7d3a61':'#9f89a9');
  }
  rect(x-4, y, 9, 2, '#141e44');
  rect(x-2, y-4, 5, 4, '#171c3a');
  rect(x-1, y-3, 3, 3, '#fff1a2');
  rect(x-3, y-5, 7, 1, '#141d3a');
  rect(x-1, y-6, 3, 1, '#141d3a');
  rect(x, y-8, 1, 2, '#141d3a');
  rect(x-1, y+3, 1, 2, '#323361');
  rect(x, y+12, 1, 2, '#323361');
  const beam = ctx.createLinearGradient(x, 0, x+W*.25, 0);
  beam.addColorStop(0, '#fff7a5ad');
  beam.addColorStop(1, '#ffe8a500');
  ctx.fillStyle = beam;
  ctx.beginPath();
  ctx.moveTo(x+1, y-3);
  ctx.lineTo(x+W*.25, y-14);
  ctx.lineTo(x+W*.25, y+6);
  ctx.lineTo(x+1, y);
  ctx.fill();
  for (let j = 0; j<4; j++) {
    const cx = x-8-j*6, cy = horizon-10+Math.floor(rand()*4);
    rect(cx-3, cy, 6, 5, '#172044');
    rect(cx-2, cy-1, 4, 1, '#172044');
    rect(cx-1, cy+2, 1, 1, '#ffba7b');
  }
  sky = ctx.getImageData(0, 0, W, H);
  paint();
}
function paint() {
  if (!sky) return;
  ctx.putImageData(sky, 0, 0);
  if (index < 3 || !hasGull) return;
  const x = Math.round(W*.48+Math.sin(frame*.025)*W*.04), y = Math.round(H*.31+Math.sin(frame*.09)*2);
  const size = H >= 93 && W>310?2:1;
  ctx.save();
  ctx.translate(x, y);
  ctx.scale(size, size);
  const wing = Math.round(Math.sin(frame*.2)*3);
  const path = (color, d) => { ctx.fillStyle = color; ctx.fill(new Path2D(d)); };
  // Rasterize each row of the swept wings on the same grid as the horizon.
  for (let i = 0; i <= 15; i++) {
    const dy = Math.floor(-Math.sin(i/15*1.65)*(7+wing)+i*.15);
    ctx.fillStyle = i>12?'#395484':'#9dbde4';
    ctx.fillRect(1+Math.floor(i*.58), dy, 2, Math.max(1, 6-Math.floor(i/3)));
  }
  path('#eef8ff', 'M-15 3h9v-1h9v-2h4v-2h5v1h2v4h-2v1H8v2H4v1h-9V6h-5v1h-6V6h2z');
  path('#b0cfe6', 'M-5 6H4V5h4v1H4v1h-9z');
  path('#ffbe58', 'M14 1h4v2h-4z');
  path('#0f204a', 'M11 0h1v1h-1z');
  for (let i = 0; i <= 15; i++) {
    const dy = Math.floor(2-Math.sin(i/15*1.65)*(12+wing)+i*.16);
    ctx.fillStyle = i>13?'#24406c':'#fffdf4';
    ctx.fillRect(1-i, dy, 2, Math.max(2, 5-Math.floor(i/4)));
  }
  ctx.restore();
}
new ResizeObserver(scenery).observe(canvas);
go(0);
