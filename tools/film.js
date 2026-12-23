// Films the panel of Blackglass Companion with Edge, frame by frame.
// Usage: node film.js <empty folder>
const fs = require('fs'), path = require('path'), { spawn } = require('child_process');
const out = path.resolve(process.argv[2]), ui = path.join(__dirname, '../companion/ui');
const wait = ms => new Promise(done => setTimeout(done, ms));
const FRAMES = 330;

// The clock is ours: timers and animations advance by exactly one frame per picture
const clock = `(() => {
  let now = 0, id = 0; const jobs = new Map(), seen = new WeakMap();
  window.setTimeout = (job, delay = 0) => { jobs.set(++id, [now + delay, job]); return id; };
  window.clearTimeout = key => jobs.delete(key);
  Date.now = () => 1e12 + now;
  window.tick = step => {
    now += step;
    for (const [key, [at, job]] of [...jobs]) if (at <= now) { jobs.delete(key); job(); }
    for (const animation of document.getAnimations()) {
      if (!seen.has(animation)) { animation.pause(); seen.set(animation, 0); animation.currentTime = 0; continue; }
      const time = seen.get(animation) + step, end = animation.effect.getComputedTiming().endTime;
      seen.set(animation, time);
      if (time >= end) animation.finish(); else animation.currentTime = time;
    }
  };
})();`;
const panel = fs.readFileSync(ui + '/panel.html', 'utf8').replace('<script>', '<script>' + clock);
const icon = 'data:image/x-icon;base64,' + fs.readFileSync(ui + '/tray.ico').toString('base64');
const page = `<!doctype html><meta charset="utf-8"><style>
* { margin: 0; box-sizing: border-box } body { width: 900px; height: 720px; overflow: hidden; background: linear-gradient(135deg, #0d2430, #1f5a63 55%, #5c9a83); font: 12px "Segoe UI"; color: #e8eeed }
svg { position: absolute; inset: 0 } .bar { position: absolute; left: 0; right: 0; bottom: 0; height: 44px; background: #0e161aee }
.app { position: absolute; bottom: 13px; width: 18px; height: 18px; border-radius: 5px } .tray { position: absolute; right: 96px; bottom: 8px; width: 28px; height: 28px; border-radius: 6px; display: grid; place-items: center }
.tray img { width: 18px } .time { position: absolute; right: 16px; bottom: 7px; text-align: right; line-height: 15px }
iframe { position: absolute; right: 12px; bottom: 56px; width: 400px; height: 612px; border: 1px solid #28323e; border-radius: 9px; box-shadow: 0 18px 50px #0009; background: #05080a }
.arrow { position: absolute; width: 22px; z-index: 9 } .ring { position: absolute; border: 2px solid #a9f2d8; border-radius: 50%; translate: -50% -50% }
</style><svg viewBox="0 0 900 720" preserveAspectRatio="none"><path d="M0 470C150 400 280 420 430 480S720 560 900 440V720H0Z" fill="#0d3a40" opacity=".75"/><path d="M0 560C200 520 330 600 520 580S780 500 900 560V720H0Z" fill="#0a2a30" opacity=".85"/></svg>
<iframe id="f"></iframe><div class="bar">${['#a9f2d8', '#7fb2ff', '#e8eeed', '#ffb454', '#c89bff'].map((c, i) => `<i class="app" style="left:${24 + i * 34}px;background:${c}"></i>`).join('')}<div class="tray" id="tray"><img src="${icon}"></div><div class="time">21:04<br>14/03</div></div>
<div class="ring" id="ring"></div><svg class="arrow" id="arrow" viewBox="-1 -1 15 22" style="inset:auto"><path d="M0 0V17L4.200 13.200 7 19.600 9.900 18.300 7.100 12.100H12.600Z" fill="#fff" stroke="#000" stroke-width="1.200" stroke-linejoin="round"/></svg>`;

