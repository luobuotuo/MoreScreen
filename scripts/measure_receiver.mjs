// 接收端上屏节奏实测（2026-12-18 第三轮）。
//
// 宿主侧探针（verify_pacer_beat）已证明发送节奏均匀（间隔标准差 0.35ms、
// 空拍 1.4%），但真机"只看不控制"时光标仍晃 → 抖动必在接收端或网络。
// 本脚本用本机 Edge（无头）+ CDP 量三件事：
//   ① requestVideoFrameCallback 上屏间隔分布（真正渲染到屏幕的节奏）
//   ② inbound-rtp 的 framesDropped / jitterBufferDelay / framesDecoded
//   ③ RTT（回环应接近 0，用于把"网络抖动"与"接收端抖动"分开）
//
// **对照组是必须的**：无头浏览器没有真实 vsync，合成器调度本身就可能不均匀。
// 因此脚本支持播放本地 CFR 视频（`--control <file:///...mp4>`），
// 只有当对照组均匀、而 WebRTC 流不均匀时，结论才成立。
// 同时记录 rVFC 的 presentationTime / mediaTime，区分"流时间不均"与"合成器调度不均"。
//
// 运行：
//   node scripts/measure_receiver.mjs                       # 测 WebRTC 接收端
//   node scripts/measure_receiver.mjs --control file:///x.mp4   # 对照组

import { spawn } from 'node:child_process';
import { mkdtempSync, rmSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';

const EDGE = 'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe';
const PORT = 9333;
const argv = process.argv.slice(2);
const controlIdx = argv.indexOf('--control');
const CONTROL = controlIdx >= 0 ? argv[controlIdx + 1] : null;
const URL = CONTROL || argv.find((a) => !a.startsWith('--') && a !== CONTROL) || 'http://127.0.0.1:8788/webrtc.html?noe2e=1';
const MEASURE_MS = 12000;
const SETTLE_MS = 4000;

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const profile = mkdtempSync(path.join(os.tmpdir(), 'rs-edge-'));

const proc = spawn(
  EDGE,
  [
    '--headless=new',
    `--remote-debugging-port=${PORT}`,
    `--user-data-dir=${profile}`,
    '--no-first-run',
    '--autoplay-policy=no-user-gesture-required',
    '--disable-background-timer-throttling',
    '--disable-renderer-backgrounding',
    '--disable-backgrounding-occluded-windows',
    '--allow-file-access-from-files',
    URL,
  ],
  { stdio: 'ignore' }
);

async function target() {
  for (let i = 0; i < 80; i++) {
    try {
      const r = await fetch(`http://127.0.0.1:${PORT}/json`);
      const list = await r.json();
      const p = list.find((x) => x.type === 'page');
      if (p) return p.webSocketDebuggerUrl;
    } catch {}
    await sleep(250);
  }
  throw new Error('未取得 Edge 调试目标');
}

function cdp(wsUrl) {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(wsUrl);
    let id = 0;
    const pending = new Map();
    ws.onopen = () =>
      resolve({
        send(method, params = {}) {
          const myId = ++id;
          ws.send(JSON.stringify({ id: myId, method, params }));
          return new Promise((res, rej) => pending.set(myId, { res, rej }));
        },
        close: () => ws.close(),
      });
    ws.onerror = (e) => reject(new Error('CDP 连接失败: ' + (e.message || 'unknown')));
    ws.onmessage = (ev) => {
      const msg = JSON.parse(ev.data);
      if (msg.id && pending.has(msg.id)) {
        const { res, rej } = pending.get(msg.id);
        pending.delete(msg.id);
        msg.error ? rej(new Error(JSON.stringify(msg.error))) : res(msg.result);
      }
    };
  });
}

