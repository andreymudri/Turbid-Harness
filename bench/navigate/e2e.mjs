// The whole chain in a real Chrome with a throwaway profile (see chain.mjs):
//   node bench/navigate/e2e.mjs     (after `cargo build -p turbid-cli`)
import assert from 'node:assert/strict';
import { readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import { setTimeout as sleep } from 'node:timers/promises';
import { startChain } from './chain.mjs';

const chain = await startChain();
const { base, elsewhere, asked, control, cdp, sw, popup, start, turbid, env, work } = chain;
const results = [];
let sizes = [];
try {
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

  // `--only <regex>` runs the matching checks; some build on the ones before them.
  const only = process.argv.includes('--only') && new RegExp(process.argv.at(-1));
  const check = async (name, fn) => {
    if (only && !only.test(name)) return;
    const from = asked.length;
    // A check that failed half-way must not answer for the next one.
    control.policy = () => 'yes';
    try { await fn(() => asked.slice(from)); results.push([name, null]); console.log('ok   ', name); }
    catch (e) { results.push([name, e]); console.log('FAIL ', name, '\n', e.message); }
  };
  let shop;
  // The tab the last call used: the newest one in the group.
  const currentTab = async () => Math.max(...[...(await browse(['tabs'])).text.matchAll(/^tab (\d+)/gm)].map((m) => Number(m[1])));

  await check('a refused site is neither opened nor read', async (q) => {
    control.policy = () => 'no';
    const r = await browse([`open ${base}/shop.html`]);
    assert.match(r.text, /did not allow/); assert.doesNotMatch(r.text, /Tool shop/);
    assert.equal(q().length, 1);
    control.policy = () => 'yes';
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
    control.policy = () => 'no';
    assert.match((await browse(["click 'Continue'"])).text, /did not allow/);
    assert.doesNotMatch((await browse(['read'])).text, /Thanks/);
    control.policy = () => 'yes';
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
  await check('another origin asks again: by open, by a link and by a script', async (q) => {
    const to = `${elsewhere}/shop.html`;
    const out = `open ${base}/leave.html?to=${encodeURIComponent(to)}`;
    control.policy = () => 'no';
    for (const step of [`open ${to}`, "click 'Partner site'", "click 'Next step'"]) {
      const before = q().length;
      const r = await browse([out, step]);
      assert.match(r.text, /did not allow/, step);
      assert.doesNotMatch(r.text, /Tool shop/, step);
      assert.equal(q().length, before + 1, step);
      // The script had left the page before anyone could be asked.
      assert.equal(/may have run/.test(r.text), step.includes('Next'), step);
      assert.ok(q().at(-1).includes(elsewhere), step);
    }
    // The script did move the tab there; it still cannot be read.
    assert.doesNotMatch((await browse(['read'])).text, /Hammer/);
    control.policy = () => 'yes';
    await browse([`open ${base}/shop.html`]);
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
  await check('mouse: hover, double, triple, right, held keys', async (q) => {
    const r = await browse([`open ${base}/mouse.html`, "hover 'Products'"], 0);
    assert.match(r.text, /"Saws"/);
    assert.match((await browse(["doubleclick 'Double me'"])).text, /"double"/);
    assert.match((await browse(["tripleclick 'Double me'"])).text, /"triple"/);
    assert.match((await browse(["rightclick 'Right me'"])).text, /"context"/);
    assert.match((await browse(["click 'Held keys' with ctrl+shift"])).text, /"held ctrl shift"/);
    assert.equal(q().length, 0);
  });
  await check('drag: a page drag and a slider', async () => {
    assert.match((await browse(["drag 'Card one' to 'Lane two'"])).text, /"dropped card"/);
    const at = JSON.parse(await sw(`chrome.scripting.executeScript({ target: { tabId: ${await currentTab()} }, func: () => { const r = vol.getBoundingClientRect(); return JSON.stringify({ x: r.x + scrollX, y: r.y + r.height / 2 + scrollY, w: document.documentElement.clientWidth }); } }).then((r) => r[0].result)`));
    const k = Math.min(1, 800 / at.w);
    const p = (x) => `@${Math.round((at.x + x) * k)},${Math.round(at.y * k)}`;
    const r = await browse(['shot', `drag ${p(9)} to ${p(150)}`, "read 'Volume'"]);
    assert.ok(Number(/^(\d+)$/m.exec(r.text)?.[1]) > 50, r.text);
  });
  await check('a point asks before a canvas, and a stale shot is refused', async (q) => {
    const at = JSON.parse(await sw(`chrome.scripting.executeScript({ target: { tabId: ${await currentTab()} }, func: () => { const r = c.getBoundingClientRect(); return JSON.stringify({ x: r.x + scrollX, y: r.y + scrollY, w: document.documentElement.clientWidth }); } }).then((r) => r[0].result)`));
    const k = Math.min(1, 800 / at.w);
    const r = await browse(['shot', `click @${Math.round((at.x + 50) * k)},${Math.round((at.y + 30) * k)}`]);
    const [, x, y] = /canvas (\d+) (\d+)/.exec(r.text) ?? [];
    assert.ok(Math.abs(x - 50) <= 2 && Math.abs(y - 30) <= 2, r.text);
    assert.equal(q().length, 1);
    const region = await browse(['shot 10,10,200,100']);
    assert.equal(region.images.length, 1);
    assert.match((await browse([`open ${base}/mouse.html`, 'click @5,5'])).text, /page changed since the last shot/);
  });
  await check('type keeps the text; keys repeat; scroll goes sideways and to a target', async () => {
    const r = await browse(["click 'Note'", 'press End', "type 'def'", 'press Backspace x2', "read 'Note'"]);
    assert.match(r.text, /^abcd$/m);
    assert.match((await browse(['scroll right'])).text, /wide moved/);
    await browse(["scroll to 'Far away'"]);
    assert.equal(await sw(`chrome.scripting.executeScript({ target: { tabId: ${await currentTab()} }, func: () => scrollY > 1000 }).then((r) => r[0].result)`), true);
  });
  await check('forward, window size, a timed wait and closing the tab', async () => {
    const r = await browse([`open ${base}/shop.html`, 'back', 'forward', 'wait 1', 'window 900x700']);
    assert.doesNotMatch(r.text, /failed/); assert.match(r.text, /shop\.html/);
    const all = async () => (await browse(['tabs'])).text;
    const mine = await currentTab();
    assert.match((await browse(['close'])).text, new RegExp(`closed tab ${mine}`));
    assert.doesNotMatch(await all(), new RegExp(`tab ${mine}\\b`));
  });
  await check('files: upload, drop, the last shot, and each refusal', async (q) => {
    writeFileSync(join(work, 'note.txt'), 'hello');
    writeFileSync(join(work, '.env'), 'KEY=1');
    const page = `open ${base}/files.html`;
    assert.match((await browse([page, "upload 'Attachment' 'note.txt'"], 0)).text, /"field note\.txt=hello"/);
    assert.match(q().at(-1), /send note\.txt \(5 bytes\)/);
    assert.match((await browse(["drop 'Drop area' 'note.txt'"])).text, /"drop note\.txt=hello"/);
    assert.match((await browse(['shot', "upload 'Attachment' shot"])).text, /"field shot[\w-]*\.jpg=big"/);
    const asked = q().length;
    assert.match((await browse(["upload 'Attachment' '.env'"])).text, /never sent/);
    assert.match((await browse(["upload 'Attachment' '../../x'"])).text, /no file|outside/);
    assert.match((await browse(["click 'Attachment'"])).text, /use upload/);
    assert.equal(q().length, asked);
    control.policy = () => 'no';
    const no = await browse([page, "upload 'Attachment' 'note.txt'", 'see']);
    assert.match(no.text, /did not allow/); assert.doesNotMatch(no.text, /may have run|hello/);
    control.policy = () => 'yes';
  });
  await check('files: download, pdf and a saved shot land in the files folder', async (q) => {
    const at = (r) => /saved (.+)$/m.exec(r.text)?.[1];
    const csv = at(await browse(["download 'Monthly report'"]));
    assert.match(csv, /files[\\/]month\.csv$/); assert.equal(readFileSync(csv, 'utf8'), 'a,b\n1,2\n');
    assert.match(q().at(-1), /download "Monthly report"/);
    assert.equal(readFileSync(at(await browse(["pdf 'My page'"]))).subarray(0, 4).toString(), '%PDF');
    assert.equal(readFileSync(at(await browse(['shot', 'save shot']))).subarray(0, 2).toString('hex'), 'ffd8');
  });
  await check('console and network: recorded, filtered, without credentials', async (q) => {
    const first = await browse([`open ${base}/dev.html?other=${encodeURIComponent(elsewhere)}`, 'console', 'network'], 0);
    assert.match(first.text, /page ready \{version: 3\}/); assert.match(first.text, /recording from now on/);
    const r = await browse(["click 'Load items'", "click 'Crash'", 'console errors', 'network']);
    assert.match(r.text, /\[error\] uncaught TypeError/); assert.match(r.text, /GET 200 fetch \/api\/items\?page=1&api_key=\[hidden\]/);
    assert.doesNotMatch(first.text + r.text, /123secret/);
    assert.equal(q().filter((t) => /scripts/.test(t)).length, 0);
  });
  await check('response and js need developer access, per site, once', async (q) => {
    const list = (await browse(["network 'api/items'"])).text;
    const [own, far] = [...list.matchAll(/^(\d+) GET/gm)].map((m) => m[1]);
    control.policy = () => 'no';
    assert.match((await browse([`response ${own}`])).text, /did not allow scripts/);
    assert.match((await browse(['js document.title'])).text, /did not allow scripts/);
    control.policy = () => 'yes';
    const before = q().length;
    assert.match((await browse([`response ${own}`])).text, /"items":\["Drill","Saw"\]/);
    assert.equal(q().length, before + 1); assert.match(q().at(-1), /run scripts on this site/);
    // What another site answered is that site's.
    assert.match((await browse([`response ${far}`])).text, /"Drill"/);
    assert.equal(q().length, before + 2); assert.ok(q().at(-1).includes(elsewhere));
    const js = async (code) => (await browse([`js ${code}`])).text;
    assert.match(await js('document.title'), /Dev/);
    assert.match(await js("const r = await fetch('/api/items'); (await r.json()).items"), /\["Drill","Saw"\]/);
    assert.match(await js("fetch('/api/items').then((r) => r.status)"), /200/);
    assert.match(await js("document.querySelector('#load')"), /<button id="load">/);
    assert.match(await js('null.x'), /the script failed: TypeError/);
    assert.match(await js("load.textContent = 'Renamed'; 1"), /1/);
    const renamed = (await browse(["click 'Renamed'"])).text;
    assert.match(renamed, /button "Renamed"/); assert.doesNotMatch(renamed, /failed|matches/);
    assert.equal(q().length, before + 2);
  });
  await check('a script that never ends is stopped, and one that leaves is told so', async () => {
    const t0 = Date.now();
    assert.match((await browse(['js while (true);'])).text, /failed.*\n?/);
    assert.ok(Date.now() - t0 < 20000);
    const r = await browse(["js location.href = '/shop.html'; 1", 'see']);
    assert.match(r.text, /Tool shop/);
  });
  await check('record: a GIF of the actions, and none without a start', async () => {
    assert.match((await browse([`open ${base}/mouse.html`, 'record save'], 0)).text, /nothing was recorded/);
    const t0 = Date.now();
    const r = await browse(['record start', `open ${base}/shop.html`, "fill 'Search products' 'Drill 3'", 'press Enter', "click 'Add Drill 3'", 'record stop', "record save 'demo'"]);
    const path = /saved (.+demo.*\.gif)$/m.exec(r.text)?.[1];
    assert.ok(path, r.text);
    const gif = readFileSync(path);
    assert.equal(gif.subarray(0, 6).toString(), 'GIF89a');
    const frames = gif.toString('latin1').split('\x21\xf9\x04').length - 1;
    console.log(`      ${gif.length} bytes, ${frames} frames, ${Date.now() - t0} ms`);
    if (process.env.KEEP_GIF) writeFileSync(process.env.KEEP_GIF, gif);
    assert.ok(frames >= 4 && gif.length < 3e6);
  });
  // The other port shares the page's process; the other host has its own.
  for (const [kind, to] of [['same process', elsewhere], ['own process', elsewhere.replace('127.0.0.1', 'localhost')]]) {
    await check(`frames, ${kind}: asked for by reading, then used like the page`, async (q) => {
      await popup(`chrome.runtime.sendMessage({type:"revoke",origin:"${to}"})`);
      const page = `open ${base}/frames.html?gap=900&to=${encodeURIComponent(to)}`;
      const first = (await browse([page], 0)).text;
      const frame = /(e\d+) frame "([^"]+)" \[not read\]/.exec(first);
      assert.equal(frame?.[2], to, first); assert.doesNotMatch(first, /Street|Shipping/);
      const from = q().length;
      control.policy = () => 'no';
      assert.match((await browse([`read ${frame[1]}`])).text, /did not allow/);
      assert.match((await browse([`click ${frame[1]}`])).text, /did not allow/);
      control.policy = () => 'yes';
      const r = (await browse([`read ${frame[1]}`, 'see'])).text;
      assert.equal(q().length, from + 3); assert.ok(q().at(-1).includes(to));
      assert.match(r, /textbox "Street"/); assert.match(r, /user-only/); assert.doesNotMatch(r, /hunter2/);
      const done = (await browse(["fill 'Street' 'Main 1'", "select 'Speed' 'Fast'", "click 'Apply'"])).text;
      assert.match(done, /"Main 1 Fast"/, done);
      const typed = (await browse(["click 'Street'", 'press End', "type '23'", 'press ArrowUp', "click 'Apply'", "find 'main 123'"])).text;
      assert.match(typed, /Main 123 Fast/, typed);
      const up = (await browse(["upload 'Proof' 'note.txt'"])).text;
      assert.match(up, /"proof hello"/, up); assert.ok(q().at(-1).includes(to));
      const secret = (await browse(["fill 'PIN' 'x'"])).text;
      assert.match(secret, /ask the user/);
    });
  }
  await check('phone: size, touch and user agent, points included, and back', async () => {
    const js = "js [innerWidth, navigator.maxTouchPoints > 0, /Mobile/.test(navigator.userAgent), devicePixelRatio].join()";
    const before = /^[\d.]+,\w+,\w+,[\d.]+$/m.exec((await browse([`open ${base}/mouse.html`, js], 0)).text)[0];
    const r = await browse(['phone 400x700', `open ${base}/mouse.html`, js, 'shot']);
    assert.match(r.text, /true,true,2/, r.text);
    const jpg = Buffer.from(r.images[0].data, 'base64');
    let i = 2; while (!(jpg[i + 1] >= 0xc0 && jpg[i + 1] <= 0xc2)) i += 2 + jpg.readUInt16BE(i + 2);
    const size = [jpg.readUInt16BE(i + 7), jpg.readUInt16BE(i + 5)];
    assert.ok(Math.max(...size) <= 800, String(size));
    const click = await browse(["js const b = document.createElement('button'); b.textContent = 'Tap'; b.style = 'position:absolute;left:600px;top:500px'; b.onclick = () => { b.textContent = 'Tapped'; }; document.body.append(b); 1", "click 'Tap'"]);
    assert.match(click.text, /button "Tapped"/, click.text);
    // The page is 980 wide on a 400 wide screen, so the shot's pixels are not the page's.
    await browse(['shot']);
    const at = await browse(["js const r = document.querySelector('[style*=absolute]').getBoundingClientRect(); [r.x + r.width / 2, r.y + r.height / 2, visualViewport.width, visualViewport.height].join()"]);
    const [x, y, w, h] = /([\d.]+),([\d.]+),([\d.]+),([\d.]+)/.exec(at.text).slice(1).map(Number);
    const k = 800 / Math.max(w, h);
    await browse(["js document.querySelector('[style*=absolute]').textContent = 'Again'; 1", `click @${Math.round(x * k)},${Math.round(y * k)}`]);
    assert.match((await browse(['see'])).text, /button "Tapped"/);
    const back = (await browse(['phone off', `open ${base}/mouse.html`, js])).text;
    assert.ok(back.includes(before), back);
  });
  await check('a browser has the name the user gives it', async () => {
    assert.match((await browse(['browsers'])).text, /browser "Chrome"/);
    await popup('chrome.runtime.sendMessage({type:"name",name:"Work"})');
    await sleep(200);
    assert.match((await browse(['browsers', "use 'Work'", 'tabs'])).text, /browser "Work"[\s\S]*tab \d+/);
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
  await chain.stop();
}
const bad = results.filter(([, e]) => e);
console.log(`${results.length - bad.length} passed, ${bad.length} failed`);
process.exit(bad.length ? 1 : 0);
