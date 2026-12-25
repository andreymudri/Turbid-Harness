// A real Chrome with a throwaway profile, joined to a real daemon by the real native host.
// Chrome finds native hosts through the registry, which this must not touch, so the extension's
// port is replaced by one that is piped to the host process. The extension loaded is a copy that
// asks for a host nobody registered: with Turbid Navigate installed here, it would reach that one.
// All else is the real thing.
import { spawn } from 'node:child_process';
import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { chromePath } from './cdp.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const root = resolve(here, '../..');
const turbid = process.env.TURBID_BIN ?? join(root, 'target/debug', process.platform === 'win32' ? 'turbid.exe' : 'turbid');
const EXT = 'chrome-extension://dkdfafejekchlklaegbmbhieggpaikka/';
export async function startChain({ limitMs = 90_000 } = {}) {
const work = mkdtempSync(join(tmpdir(), 'turbid-e2e-'));
const env = { ...process.env, TURBID_HOME: join(work, 'home') };
mkdirSync(join(work, 'home/config'), { recursive: true });
writeFileSync(join(work, 'home/config/config.toml'),
  '[features]\nnavigate = true\ngpu_scheduler = false\nvault = false\nself_update = "off"\n');

const events = [];
const serve = () => new Promise((ok) => {
  const s = createServer((q, r) => {
    const url = new URL(q.url, 'http://x');
    const name = url.pathname.slice(1);
    if (name === 'api/teams/42/settings') { r.statusCode = 422; r.end('{}'); return; }
    if (name === 'api/items') { r.setHeader('content-type', 'application/json'); r.setHeader('access-control-allow-origin', '*'); r.end('{"items":["Drill","Saw"]}'); return; }
    if (name === 'report.csv') { r.setHeader('content-disposition', 'attachment; filename="../month.csv"'); r.end('a,b\n1,2\n'); return; }
    if (name === 'done') { events.push(Object.fromEntries(url.searchParams)); r.end(); return; }
    try {
      r.setHeader('content-type', 'text/html; charset=utf-8');
      r.end(readFileSync(join(here, 'fixtures', name.replace(/[^\w.]/g, ''))));
    } catch { r.statusCode = 404; r.end('<title>404</title><h1>Not found</h1>'); }
  }).listen(0, '127.0.0.1', () => ok(s));
});
const site = await serve();
const other = await serve();
const base = `http://127.0.0.1:${site.address().port}`;
const elsewhere = `http://127.0.0.1:${other.address().port}`;

const children = [];
const start = (cmd, args, opts) => { const c = spawn(cmd, args, opts); children.push(c); return c; };
const limit = setTimeout(() => { console.error('timed out'); children.forEach((c) => c.kill()); process.exit(1); }, limitMs);

// ---- Chrome over its debugging pipe
const chrome = start(chromePath(), ['--headless=new', '--remote-debugging-pipe', '--enable-unsafe-extension-debugging',
  `--user-data-dir=${join(work, 'profile')}`, '--no-first-run', '--window-size=1280,900', ...(process.env.CHROME_ARGS?.split(' ') ?? []), 'about:blank'],
{ stdio: ['ignore', 'ignore', 'ignore', 'pipe', 'pipe'] });
let buf = ''; let id = 0; const waiting = new Map(); let onEvent = () => {};
chrome.stdio[4].setEncoding('utf8').on('data', (d) => {
  buf += d;
  for (let i; (i = buf.indexOf('\0')) >= 0; buf = buf.slice(i + 1)) {
    const m = JSON.parse(buf.slice(0, i));
    if (m.id) { waiting.get(m.id)(m); waiting.delete(m.id); } else onEvent(m);
  }
});
const cdp = (method, params = {}, sessionId) => new Promise((ok, bad) => {
  waiting.set(++id, (m) => (m.error ? bad(new Error(`${method}: ${m.error.message}`)) : ok(m.result)));
  chrome.stdio[3].write(JSON.stringify({ id, method, params, sessionId }) + '\0');
});
const attach = async (targetId) => {
  const { sessionId } = await cdp('Target.attachToTarget', { targetId, flatten: true });
  return async (expression) => {
    const r = await cdp('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true, userGesture: true }, sessionId);
    if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description ?? r.exceptionDetails.text);
    return Object.assign(() => {}, { value: r.result.value, sessionId }).value;
  };
};
const targets = async () => (await cdp('Target.getTargets')).targetInfos;

// ---- approvals: answers each question as `policy` says, by clicking in its window
const control = { policy: () => 'yes' };
const asked = [];
let watching = true;
const watch = (async () => {
  const seen = new Set();
  while (watching) {
    for (const t of await targets().catch(() => [])) {
      if (!t.url.startsWith(`${EXT}approve.html`) || seen.has(t.targetId)) continue;
      seen.add(t.targetId);
      const ev = await attach(t.targetId);
      let q = '';
      for (let i = 0; i < 40 && !q; i++) { q = await ev('document.getElementById("yes")?.childElementCount ? document.body.innerText : ""'); await sleep(50); }
      asked.push(q.replace(/\s+/g, ' '));
      await sleep(650);
      // Real clicks: the page ignores scripted ones.
      const sel = control.policy(q) === 'yes' ? '#yes button' : '#no';
      const at = await ev(`(() => { const r = document.querySelector('${sel}').getBoundingClientRect(); return { x: r.x + r.width / 2, y: r.y + r.height / 2 }; })()`);
      const { sessionId } = await cdp('Target.attachToTarget', { targetId: t.targetId, flatten: true });
      for (const type of ['mousePressed', 'mouseReleased']) {
        await cdp('Input.dispatchMouseEvent', { type, ...at, button: 'left', clickCount: 1 }, sessionId).catch(() => {});
      }
    }
    await sleep(60);
  }
})();

try {
  // ---- turbid: daemon, native host, MCP server
  start(turbid, ['daemon'], { env, cwd: work, stdio: 'ignore' });
  await sleep(700);
  const host = start(turbid, [EXT], { env, stdio: ['pipe', 'pipe', 'inherit'] });

  const ext = join(work, 'extension');
  cpSync(join(root, 'assets/navigate-extension'), ext, { recursive: true });
  const code = readFileSync(join(ext, 'background.js'), 'utf8');
  const renamed = code.replace("'com.turbid.navigate'", "'com.turbid.navigate.test'");
  if (renamed === code) throw new Error('background.js no longer names its host as expected');
  writeFileSync(join(ext, 'background.js'), renamed);
  await cdp('Extensions.loadUnpacked', { path: ext });
  let worker;
  for (let i = 0; i < 50 && !worker; i++) { worker = (await targets()).find((t) => t.type === 'service_worker' && t.url.startsWith(EXT)); await sleep(100); }
  const sw = await attach(worker.targetId);
  const { sessionId: swSession } = await cdp('Target.attachToTarget', { targetId: worker.targetId, flatten: true });
  await cdp('Runtime.enable', {}, swSession);
  await cdp('Runtime.addBinding', { name: 'toHost' }, swSession);
  await sw(`chrome.runtime.connectNative = () => {
    const ls = []; globalThis.fromHost = (m) => ls.forEach((l) => l(m));
    return { onMessage: { addListener: (l) => ls.push(l) }, onDisconnect: { addListener() {} }, postMessage: (m) => toHost(JSON.stringify(m)) };
  }; 0`);
  onEvent = (m) => {
    if (m.method !== 'Runtime.bindingCalled' || m.sessionId !== swSession) return;
    const b = Buffer.from(m.params.payload); const n = Buffer.alloc(4); n.writeUInt32LE(b.length);
    host.stdin.write(Buffer.concat([n, b]));
  };
  let hb = Buffer.alloc(0);
  const toExt = [];
  let live = false;
  const flush = () => { while (live && toExt.length) sw(`fromHost(${toExt.shift()}); 0`).catch((e) => console.error(e.message)); };
  host.stdout.on('data', (d) => {
    hb = Buffer.concat([hb, d]);
    while (hb.length >= 4 && hb.length >= 4 + hb.readUInt32LE()) {
      const n = hb.readUInt32LE(); toExt.push(hb.subarray(4, 4 + n).toString()); hb = hb.subarray(4 + n);
    }
    flush();
  });
  // The popup's "status" makes the extension connect again, now to our port.
  const { targetId: popupId } = await cdp('Target.createTarget', { url: `${EXT}popup.html` });
  const popup = await attach(popupId);
  for (let i = 0; i < 50; i++) {
    await popup('chrome.runtime.sendMessage({type:"status"})').catch(() => {});
    if (await sw('typeof globalThis.fromHost') === 'function') break;
    await sleep(100);
  }
  live = true; flush();

  const stop = async () => {
    watching = false;
    clearTimeout(limit);
    await cdp('Browser.close').catch(() => {});
    await watch.catch(() => {});
    for (const c of children) if (c.exitCode === null) c.kill();
    site.close(); other.close();
    await sleep(500);
    try { rmSync(work, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 }); } catch (e) { console.error(`left ${work}: ${e.message}`); }
  };
  return { base, elsewhere, events, asked, control, cdp, sw, popup, start, stop, turbid, env, work };
} catch (e) {
  watching = false;
  clearTimeout(limit);
  for (const c of children) c.kill();
  throw e;
}
}