// 页面内执行。WebRTC 模式点「开始接收」；对照组直接插一个 <video> 循环播放。
const PAGE_JS = `(async () => {
  const sleep = (ms) => new Promise(r => setTimeout(r, ms));
  const CONTROL = ${JSON.stringify(CONTROL)};
  let v = document.querySelector('video');
  if (!v) {
    for (let i = 0; i < 60; i++) {
      await sleep(250);
      v = document.querySelector('video');
      if (v) break;
    }
  }
  if (!v) return JSON.stringify({ error: '页面里没有 video 元素（可能选错了标签页）' });
  if (CONTROL) {
    document.body.innerHTML = '';
    v = document.createElement('video');
    v.src = CONTROL;
    v.muted = true;
    v.loop = true;
    v.autoplay = true;
    v.playsInline = true;
    v.style.cssText = 'position:fixed;left:0;top:0;width:1280px;height:720px';
    document.body.appendChild(v);
    try { await v.play(); } catch (e) {}
  } else {
    for (let i = 0; i < 40; i++) {
      const b = document.getElementById('start');
      if (b) { b.click(); break; }
      await sleep(250);
    }
  }
  for (let i = 0; i < 60; i++) {
    if (v.videoWidth > 0 && v.readyState >= 2) break;
    await sleep(500);
  }
  await sleep(${SETTLE_MS});

  const pcRef = (!CONTROL && typeof pc !== 'undefined') ? pc : (window.pc || null);
  async function grab() {
    if (!pcRef) return null;
    const s = await pcRef.getStats();
    const out = {};
    s.forEach(r => {
      if (r.type === 'inbound-rtp' && r.kind === 'video') {
        out.framesReceived = r.framesReceived;
        out.framesDecoded = r.framesDecoded;
        out.framesDropped = r.framesDropped;
        out.jitterBufferDelay = r.jitterBufferDelay;
        out.jitterBufferEmittedCount = r.jitterBufferEmittedCount;
        out.jitter = r.jitter;
        out.packetsLost = r.packetsLost;
        out.packetsReceived = r.packetsReceived;
      }
      if (r.type === 'candidate-pair' && r.state === 'succeeded') {
        out.rtt = r.currentRoundTripTime;
      }
    });
    return out;
  }

  const before = await grab();
  const rec = { now: [], pt: [], mt: [], edt: [] };
  let stop = false;
  const cb = (now, meta) => {
    rec.now.push(now);
    if (meta) {
      if (meta.presentationTime) rec.pt.push(meta.presentationTime);
      if (meta.mediaTime !== undefined) rec.mt.push(meta.mediaTime * 1000);
      if (meta.expectedDisplayTime) rec.edt.push(meta.expectedDisplayTime);
    }
    if (!stop) v.requestVideoFrameCallback(cb);
  };
  v.requestVideoFrameCallback(cb);
  const t0 = performance.now();
  await sleep(${MEASURE_MS});
  stop = true;
  const after = await grab();
  const logEl = document.getElementById('log');
  return JSON.stringify({
    video: { w: v.videoWidth, h: v.videoHeight, currentTime: v.currentTime },
    elapsedMs: performance.now() - t0,
    rec,
    before,
    after,
    pcFound: !!pcRef,
    logTail: logEl ? (logEl.innerText || '').split('\\n') : [],
  });
})()`;

function stats(v) {
  if (!v || v.length < 2) return null;
  const iv = [];
  for (let i = 1; i < v.length; i++) iv.push(v[i] - v[i - 1]);
  const m = iv.reduce((a, b) => a + b, 0) / iv.length;
  const sd = Math.sqrt(iv.reduce((a, b) => a + (b - m) * (b - m), 0) / iv.length);
  const s = [...iv].sort((a, b) => a - b);
  return {
    n: v.length,
    mean: +m.toFixed(2),
    sd: +sd.toFixed(2),
    sdPct: +((sd / m) * 100).toFixed(1),
    min: +s[0].toFixed(2),
    p50: +s[Math.floor(s.length / 2)].toFixed(2),
    p95: +s[Math.floor(s.length * 0.95)].toFixed(2),
    max: +s[s.length - 1].toFixed(2),
    over50: iv.filter((x) => x > 50).length,
    over80: iv.filter((x) => x > 80).length,
    under15: iv.filter((x) => x < 15).length,
  };
}

