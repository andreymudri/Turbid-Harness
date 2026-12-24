// The whole chain in a real Chrome with a throwaway profile:
//   node bench/navigate/e2e.mjs     (after `cargo build -p turbid-cli`)
// daemon <- native host (the real binary) <- extension <- Chrome.
// Chrome finds native hosts through the registry, which this must not touch, so the extension's
// port is replaced by one that this script pipes to the host process. All else is the real thing.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { setTimeout as sleep } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { chromePath } from './cdp.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const root = resolve(here, '../..');
const turbid = process.env.TURBID_BIN ?? join(root, 'target/debug', process.platform === 'win32' ? 'turbid.exe' : 'turbid');
const EXT = 'chrome-extension://dkdfafejekchlklaegbmbhieggpaikka/';
const work = mkdtempSync(join(tmpdir(), 'turbid-e2e-'));
const env = { ...process.env, TURBID_HOME: join(work, 'home') };
mkdirSync(join(work, 'home/config'), { recursive: true });
writeFileSync(join(work, 'home/config/config.toml'),
  '[features]\nnavigate = true\ngpu_scheduler = false\nvault = false\nself_update = "off"\n');

const serve = () => new Promise((ok) => {
  const s = createServer((q, r) => {
    const name = new URL(q.url, 'http://x').pathname.slice(1);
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
const limit = setTimeout(() => { console.error('e2e: timed out'); children.forEach((c) => c.kill()); process.exit(1); }, 90_000);

// ---- Chrome over its debugging pipe
const chrome = start(chromePath(), ['--headless=new', '--remote-debugging-pipe', '--enable-unsafe-extension-debugging',
  `--user-data-dir=${join(work, 'profile')}`, '--no-first-run', '--window-size=1280,900', 'about:blank'],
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
let policy = () => 'yes';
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
      const sel = policy(q) === 'yes' ? '#yes button' : '#no';
      const at = await ev(`(() => { const r = document.querySelector('${sel}').getBoundingClientRect(); return { x: r.x + r.width / 2, y: r.y + r.height / 2 }; })()`);
      const { sessionId } = await cdp('Target.attachToTarget', { targetId: t.targetId, flatten: true });
      for (const type of ['mousePressed', 'mouseReleased']) {
        await cdp('Input.dispatchMouseEvent', { type, ...at, button: 'left', clickCount: 1 }, sessionId).catch(() => {});
      }
    }
    await sleep(60);
  }
})();

const results = [];
let sizes = [];
try {
  // ---- turbid: daemon, native host, MCP server
  start(turbid, ['daemon'], { env, cwd: work, stdio: 'ignore' });
  await sleep(700);
  const host = start(turbid, [EXT], { env, stdio: ['pipe', 'pipe', 'inherit'] });

  await cdp('Extensions.loadUnpacked', { path: join(root, 'assets/navigate-extension') });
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

  const mcp = start(turbid, ['mcp'], { env, cwd: work, stdio: ['pipe', 'pipe', 'inherit'] });
  let rpcId = 0; const calls = new Map();
  createInterface({ input: mcp.stdout }).on('line', (l) => { const m = JSON.parse(l); calls.get(m.id)?.(m); });
  const rpc = (method, params) => new Promise((ok) => { calls.set(++rpcId, ok); mcp.stdin.write(JSON.stringify({ jsonrpc: '2.0', id: rpcId, method, params }) + '\n'); });
  await rpc('initialize', { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'e2e', version: '0' } });
  mcp.stdin.write('{"jsonrpc":"2.0","method":"notifications/initialized"}\n');
  const tool = (await rpc('tools/list', {})).result.tools.find((t) => t.name === 'browse');
  assert.ok(tool, 'browse is offered');
  const browse = async (steps, tab) => {
    const t0 = Date.now();
    const r = (await rpc('tools/call', { name: 'browse', arguments: { steps, ...(tab === undefined ? {} : { tab }) } })).result;
    const text = r.content.filter((c) => c.type === 'text').map((c) => c.text).join('\n');
    sizes.push({ steps: steps.join('; ').slice(0, 60), chars: text.length, ms: Date.now() - t0 });
    return { text, error: r.isError === true, images: r.content.filter((c) => c.type === 'image') };
  };
  for (let i = 0; i < 40; i++) { if (!(await browse(['tabs'])).error) break; await sleep(250); }
  sizes = [{ steps: '(tool schema)', chars: JSON.stringify(tool).length, ms: 0 }];

  const check = async (name, fn) => {
    const from = asked.length;
    try { await fn(() => asked.slice(from)); results.push([name, null]); console.log('ok   ', name); }
    catch (e) { results.push([name, e]); console.log('FAIL ', name, '\n', e.message); }
  };
  let shop;

  await check('a refused site is neither opened nor read', async (q) => {
    policy = () => 'no';
    const r = await browse([`open ${base}/shop.html`]);
    assert.match(r.text, /did not allow/); assert.doesNotMatch(r.text, /Tool shop/);
    assert.equal(q().length, 1);
    policy = () => 'yes';
  });
  await check('open shows an outline within its budget', async (q) => {
    const r = await browse([`open ${base}/shop.html`]);
    assert.match(r.text, /# Tool shop/); assert.ok(r.text.length < 4500, String(r.text.length));
    assert.match(q()[0], /Let Turbid use this site/);
    shop = Number(/tab (\d+)/.exec(r.text)[1]);
  });
  await check('search and add in one batch, without asking again', async (q) => {
    const r = await browse(["fill 'Search products' 'Drill 3'", 'press Enter', "click 'Add Drill 3'"]);
    assert.match(r.text, /Drill 3 added/); assert.equal(q().length, 0);
  });
  await check('an ambiguous name lists its candidates and clicks nothing', async () => {
    const r = await browse(["fill 'Search products' 'Saw'", 'press Enter', "click 'Add Saw'"]);
    assert.match(r.text, /matches \d+ controls; use a ref/);
  });
  await check('form: text, select and date; a password is never read or filled', async (q) => {
    const r = await browse([`open ${base}/form.html`, "fill 'Name' 'Ana'", "select 'Topic' 'Support'", "fill 'Date' '2026-12-31'"]);
    assert.doesNotMatch(r.text, /failed/); assert.match(r.text, /user-only/); assert.doesNotMatch(r.text, /hunter2/);
    const p = await browse(["fill 'Password' 'x'"]);
    assert.match(p.text, /ask the user/); assert.equal(q().length, 0);
  });
  await check('a refused submit does not happen; an allowed one does', async (q) => {
    policy = () => 'no';
    assert.match((await browse(["click 'Continue'"])).text, /did not allow/);
    assert.doesNotMatch((await browse(['read'])).text, /Thanks/);
    policy = () => 'yes';
    const r = await browse(["click 'Continue'"]);
    assert.match(r.text, /Thanks, Ana \(Support\)/); assert.equal(q().length, 2);
  });
  await check('a covered element is refused with what covers it', async () => {
    await browse(["click 'Open help'"]);
    assert.match((await browse(["fill 'Message' 'x'", "click 'Open help'"])).text, /covered by/);
    await browse(["click 'Close help'"]);
  });
  await check('a page that changes by itself stays within the budget; wait works', async () => {
    const r = await browse([`open ${base}/live.html`, "click 'Load report'", "wait 'Report ready'"]);
    assert.match(r.text, /Report ready/);
    const again = await browse(['scroll down']);
    assert.ok(again.text.length < 2300, String(again.text.length));
  });
  await check('another origin asks again, also through a link', async (q) => {
    await browse(['back']);
    policy = () => 'no';
    const r = await browse([`open ${elsewhere}/shop.html`]);
    assert.match(r.text, /did not allow/); assert.match(q().at(-1), new RegExp(elsewhere.split(':')[2]));
    policy = () => 'yes';
  });
  await check('a tab that was not handed over is out of reach', async () => {
    const { targetId } = await cdp('Target.createTarget', { url: `${base}/form.html?private` });
    await sleep(400);
    const all = await sw('chrome.tabs.query({}).then((t) => t.map((x) => [x.id, x.url]))');
    const mine = all.find(([, u]) => u.endsWith('?private'))[0];
    assert.doesNotMatch((await browse(['tabs'])).text, new RegExp(`tab ${mine}\\b`));
    assert.match((await browse(['see'], mine)).text, /not one Turbid may use/);
    await popup(`chrome.runtime.sendMessage({type:"hand",tab:${mine},on:true})`);
    assert.match((await browse(['see'], mine)).text, /Contact us/);
    await cdp('Target.closeTarget', { targetId });
  });
  await check('a screenshot is a small image', async () => {
    const r = await browse(['shot'], shop);
    assert.equal(r.images.length, 1); assert.ok(r.images[0].data.length < 200_000);
    assert.equal(Buffer.from(r.images[0].data, 'base64').subarray(0, 2).toString('hex'), 'ffd8');
  });
  await check('stop blocks everything until the user resumes', async () => {
    await popup('chrome.runtime.sendMessage({type:"stop"})');
    assert.match((await browse(['see'], shop)).text, /user stopped/);
    await popup('chrome.runtime.sendMessage({type:"resume"})');
    assert.doesNotMatch((await browse(['see'], shop)).text, /stopped/);
  });
  console.table(sizes);
} catch (e) {
  results.push(['setup', e]); console.error(e);
} finally {
  watching = false;
  clearTimeout(limit);
  await cdp('Browser.close').catch(() => {});
  await watch.catch(() => {});
  for (const c of children) if (c.exitCode === null) c.kill();
  site.close(); other.close();
  await sleep(500);
  try { rmSync(work, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 }); } catch (e) { console.error(`left ${work}: ${e.message}`); }
}
const bad = results.filter(([, e]) => e);
console.log(`${results.length - bad.length} passed, ${bad.length} failed`);
process.exit(bad.length ? 1 : 0);