// Runs in the page
function direct(source) {
  const frame = document.getElementById('f'), $ = id => document.getElementById(id);
  const base = { language: 'en', pc: 'Gaming PC', engine: 'running', mac: null, mic: false, micApp: 'Discord', cable: true, camera: false, game: false, address: '192.168.1.20', macs: [], access: 'ok', pending: null, pairing: 'idle', version: '1.0' };
  const ease = t => { t = Math.min(1, Math.max(0, t)); return t * t * t * (t * (6 * t - 15) + 10); };
  const spring = t => t <= 0 ? 0 : 1 - Math.exp(-7 * t) * Math.cos(6 * t);
  const path = [[0, 520, 420], [26, 787, 696], [70, 787, 696], [100, 440, 560], [330, 440, 560]];
  let state = base;
  window.film = i => {
    const inside = frame.contentWindow, set = change => inside.show(state = { ...state, ...change });
    if (i === 0) set({});
    if (i === 78) set({ pending: 'MacBook Air' });
    [[122, '4'], [131, '0'], [140, '7'], [149, '1']].forEach(([at, digit]) => { if (i === at) { const field = inside.document.getElementById('digits'); field.focus(); field.value += digit; field.oninput(); } });
    if (i === 150) set({ pairing: 'busy' });
    if (i === 172) set({ pairing: 'done', pending: null, macs: [{ id: '1', name: 'MacBook Air' }] });
    if (i === 252) set({ pairing: 'idle', mac: 'MacBook Air' });
    if (i === 285) set({ mic: true });
    inside.tick(1000 / 30);
    const at = path.findLastIndex(p => p[0] <= i), from = path[at], to = path[at + 1] || from, t = ease((i - from[0]) / Math.max(1, to[0] - from[0]));
    const x = from[1] + (to[1] - from[1]) * t, y = from[2] + (to[2] - from[2]) * t;
    Object.assign($('arrow').style, { left: x + 'px', top: y + 'px' });
    const click = (i - 32) / 13;
    Object.assign($('ring').style, { left: x + 'px', top: y + 'px', opacity: click > 0 && click < 1 ? 1 - click : 0, width: 12 + click * 34 + 'px', height: 12 + click * 34 + 'px' });
    $('tray').style.background = i > 22 && i < 74 ? '#ffffff1f' : '';
    const open = (i - 35) / 30, away = Math.min(Math.max((i - 318) / 10, 0), 1);
    Object.assign(frame.style, { opacity: Math.min(Math.max(open * 5, 0), 1) * (1 - away), transform: `translateY(${(1 - spring(open)) * 60 + away * 24}px)` });
  };
  return new Promise(done => { frame.onload = () => done(1); frame.srcdoc = source; });
}

(async () => {
  const edge = spawn('C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe', ['--headless=new', '--hide-scrollbars', '--remote-debugging-port=9334', `--user-data-dir=${out}/edge`, '--window-size=900,820', 'about:blank']);
  let tab;
  for (let i = 0; i < 50 && !tab; i++) { try { tab = (await (await fetch('http://127.0.0.1:9334/json')).json()).find(x => x.type === 'page'); } catch {} await wait(200); }
  const socket = new WebSocket(tab.webSocketDebuggerUrl), waiting = {}; let id = 0;
  await new Promise(done => socket.onopen = done);
  socket.onmessage = event => { const answer = JSON.parse(event.data); waiting[answer.id]?.(answer.result || answer.error); };
  const call = (method, params = {}) => new Promise(done => { waiting[++id] = done; socket.send(JSON.stringify({ id, method, params })); });
  const run = async expression => { const { exceptionDetails } = await call('Runtime.evaluate', { expression, awaitPromise: true }); if (exceptionDetails) console.log(exceptionDetails.exception?.description || exceptionDetails.text); };
  await call('Emulation.setDeviceMetricsOverride', { width: 900, height: 720, deviceScaleFactor: 1.25, mobile: false });
  await call('Page.setDocumentContent', { frameId: (await call('Page.getFrameTree')).frameTree.frame.id, html: page });
  await wait(500); // the new page replaces the empty one
  await run(`(${direct})(${JSON.stringify(panel)})`);
  while ((await call('Runtime.evaluate', { expression: `!!document.getElementById('f').contentWindow.tick && !!window.film` })).result?.value !== true) await wait(100);
  for (let i = 0; i < FRAMES; i++) {
    await run(`film(${i})`);
    let data;
    while (!data) data = (await call('Page.captureScreenshot', { format: 'jpeg', quality: 96, optimizeForSpeed: true })).data;
    fs.writeFileSync(`${out}/${String(i).padStart(4, '0')}.jpg`, Buffer.from(data, 'base64'));
  }
  await call('Browser.close');
  process.exit();
})();