function line(name, s) {
  if (!s) {
    console.log(`${name}: 无样本`);
    return;
  }
  console.log(`${name}（n=${s.n}）`);
  console.log(`    均值 ${s.mean}ms  标准差 ${s.sd}ms（${s.sdPct}%）  最小 ${s.min}  p50 ${s.p50}  p95 ${s.p95}  最大 ${s.max}`);
  console.log(`    >50ms ${s.over50} 次   >80ms ${s.over80} 次   <15ms ${s.under15} 次`);
}

let exitCode = 0;
try {
  const ws = await cdp(await target());
  await ws.send('Runtime.enable');
  const r = await ws.send('Runtime.evaluate', {
    expression: PAGE_JS,
    awaitPromise: true,
    returnByValue: true,
  });
  if (r.exceptionDetails) {
    throw new Error('页面执行异常: ' + JSON.stringify(r.exceptionDetails).slice(0, 600));
  }
  const d = JSON.parse(r.result.value);
  if (d.error) throw new Error(d.error);

  const nowS = stats(d.rec.now);
  const fps = nowS ? +((nowS.n / d.elapsedMs) * 1000).toFixed(2) : 0;
  console.log(CONTROL ? '=== 对照组：本地 CFR 视频 ===' : '=== 接收端上屏节奏实测（WebRTC） ===');
  console.log(`来源: ${URL}`);
  console.log(`视频: ${d.video.w}x${d.video.h}  测量 ${(d.elapsedMs / 1000).toFixed(1)}s  上屏 ${d.rec.now.length} 帧  实测 ${fps} fps  getStats: ${d.pcFound}`);
  line('回调时刻 now 间隔', nowS);
  line('presentationTime 间隔', stats(d.rec.pt));
  line('mediaTime 间隔（流内时间）', stats(d.rec.mt));
  line('expectedDisplayTime 间隔', stats(d.rec.edt));

  if (d.before && d.after) {
    const b = d.before, a = d.after;
    const jbMs = a.jitterBufferEmittedCount > b.jitterBufferEmittedCount
      ? ((a.jitterBufferDelay - b.jitterBufferDelay) / (a.jitterBufferEmittedCount - b.jitterBufferEmittedCount)) * 1000
      : null;
    console.log('inbound-rtp（窗口内增量）:');
    console.log(`    收到 ${a.framesReceived - b.framesReceived}  解码 ${a.framesDecoded - b.framesDecoded}  丢弃 ${a.framesDropped - b.framesDropped}`);
    console.log(`    丢包 ${a.packetsLost - b.packetsLost}/${a.packetsReceived - b.packetsReceived}  jitter ${(a.jitter * 1000).toFixed(2)}ms  RTT ${a.rtt === undefined ? 'n/a' : (a.rtt * 1000).toFixed(2) + 'ms'}`);
    console.log(`    jitterBuffer 平均延迟 ${jbMs === null ? 'n/a' : jbMs.toFixed(1) + 'ms'}`);
  }
  if (d.logTail && d.logTail.length) {
    const keep = d.logTail.filter((l) => /e2e|玻璃|延迟|echo|回环/i.test(l));
    const show = keep.length ? keep.slice(-14) : d.logTail.slice(-6);
    console.log(keep.length ? '页面日志（延迟/回环相关）:' : '页面日志尾部:');
    show.forEach((l) => console.log('    ' + l));
  }
  ws.close();
} catch (e) {
  console.error('测量失败: ' + e.message);
  exitCode = 1;
} finally {
  try { proc.kill(); } catch {}
  await sleep(500);
  try { rmSync(profile, { recursive: true, force: true }); } catch {}
  process.exit(exitCode);
}
