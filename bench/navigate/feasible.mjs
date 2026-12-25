// What Chrome lets the extension do, asked through its own chrome.debugger:
//   node bench/navigate/feasible.mjs
import { writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { join } from 'node:path';
import { startChain } from './chain.mjs';

const chain = await startChain({ limitMs: 60_000 });
const { sw, work } = chain;
const inner = createServer((q, r) => { r.setHeader('content-type', 'text/html'); r.end('<title>in</title><button onclick="this.textContent=\'pressed\'">Inner button</button>'); });
await new Promise((ok) => inner.listen(0, ok));
const outer = createServer((q, r) => {
  if (q.url === '/api') { r.setHeader('content-type', 'application/json'); r.setHeader('set-cookie', 's=1'); r.end('{"code":"QX-1"}'); return; }
  r.setHeader('content-type', 'text/html');
  r.end(`<title>out</title><h1>Outer</h1><input type=file id=f multiple><iframe id=i width=300 height=100 src="http://localhost:${inner.address().port}/"></iframe><div style="height:3000px"></div>`);
});
await new Promise((ok) => outer.listen(0, '127.0.0.1', ok));
const file = join(work, 'note.txt');
writeFileSync(file, 'hello file');
const check = async (name, code) => {
  try { console.log('ok  ', name, JSON.stringify(await sw(`(async () => { ${code} })()`))?.slice(0, 300)); }
  catch (e) { console.log('FAIL', name, e.message.split('\n')[0]); }
};
try {
  await sw(`(async () => {
    const t = await chrome.tabs.create({ url: 'http://127.0.0.1:${outer.address().port}/' });
    globalThis.T = { tabId: t.id };
    await new Promise((r) => setTimeout(r, 1200));
    await chrome.debugger.attach(T, '1.3');
    globalThis.C = (m, p = {}, s) => chrome.debugger.sendCommand(s ? { ...T, sessionId: s } : T, m, p);
    globalThis.EV = [];
    chrome.debugger.onEvent.addListener((src, m, p) => EV.push({ s: src.sessionId, m, p }));
  })()`);
  await check('file access flag', 'return await chrome.extension.isAllowedFileSchemeAccess()');
  await check('DOM.setFileInputFiles', `const { root } = await C('DOM.getDocument'); const { nodeId } = await C('DOM.querySelector', { nodeId: root.nodeId, selector: '#f' });
    await C('DOM.setFileInputFiles', { nodeId, files: [${JSON.stringify(file)}] }); return (await C('Runtime.evaluate', { expression: 'f.files[0].name + f.files[0].size' })).result.value`);
  await check('files through DataTransfer', `const [{ result }] = await chrome.scripting.executeScript({ target: T, args: ['aGVsbG8='], func: (b) => {
      const d = new DataTransfer(); d.items.add(new File([Uint8Array.from(atob(b), (c) => c.charCodeAt(0))], 'a.txt', { type: 'text/plain' }));
      let seen = 0; f.addEventListener('change', () => seen++); f.files = d.files; f.dispatchEvent(new Event('change', { bubbles: true })); return [f.files[0].name, f.files[0].size, seen]; } }); return result`);
  await check('frames by executeScript', `const r = await chrome.scripting.executeScript({ target: { ...T, allFrames: true }, func: () => [location.origin, document.querySelector('button')?.textContent ?? null] }); return r.map((x) => [x.frameId, ...x.result])`);
  await check('frame offset and click', `const [{ result: at }] = await chrome.scripting.executeScript({ target: T, func: () => { const b = i.getBoundingClientRect(); return { x: b.x + 45, y: b.y + 20 }; } });
    for (const type of ['mousePressed', 'mouseReleased']) await C('Input.dispatchMouseEvent', { type, ...at, button: 'left', clickCount: 1 });
    await new Promise((r) => setTimeout(r, 200));
    const r = await chrome.scripting.executeScript({ target: { ...T, allFrames: true }, func: () => document.querySelector('button')?.textContent ?? null }); return r.map((x) => x.result)`);
  await check('flat sessions for frames', `await C('Target.setAutoAttach', { autoAttach: true, waitForDebuggerOnStart: false, flatten: true }); await new Promise((r) => setTimeout(r, 300)); return EV.filter((e) => e.m === 'Target.attachedToTarget').map((e) => [e.p.targetInfo.type, e.p.targetInfo.url])`);
  await check('network and body', `await C('Network.enable'); await C('Runtime.evaluate', { expression: 'fetch("/api").then((r) => r.text())', awaitPromise: true }); await new Promise((r) => setTimeout(r, 200));
    const e = EV.find((e) => e.m === 'Network.responseReceived' && e.p.response.url.endsWith('/api')); return [e.p.response.status, (await C('Network.getResponseBody', { requestId: e.p.requestId })).body]`);
  await check('console and exceptions', `await C('Runtime.enable'); await C('Runtime.evaluate', { expression: 'console.error("boom", {a:1}); setTimeout(() => { throw new Error("late") })' }); await new Promise((r) => setTimeout(r, 200));
    return EV.filter((e) => /consoleAPICalled|exceptionThrown/.test(e.m)).map((e) => e.m)`);
  await check('script with top-level await', `return (await C('Runtime.evaluate', { expression: 'const q = await Promise.resolve(41); q + 1', replMode: true, awaitPromise: true, returnByValue: true })).result.value`);
  await check('script time limit', `return JSON.stringify(await C('Runtime.evaluate', { expression: 'while (true) {}', timeout: 300 })).slice(0, 120)`);
  await check('PDF', `return (await C('Page.printToPDF', {})).data.length`);
  await check('phone emulation', `await C('Emulation.setDeviceMetricsOverride', { width: 390, height: 844, deviceScaleFactor: 3, mobile: true }); await C('Emulation.setTouchEmulationEnabled', { enabled: true });
    const v = (await C('Runtime.evaluate', { expression: '[innerWidth, navigator.maxTouchPoints, matchMedia("(pointer: coarse)").matches].join()' })).result.value; await C('Emulation.clearDeviceMetricsOverride'); await C('Emulation.setTouchEmulationEnabled', { enabled: false }); return v`);
  await check('user agent override', `await C('Emulation.setUserAgentOverride', { userAgent: 'x-phone' }); return (await C('Runtime.evaluate', { expression: 'navigator.userAgent' })).result.value`);
  await check('drag intercept', `await C('Input.setInterceptDrags', { enabled: true }); await C('Input.setInterceptDrags', { enabled: false }); return true`);
  await check('pixels for a GIF', `const t0 = performance.now(); const { data } = await C('Page.captureScreenshot', { format: 'jpeg', quality: 60 }); const b = await createImageBitmap(await (await fetch('data:image/jpeg;base64,' + data)).blob());
    const c = new OffscreenCanvas(b.width, b.height); const g = c.getContext('2d'); g.drawImage(b, 0, 0); return [b.width, b.height, g.getImageData(0, 0, b.width, b.height).data.length, Math.round(performance.now() - t0)]`);
  await check('window resize', `const t = await chrome.tabs.get(T.tabId); await chrome.windows.update(t.windowId, { width: 900, height: 700 }); const w = await chrome.windows.get(t.windowId); return [w.width, w.height]`);
  await check('downloads permission', 'return typeof chrome.downloads');
} finally { inner.close(); outer.close(); await chain.stop(); process.exit(0); }
