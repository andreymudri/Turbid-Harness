// The extension's side of Turbid Navigate. It alone decides which tabs are in reach and what
// the user must approve: neither the daemon nor a model can widen either.
import { Log } from './devtools.js';
import { Gif } from './gif.js';
import { clickReason, fileName, keyReason, pointReason, sameTarget, typesText, webOrigin } from './policy.js';

const HOST = 'com.turbid.navigate';
const GROUP = 'Turbid';
const APPROVAL_MS = 60_000;
const SETTLE_MS = 8_000;
const WAIT_MS = 10_000;
const DETACH_MS = 20_000;
/** Longer while a tab's console and network are recorded: detaching ends that. */
const LOG_MS = 600_000;
const JS_MS = 10_000;
const SHOT_WIDTH = 800;
const ZOOM = 3;
const MAX_FRAMES = 50;

const sleep = (ms) => new Promise((ok) => setTimeout(ok, ms));
/** An error raised once the action may have had an effect. */
class MayHaveRun extends Error {}
/** The user said no: asking the same again helps nobody. */
class Refused extends Error {}

// ---- state kept for the browser session

const defaults = { group: null, handed: [], sites: [], dev: [], next: {}, stopped: false };
let session = null;
const state = async () => (session ??= { ...defaults, ...(await chrome.storage.session.get(defaults)) });
const save = () => chrome.storage.session.set(session);
const alwaysSites = async () => (await chrome.storage.local.get({ sites: [] })).sites;

// ---- bridge to turbid

let port = null;
let bridge = 'off';

/** This browser's name, for when several are connected, and what tells it from the others. */
async function greet(to) {
  const { me } = await chrome.storage.local.get('me');
  const mine = me ?? { id: crypto.randomUUID(), name: 'Chrome' };
  if (!me) await chrome.storage.local.set({ me: mine });
  try { to.postMessage({ hello: mine }); } catch { /* closed meanwhile */ }
}

function connect() {
  if (port) return;
  port = chrome.runtime.connectNative(HOST);
  bridge = 'waiting';
  greet(port);
  port.onMessage.addListener((m) => {
    if (m.status) bridge = m.status;
    else serve(m);
  });
  port.onDisconnect.addListener(() => {
    bridge = chrome.runtime.lastError?.message ?? 'off';
    port = null;
  });
}
chrome.runtime.onInstalled.addListener(connect);
chrome.runtime.onStartup.addListener(connect);
chrome.alarms.create('connect', { periodInMinutes: 1 });
chrome.alarms.onAlarm.addListener(connect);
connect();

let queue = Promise.resolve();
function serve(m) {
  const from = port;
  queue = queue.then(async () => {
    let reply;
    try {
      reply = { id: m.id, ok: true, ...(await run(m)) };
    } catch (e) {
      reply = { id: m.id, ok: false, error: e.message, may_have_run: e instanceof MayHaveRun, refused: e instanceof Refused || e.refused === true };
    }
    try { from.postMessage(reply); } catch { /* the bridge closed; the daemon reports it */ }
  });
}

// ---- tab scope

async function inScope(tab) {
  const s = await state();
  if (s.handed.includes(tab.id)) return true;
  return s.group !== null && tab.groupId === s.group;
}

async function scopedTab(id) {
  const tab = await chrome.tabs.get(id).catch(() => null);
  // The same answer for both, so tabs out of reach cannot be probed.
  if (!tab || !(await inScope(tab))) throw new Error(`tab ${id} is not one Turbid may use; see tabs`);
  return tab;
}

async function newTab(url) {
  const s = await state();
  const group = s.group === null ? null : await chrome.tabGroups.get(s.group).catch(() => null);
  if (group) {
    const tab = await chrome.tabs.create({ windowId: group.windowId, url });
    await chrome.tabs.group({ groupId: group.id, tabIds: tab.id });
    return tab.id;
  }
  // A window of its own, so the user's tabs stay as they are.
  const win = await chrome.windows.create({ url, focused: false });
  const tab = win.tabs[0];
  s.group = await chrome.tabs.group({ tabIds: tab.id, createProperties: { windowId: win.id } });
  await chrome.tabGroups.update(s.group, { title: GROUP, color: 'cyan' });
  await save();
  return tab.id;
}

let opened = [];
chrome.tabs.onCreated.addListener(async (tab) => {
  if (tab.openerTabId === undefined) return;
  const opener = await chrome.tabs.get(tab.openerTabId).catch(() => null);
  if (!acting || !opener || opener.id !== acting || !(await inScope(opener))) return;
  const s = await state();
  if (!s.handed.includes(tab.id)) s.handed.push(tab.id);
  await save();
  opened.push(tab.id);
});
chrome.tabs.onRemoved.addListener(async (id) => {
  const s = await state();
  s.handed = s.handed.filter((t) => t !== id);
  delete s.next[id];
  shots.delete(id);
  logs.delete(id);
  films.delete(id);
  owners.delete(id);
  phones.delete(id);
  await save();
});
chrome.tabGroups.onRemoved.addListener(async (g) => {
  const s = await state();
  if (s.group === g.id) { s.group = null; await save(); }
});

// ---- approvals

const asks = new Map();

function ask(question) {
  const id = crypto.randomUUID();
  return new Promise((done) => {
    const finish = (answer) => {
      const a = asks.get(id);
      if (!a) return;
      asks.delete(id);
      clearTimeout(a.timer);
      if (a.window) chrome.windows.remove(a.window).catch(() => {});
      done(answer);
    };
    asks.set(id, { question, finish, timer: setTimeout(() => finish('no'), APPROVAL_MS) });
    chrome.windows
      .create({ url: `approve.html?id=${id}`, type: 'popup', width: 440, height: 330, focused: true })
      .then((w) => { const a = asks.get(id); if (a) a.window = w.id; }, () => finish('no'));
  });
}
chrome.windows.onRemoved.addListener((id) => {
  for (const a of asks.values()) if (a.window === id) a.finish('no');
});

const allowed = async (origin) => (await state()).sites.includes(origin) || (await alwaysSites()).includes(origin);

async function allowSite(url) {
  const origin = webOrigin(url);
  if (!origin) throw new Error('only http and https pages can be used');
  if (await allowed(origin)) return;
  const s = await state();
  const answer = await ask({ kind: 'site', origin });
  if (answer === 'session') { s.sites.push(origin); await save(); }
  else if (answer === 'always') await chrome.storage.local.set({ sites: [...(await alwaysSites()), origin] });
  else throw new Refused(`the user did not allow ${origin}; do not retry unless they ask`);
}

/** Scripts in `origin`'s pages and the bodies it answers with. Until Chrome closes, at most. */
async function allowDeveloper(origin) {
  const s = await state();
  if (s.dev.includes(origin)) return;
  const answer = await ask({ kind: 'developer', origin });
  if (answer !== 'session') throw new Refused(`the user did not allow scripts and responses of ${origin}; do not retry unless they ask`);
  s.dev.push(origin);
  await save();
}

async function allowAction(origin, what, reason) {
  if ((await ask({ kind: 'action', origin, what, reason })) !== 'once') {
    throw new Refused(`the user did not allow this: ${what}; do not retry unless they ask`);
  }
}

// ---- page access

const FILES = ['snapshot.js', 'page.js'];
const FRAME_MS = 4_000;

/** What a script gives in the tab's page, or in the document `doc` of one of its frames. */
async function execute(tabId, doc, script) {
  const target = doc ? { tabId, documentIds: [doc] } : { tabId };
  if (!doc) return (await chrome.scripting.executeScript({ target, ...script }))[0]?.result;
  // A frame that never finishes loading must not hold up the page.
  const late = sleep(FRAME_MS).then(() => { throw new Error('a frame does not answer'); });
  return Promise.race([late, chrome.scripting.executeScript({ target, injectImmediately: true, ...script }).then((r) => r[0]?.result)]);
}

const inject = (tabId, doc) => execute(tabId, doc, { files: FILES });

/** Calls `fn` of page.js in frame `f` (null: the page itself), with its error as ours. */
async function inFrame(tabId, f, fn, ...args) {
  const doc = f?.path.length ? f.id : null;
  if (doc) await allowSite(f.origin);
  await inject(tabId, doc);
  const result = await execute(tabId, doc, {
    func: async (name, a) => {
      const origin = location.origin;
      try { return { origin, value: await globalThis.__turbidPage[name](...a) }; }
      catch (e) { return { origin, error: e.message }; }
    },
    args: [fn, args],
  });
  if (!result) throw new Error('the page went away');
  // The tab may have moved to another site since it was checked. `quiet` tells nothing of the page.
  if (fn !== 'quiet') await allowSite(doc ? f.origin : result.origin);
  if (result.error) throw new Error(result.error);
  return result.value;
}

/** The functions of page.js whose first argument is a ref: they run where that element is. */
const OF_REF = new Set(['facts', 'spot', 'box', 'checkFiles', 'sentFiles', 'drop', 'prepareFill', 'select', 'text', 'scrollTo', 'foreign']);

async function page(tabId, fn, ...args) {
  return inFrame(tabId, OF_REF.has(fn) ? await ownerOf(tabId, args[0]) : null, fn, ...args);
}

// ---- frames of other sites

/** The document each ref is in, for those not in the page itself. */
const owners = new Map();

function own(tabId, ref, f) {
  if (!f?.path.length) return;
  if (!owners.has(tabId)) owners.set(tabId, new Map());
  owners.get(tabId).set(ref, f.id);
}

/** The page and every frame whose site is not that of the page around it, by position. */
async function roots(tabId) {
  const found = await chrome.scripting.executeScript({
    target: { tabId, allFrames: true },
    injectImmediately: true,
    func: () => {
      if (window !== top && window.frameElement) return null;
      const path = [];
      for (let w = window; w !== top; w = w.parent) {
        let i = 0;
        while (i < w.parent.length && w.parent[i] !== w) i++;
        if (i === w.parent.length) return null;
        path.unshift(i);
      }
      return { path, url: location.href };
    },
  });
  const all = new Map();
  for (const { documentId: id, result: r } of found) {
    if (r && (webOrigin(r.url) || !r.path.length)) all.set(r.path.join(), { id, path: r.path, origin: webOrigin(r.url) });
  }
  for (const f of all.values()) {
    for (let n = f.path.length - 1; n >= 0 && !f.parent; n--) f.parent = all.get(f.path.slice(0, n).join());
  }
  return all;
}

async function ownerOf(tabId, ref) {
  const id = owners.get(tabId)?.get(ref);
  if (!id) return null;
  // Looked up each time: its place changes when other frames come and go.
  const f = [...(await roots(tabId)).values()].find((r) => r.id === id);
  if (!f) throw new Error(`e${ref} is no longer on the page`);
  return f;
}

/** The frame at `path` under `f`, if there is one that can be read. */
const under = (all, f, path) => all.get([...(f?.path ?? []), ...path].join());

/** Point `p` of frame `f` in the window. `scroll` also makes it the one a click would hit. */
async function outward(tabId, f, p, scroll) {
  let out = { seen: true, ...p };
  for (let at = f; at?.path.length; at = at.parent) {
    const next = await inFrame(tabId, at.parent, 'place', at.path.slice(at.parent.path.length), out, scroll);
    out = { ...next, seen: out.seen && next.seen };
  }
  return out;
}

/** Where to click `ref`, scrolled into view. */
async function pointOf(tabId, ref) {
  const f = await ownerOf(tabId, ref);
  const p = await inFrame(tabId, f, 'point', ref);
  if (!f) return p;
  // The pages around a frame scroll a little later than it does.
  await sleep(60);
  return outward(tabId, f, await inFrame(tabId, f, 'point', ref), true);
}

async function spotOf(tabId, ref) {
  return outward(tabId, await ownerOf(tabId, ref), await page(tabId, 'spot', ref), false);
}

/** The frame with the keyboard's focus, null for the page itself. */
async function focused(tabId) {
  let f = null;
  let all = null;
  for (;;) {
    const path = await inFrame(tabId, f, 'focusPath');
    if (!path) return f;
    all ??= await roots(tabId);
    const next = under(all, f, path);
    if (!next) throw new Error('the focus is in a frame that cannot be read');
    await allowSite(next.origin);
    f = next;
  }
}

/** `fn` in the page and in each frame the user allowed, without those that fail. */
async function everywhere(tabId, fn, ...args) {
  const out = [await inFrame(tabId, null, fn, ...args)];
  for (const f of (await roots(tabId)).values()) {
    if (!f.path.length || !(await allowed(f.origin))) continue;
    try { out.push(await inFrame(tabId, f, fn, ...args)); } catch { /* gone or still loading */ }
  }
  return out;
}

/** Hides secrets in every frame, read or not: a picture shows them all. */
async function mask(tabId, on) {
  const target = { tabId, allFrames: true };
  await chrome.scripting.executeScript({ target, files: FILES, injectImmediately: true });
  await chrome.scripting.executeScript({ target, func: (v) => globalThis.__turbidPage?.maskSecrets(v), args: [on], injectImmediately: true });
}

async function scroll(tabId, to, times) {
  const first = await inFrame(tabId, null, 'scroll', to, times, true);
  if (first.path) {
    const all = await roots(tabId);
    for (let [f, path] = [null, first.path]; path; ) {
      f = under(all, f, path);
      if (!f || !(await allowed(f.origin))) break;
      const r = await inFrame(tabId, f, 'scroll', to, times, true);
      if (!r.path && !r.stuck) return;
      path = r.path;
    }
  }
  if (first.path || first.stuck) await inFrame(tabId, null, 'scroll', to, times, false);
}

/** The tab, once it is in scope and its site is approved. */
async function ready(tabId) {
  const tab = await scopedTab(tabId);
  await allowSite(tab.url || tab.pendingUrl);
  return tab;
}

/** The outline of `f` (null: the page) and of the frames in it whose sites the user allowed. */
async function gather(tabId, f, all) {
  const s = await state();
  const doc = f ? f.id : null;
  await inject(tabId, doc);
  const got = await execute(tabId, doc, {
    func: (n) => { globalThis.__turbidNavigate.startAt(n); return globalThis.__turbidNavigate.collect(); },
    args: [s.next[tabId] ?? 1],
  });
  if (!got) throw new Error('the page could not be read');
  s.next[tabId] = Math.max(got.next, s.next[tabId] ?? 1);
  const nodes = [];
  for (const { path, ...node } of got.nodes) {
    own(tabId, node.r, f);
    if (!path) { nodes.push(node); continue; }
    all.found ??= await roots(tabId);
    const inner = under(all.found, f, path);
    if (!inner) { got.frames++; continue; }
    node.n = inner.origin;
    nodes.push(node);
    const read = (await allowed(inner.origin)) && (await gather(tabId, inner, all).catch(() => null));
    if (!read) { node.s = ['not read']; continue; }
    got.frames += read.frames;
    for (const n of read.nodes) nodes.push(node.z === 'main' ? n : { ...n, z: node.z });
  }
  return { ...got, nodes };
}

async function snapshot(tabId) {
  const tab = await ready(tabId);
  const result = await gather(tabId, null, {});
  // The page may have moved on after the check above.
  if (webOrigin(result.url) !== webOrigin(tab.url)) return snapshot(tabId);
  const s = await state();
  result.next = s.next[tabId];
  await save();
  return result;
}

/** Waits until the tab has loaded and its page stops changing, or gives up waiting. */
async function settle(tabId) {
  const end = Date.now() + SETTLE_MS;
  await sleep(80);
  while (Date.now() < end) {
    const tab = await chrome.tabs.get(tabId).catch(() => null);
    if (!tab) return;
    if (tab.status === 'loading') { await sleep(100); continue; }
    // Reading nothing yet, so no approval is needed to wait.
    const calm = await page(tabId, 'quiet', 200, 1500).catch(() => false);
    if (calm && (await chrome.tabs.get(tabId).catch(() => null))?.status !== 'loading') return;
    await sleep(100);
  }
}

// ---- real input through the debugger

const attached = new Map();
let notes = [];
let acting = null;

async function debug(tabId, method, params = {}) {
  if (!attached.has(tabId)) {
    await chrome.debugger.attach({ tabId }, '1.3');
    attached.set(tabId, null);
    await chrome.debugger.sendCommand({ tabId }, 'Page.enable');
    await chrome.debugger.sendCommand({ tabId }, 'Emulation.setFocusEmulationEnabled', { enabled: true });
    if (phones.has(tabId)) await emulate(tabId, phones.get(tabId));
  }
  clearTimeout(attached.get(tabId));
  attached.set(tabId, setTimeout(() => {
    attached.delete(tabId);
    logs.delete(tabId);
    chrome.debugger.detach({ tabId }).catch(() => {});
  }, logs.has(tabId) || phones.has(tabId) ? LOG_MS : DETACH_MS));
  return chrome.debugger.sendCommand({ tabId }, method, params);
}
chrome.debugger.onDetach.addListener(async ({ tabId }, reason) => {
  clearTimeout(attached.get(tabId));
  attached.delete(tabId);
  logs.delete(tabId);
  if (reason === 'canceled_by_user') {
    phones.delete(tabId);
    const s = await state();
    s.stopped = true;
    await save();
  }
});
chrome.debugger.onEvent.addListener(async ({ tabId }, method, p) => {
  if (method === 'Input.dragIntercepted') dragged = p.data;
  const log = logs.get(tabId);
  if (log && method === 'Page.frameNavigated' && !p.frame.parentId) log.moved(webOrigin(p.frame.url), p.frame.loaderId);
  else if (log && method === 'Runtime.consoleAPICalled') log.event(method, { ...p, args: await Promise.all(p.args.map((a) => filled(tabId, a))) });
  else log?.event(method, p);
  if (method !== 'Page.javascriptDialogOpening') return;
  const text = `${p.type} dialog: "${p.message.slice(0, 200)}"`;
  let accept = p.type === 'alert';
  if (!accept) {
    const what = p.type === 'beforeunload' ? 'leave the page and lose unsaved changes' : `answer OK to "${p.message.slice(0, 200)}"`;
    accept = (await ask({ kind: 'action', origin: webOrigin(p.url), what, reason: 'the page asks' })) === 'once';
  }
  notes.push(`${text} ${accept ? 'accepted' : 'dismissed'}`);
  await chrome.debugger.sendCommand({ tabId }, 'Page.handleJavaScriptDialog', { accept }).catch(() => {});
});

// ---- a phone's screen

const phones = new Map();

async function emulate(tabId, size) {
  const send = (method, params) => chrome.debugger.sendCommand({ tabId }, method, params);
  if (!size) {
    await send('Emulation.clearDeviceMetricsOverride');
    await send('Emulation.setTouchEmulationEnabled', { enabled: false });
    await send('Emulation.setUserAgentOverride', { userAgent: '' });
    return;
  }
  const [width, height] = size;
  const version = /Chrome\/(\d+)/.exec(navigator.userAgent)[1];
  await send('Emulation.setDeviceMetricsOverride', { width, height, deviceScaleFactor: 2, mobile: true });
  await send('Emulation.setTouchEmulationEnabled', { enabled: true });
  await send('Emulation.setUserAgentOverride', {
    userAgent: `Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/${version}.0.0.0 Mobile Safari/537.36`,
    userAgentMetadata: { platform: 'Android', platformVersion: '10', architecture: '', model: 'K', mobile: true, brands: navigator.userAgentData.brands },
  });
}

async function phone(tabId, size) {
  if (size) phones.set(tabId, size);
  else phones.delete(tabId);
  await debug(tabId, 'Page.enable');
  await emulate(tabId, size);
}

const KEYS = {
  Enter: ['Enter', 13, '\r'], Tab: ['Tab', 9], Escape: ['Escape', 27], Backspace: ['Backspace', 8],
  Delete: ['Delete', 46], Space: ['Space', 32, ' '], ArrowUp: ['ArrowUp', 38], ArrowDown: ['ArrowDown', 40],
  ArrowLeft: ['ArrowLeft', 37], ArrowRight: ['ArrowRight', 39], Home: ['Home', 36], End: ['End', 35],
  PageUp: ['PageUp', 33], PageDown: ['PageDown', 34],
};
const MODIFIERS = { Alt: 1, Ctrl: 2, Control: 2, Meta: 4, Shift: 8 };

function keyEvent(combo) {
  const parts = combo.length === 1 ? [combo] : combo.split('+');
  const key = parts.pop();
  const modifiers = parts.reduce((m, p) => {
    if (!MODIFIERS[p]) throw new Error(`unknown modifier ${p}`);
    return m | MODIFIERS[p];
  }, 0);
  if (KEYS[key]) {
    const [code, vk, text] = KEYS[key];
    return { key: key === 'Space' ? ' ' : key, code, windowsVirtualKeyCode: vk, modifiers, text: modifiers & 7 ? undefined : text };
  }
  if ([...key].length !== 1) throw new Error(`unknown key ${key}; use ${Object.keys(KEYS).join(', ')} or one character`);
  const vk = /[a-z0-9]/i.test(key) ? key.toUpperCase().charCodeAt(0) : 0;
  return { key, windowsVirtualKeyCode: vk, modifiers, text: modifiers & 7 ? undefined : key };
}

async function sendKey(tabId, combo) {
  const e = keyEvent(combo);
  await debug(tabId, 'Input.dispatchKeyEvent', { type: e.text ? 'keyDown' : 'rawKeyDown', ...e });
  await debug(tabId, 'Input.dispatchKeyEvent', { type: 'keyUp', ...e, text: undefined });
}

/** Runs `act`; from here on a failure may come after an effect. */
async function effect(act) {
  try { return await act(); } catch (e) { throw Object.assign(new MayHaveRun(e.message), { refused: e instanceof Refused }); }
}

/** The last shot of each tab: points and regions are in its pixels. */
const shots = new Map();

function lastShot(tabId) {
  const s = shots.get(tabId);
  if (!s) throw new Error('points are in the pixels of the last shot; take a shot first');
  return s;
}

/** The element a target names and, for a point, where in the window it is. */
async function locate(tabId, target) {
  if (typeof target === 'number') return { ref: target, at: null };
  const s = lastShot(tabId);
  const k = await state();
  const first = await page(tabId, 'at', s.area.x + target.x / s.scale, s.area.y + target.y / s.scale, s.doc, k.next[tabId] ?? 1);
  let [hit, f, all] = [first, null, null];
  for (;;) {
    k.next[tabId] = Math.max(hit.next, k.next[tabId] ?? 1);
    if (!hit.path) break;
    all ??= await roots(tabId);
    const next = under(all, f, hit.path);
    // One the user did not allow stays a frame, and clicking it asks.
    if (!next || !(await allowed(next.origin))) break;
    f = next;
    hit = await inFrame(tabId, f, 'hit', hit.inner.x, hit.inner.y, k.next[tabId]);
    own(tabId, hit.ref, f);
  }
  await save();
  return { ref: hit.ref, at: { x: first.x, y: first.y } };
}

/** Where to put the mouse for `target`, after the user's approval when `reasonFor` gives a reason. */
async function aim(tabId, target, verb, reasonFor) {
  const { ref, at } = await locate(tabId, target);
  const facts = await page(tabId, 'facts', ref);
  const reason = reasonFor?.(facts, at);
  const said = at ? `${verb} ${facts.role} "${facts.name}" at a point` : `${verb} ${facts.role} "${facts.name}"`;
  if (reason) await allowAction(facts.origin, said, reason);
  await debug(tabId, 'Page.enable');
  await scopedTab(tabId);
  const again = await locate(tabId, target);
  const spot = again.at ?? await pointOf(tabId, ref);
  // The page had time to change while the user was reading.
  if (again.ref !== ref || !sameTarget(facts, await page(tabId, 'facts', ref))) {
    throw new Error(`${at ? 'what is at that point' : `e${ref}`} changed before the ${verb}; look again`);
  }
  return spot;
}

const actReason = (facts, at) => (at ? pointReason(facts) : clickReason(facts));
/** The console and network of the tabs where a step asked for them. */
const logs = new Map();
const mouse = (tabId, type, { x, y }, more = {}) => debug(tabId, 'Input.dispatchMouseEvent', { type, x, y, ...more });

async function click(tabId, target, { right = false, count = 1, with: held = '' } = {}) {
  const first = await locate(tabId, target);
  const facts = await page(tabId, 'facts', first.ref);
  const thing = first.at ? 'what is there' : `e${first.ref}`;
  if (facts.disabled) throw new Error(`${thing} is disabled`);
  if (facts.type === 'file') throw new Error(`${thing} opens a file picker nobody can see; use upload`);
  const goes = facts.role === 'link' && webOrigin(facts.href);
  if (goes && goes !== facts.origin) await allowSite(facts.href);
  // A right click opens a menu and does nothing by itself.
  let at = await aim(tabId, target, 'click', right ? null : actReason);
  const modifiers = held.split('+').reduce((m, k) => m | (MODIFIERS[k] ?? 0), 0);
  const button = right ? 'right' : 'left';
  await mouse(tabId, 'mouseMoved', at, { modifiers });
  const seen = await film(tabId);
  // Leaving a menu that opens on hover, or entering one, may move the page under the mouse.
  for (let i = 0; !first.at && i < 3; i++) {
    const now = await pointOf(tabId, first.ref);
    if (Math.abs(now.x - at.x) < 1 && Math.abs(now.y - at.y) < 1) break;
    at = now;
    await mouse(tabId, 'mouseMoved', at, { modifiers });
  }
  if (seen) seen.marks = [at];
  await effect(async () => {
    for (let clickCount = 1; clickCount <= count; clickCount++) {
      await mouse(tabId, 'mousePressed', at, { modifiers, button, clickCount });
      await mouse(tabId, 'mouseReleased', at, { modifiers, button, clickCount });
    }
  });
}

/** What a page hands over when a drag of its own starts, instead of the system's drag. */
let dragged = null;

async function drag(tabId, from, onto) {
  const start = await aim(tabId, from, 'drag', (f) => (f.blocked ? 'holds a secret' : null));
  // Asking may move the page, so the end is found last and the start again after it.
  await aim(tabId, onto, 'drop on', actReason);
  const s = typeof from === 'number' ? await spotOf(tabId, from) : { ...start, seen: true };
  const e = typeof onto === 'number' ? await spotOf(tabId, onto) : { ...(await locate(tabId, onto)).at, seen: true };
  if (!s.seen || !e.seen) throw new Error('both ends must fit in the window at once; make it larger with window, or scroll');
  const [a, z] = [{ x: s.x, y: s.y }, { x: e.x, y: e.y }];
  const held = { button: 'left', buttons: 1 };
  const seen = await film(tabId);
  if (seen) seen.marks = [a, z];
  dragged = null;
  await debug(tabId, 'Input.setInterceptDrags', { enabled: true });
  try {
    await effect(async () => {
      await mouse(tabId, 'mouseMoved', a);
      await mouse(tabId, 'mousePressed', a, { ...held, clickCount: 1 });
      for (let i = 1; i <= 10 && !dragged; i++) {
        await mouse(tabId, 'mouseMoved', { x: a.x + ((z.x - a.x) * i) / 10, y: a.y + ((z.y - a.y) * i) / 10 }, held);
        await sleep(20);
      }
      if (dragged) {
        for (const type of ['dragEnter', 'dragOver', 'drop']) {
          await debug(tabId, 'Input.dispatchDragEvent', { type, ...z, data: dragged });
        }
      }
      await mouse(tabId, 'mouseReleased', z, { button: 'left', clickCount: 1 });
    });
  } finally {
    await debug(tabId, 'Input.setInterceptDrags', { enabled: false }).catch(() => {});
  }
}

async function type(tabId, text) {
  await inFrame(tabId, await focused(tabId), 'checkFocus');
  await debug(tabId, 'Page.enable');
  await effect(() => debug(tabId, 'Input.insertText', { text }));
}

/** The page's own script world. */
async function world(tabId) {
  const { frameTree } = await debug(tabId, 'Page.getFrameTree');
  let found = null;
  const see = (source, method, p) => {
    if (source.tabId !== tabId || method !== 'Runtime.executionContextCreated') return;
    const { origin, auxData: a, uniqueId } = p.context;
    if (a?.frameId === frameTree.frame.id && a.isDefault) found = { origin, id: uniqueId };
  };
  chrome.debugger.onEvent.addListener(see);
  try {
    // Turning it on tells of every world there is.
    await debug(tabId, 'Runtime.disable');
    await debug(tabId, 'Runtime.enable');
    for (let i = 0; i < 20 && !found; i++) await sleep(25);
  } finally {
    chrome.debugger.onEvent.removeListener(see);
  }
  if (!found) throw new Error('the page could not be reached');
  return found;
}

/** Runs `code` where page.js is in frame `f`, and calls `use` with a handle to the result. */
async function withHandle(tabId, f, code, use) {
  const doc = await inFrame(tabId, f, 'doc');
  const mine = chrome.runtime.getURL('').slice(0, -1);
  const worlds = [];
  // Frames of other sites may run in processes of their own, each with its own session.
  const sessions = [undefined];
  const see = (source, method, p) => {
    if (source.tabId !== tabId) return;
    if (method === 'Target.attachedToTarget') sessions.push(p.sessionId);
    if (method === 'Runtime.executionContextCreated' && p.context.origin === mine) worlds.push([source.sessionId, p.context.uniqueId]);
  };
  const send = (sessionId, method, params) => chrome.debugger.sendCommand(sessionId ? { tabId, sessionId } : { tabId }, method, params);
  chrome.debugger.onEvent.addListener(see);
  try {
    await debug(tabId, 'Runtime.disable');
    if (f) {
      await debug(tabId, 'Target.setAutoAttach', { autoAttach: true, waitForDebuggerOnStart: false, flatten: true });
      await sleep(100);
    }
    for (const id of sessions) await send(id, 'Runtime.enable').catch(() => {});
    await sleep(100);
    for (const [session, uniqueContextId] of worlds) {
      const run = (expression) => send(session, 'Runtime.evaluate', { expression, uniqueContextId }).catch(() => null);
      if ((await run('globalThis.__turbidNavigate?.doc'))?.result?.value !== doc) continue;
      const objectId = (await run(code))?.result?.objectId;
      if (objectId) return await use(objectId, (method, params) => send(session, method, params));
    }
    throw new Error('the target could not be reached');
  } finally {
    chrome.debugger.onEvent.removeListener(see);
    if (f) await debug(tabId, 'Target.setAutoAttach', { autoAttach: false, waitForDebuggerOnStart: false, flatten: true }).catch(() => {});
    if (!logs.has(tabId)) await debug(tabId, 'Runtime.disable').catch(() => {});
  }
}

/** A console argument with its first properties: those told again come without them. */
async function filled(tabId, a) {
  if (a.type !== 'object' || a.preview || !a.objectId || a.subtype === 'error' || a.subtype === 'node') return a;
  try {
    const { result } = await chrome.debugger.sendCommand({ tabId }, 'Runtime.getProperties', { objectId: a.objectId, ownProperties: true });
    const own = result.filter((p) => p.enumerable && p.value);
    const properties = own.slice(0, 5).map(({ name, value: v }) => ({ name, value: v.type === 'object' ? v.description : String(v.value ?? v.description ?? v.type) }));
    return { ...a, preview: { subtype: a.subtype, properties, overflow: own.length > 5 } };
  } catch {
    return a;
  }
}

/** The tab's log; the first call starts it. */
async function logOf(tab) {
  if (!logs.has(tab.id)) {
    await debug(tab.id, 'Page.enable');
    logs.set(tab.id, new Log(webOrigin(tab.url)));
    try {
      await debug(tab.id, 'Runtime.enable');
      await debug(tab.id, 'Network.enable');
    } catch (e) {
      logs.delete(tab.id);
      throw e;
    }
    // What the page's console said before is told now.
    await sleep(150);
  }
  await debug(tab.id, 'Page.enable');
  return logs.get(tab.id);
}

/** The lists as text, if they are of a site the user approved. */
async function listed(tab, show) {
  const log = await logOf(tab);
  if (!log?.origin) throw new Error('the page went away');
  await allowSite(log.origin);
  return { tab: tab.id, text: show(log) };
}

async function response(tab, n) {
  const log = logs.get(tab.id);
  if (!log) throw new Error('nothing is recorded in this tab yet; use network, reload or act, then network again');
  await allowSite(log.origin);
  const entry = log.request(n);
  // A page may load what it cannot read itself, so the site that answered counts too.
  for (const origin of new Set([log.origin, webOrigin(entry.url) ?? log.origin])) await allowDeveloper(origin);
  const { body, base64Encoded } = await debug(tab.id, 'Network.getResponseBody', { requestId: entry.id })
    .catch(() => { throw new Error(`the browser no longer has the body of request ${n}`); });
  return { tab: tab.id, text: base64Encoded ? `${entry.mime}, ${sizeOf(Math.floor(body.length * 0.75))}, not text` : body || '(empty)' };
}

/** What a script's value looks like. Runs in the page. */
function describe() {
  if (this instanceof Node) return this.outerHTML ?? this.textContent;
  if (this instanceof Error) return String(this);
  if (typeof this === 'function') return String(this);
  if (this instanceof NodeList || this instanceof HTMLCollection) return [...this].map((n) => n.outerHTML ?? n.textContent).join('\n');
  const plain = this instanceof Map ? Object.fromEntries(this) : this instanceof Set ? [...this] : this;
  try { return JSON.stringify(plain) ?? String(this); } catch { return String(this); }
}

async function js(tabId, code) {
  try {
    const { origin, id } = await world(tabId);
    // The question may have taken a minute; the page it was about must still be there.
    await allowSite(origin);
    await allowDeveloper(origin);
    return await effect(async () => {
      const late = sleep(JS_MS).then(() => { throw new Error(`the script did not end within ${JS_MS / 1000} s`); });
      const value = (async () => {
        let r = await debug(tabId, 'Runtime.evaluate', {
          expression: code, uniqueContextId: id, replMode: true, awaitPromise: true, userGesture: true, timeout: JS_MS,
        });
        if (r.result?.subtype === 'promise') r = await debug(tabId, 'Runtime.awaitPromise', { promiseObjectId: r.result.objectId });
        const e = r.exceptionDetails;
        if (e) throw new Error(`the script failed: ${(e.exception?.description ?? String(e.exception?.value ?? e.text)).split('\n').slice(0, 3).join(' ')}`);
        const v = r.result;
        if (!v.objectId) return v.type === 'undefined' ? 'undefined' : v.unserializableValue ?? String(v.value ?? v.description ?? v.subtype);
        const said = await debug(tabId, 'Runtime.callFunctionOn', { objectId: v.objectId, functionDeclaration: String(describe), returnByValue: true });
        return String(said.result.value ?? v.description);
      })();
      return Promise.race([value, late]);
    });
  } finally {
    if (!logs.has(tabId)) await debug(tabId, 'Runtime.disable').catch(() => {});
  }
}

const sizeOf = (n) => (n < 1024 ? `${n} bytes` : n < 1 << 20 ? `${(n / 1024).toFixed(1)} KB` : `${(n / (1 << 20)).toFixed(1)} MB`);

async function upload(tabId, target, files, drop) {
  if (!(await chrome.extension.isAllowedFileSchemeAccess())) {
    throw new Error('the extension may not read files; ask the user to turn on "Allow access to file URLs" for Turbid Navigate in chrome://extensions');
  }
  const { ref } = await locate(tabId, target);
  const facts = await page(tabId, 'facts', ref);
  if (facts.disabled) throw new Error(`e${ref} is disabled`);
  if (!drop) await page(tabId, 'checkFiles', ref, files.length);
  const list = files.map((f) => `${f.name} (${sizeOf(f.size)})`).join(', ');
  await allowAction(facts.origin, `send ${list}`, 'sends files from this computer');
  await scopedTab(tabId);
  if (!sameTarget(facts, await page(tabId, 'facts', ref))) throw new Error(`e${ref} changed before the files were sent; look again`);
  const f = await ownerOf(tabId, ref);
  await withHandle(tabId, f, drop ? '__turbidPage.dropField()' : `__turbidNavigate.resolve(${Number(ref)})`, (objectId, send) =>
    effect(async () => {
      await send('DOM.setFileInputFiles', { objectId, files: files.map((x) => x.path) });
      // Between the question and here a file may have been replaced.
      await inFrame(tabId, f, 'sentFiles', drop ? null : ref, files.map((x) => x.size));
      if (drop) await inFrame(tabId, f, 'drop', ref);
    }));
}

const MAX_FILE = 40 << 20;

async function toBase64(blob) {
  const bytes = new Uint8Array(await blob.arrayBuffer());
  let s = '';
  for (let i = 0; i < bytes.length; i += 0x8000) s += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  return btoa(s);
}

/** The file a link leads to, fetched with the user's session. */
async function download(tabId, target) {
  const { ref } = await locate(tabId, target);
  const facts = await page(tabId, 'facts', ref);
  const origin = webOrigin(facts.href);
  if (!origin) throw new Error(`e${ref} is not a link to a file; click it instead`);
  await allowSite(facts.href);
  await allowAction(origin, `download "${facts.name}" from ${facts.href.slice(0, 200)}`, 'saves a file on this computer');
  const r = await fetch(facts.href, { credentials: 'include', signal: AbortSignal.timeout(60_000) });
  // A redirect may have led to another site.
  if (webOrigin(r.url) !== origin) await allowSite(r.url);
  if (!r.ok) throw new Error(`the site answered ${r.status}`);
  if (Number(r.headers.get('content-length')) > MAX_FILE) throw new Error(`the file is over ${sizeOf(MAX_FILE)}`);
  const blob = await r.blob();
  if (blob.size > MAX_FILE) throw new Error(`the file is over ${sizeOf(MAX_FILE)}`);
  return { file: await toBase64(blob), name: fileName(r.headers.get('content-disposition'), r.url) };
}

async function pdf(tabId) {
  await mask(tabId, true);
  try {
    const { data } = await debug(tabId, 'Page.printToPDF', { printBackground: true });
    await ready(tabId);
    if (data.length > MAX_FILE * 1.4) throw new Error(`the PDF is over ${sizeOf(MAX_FILE)}`);
    return { file: data, name: '' };
  } finally {
    await mask(tabId, false).catch(() => {});
  }
}

async function read(tabId, target) {
  if (!target) return page(tabId, 'text', null);
  const { ref } = await locate(tabId, target);
  const path = await page(tabId, 'foreign', ref);
  if (!path) return page(tabId, 'text', ref);
  // Reading a frame is how one asks for its site.
  const f = under(await roots(tabId), await ownerOf(tabId, ref), path);
  if (!f) throw new Error(`e${ref} is a frame that cannot be read`);
  await allowSite(f.origin);
  return inFrame(tabId, f, 'text', null);
}

async function find(tabId, text) {
  const all = await everywhere(tabId, 'findText', text);
  return { total: all.reduce((n, r) => n + r.total, 0), hits: all.flatMap((r) => r.hits).slice(0, 5) };
}

/** Closes a tab; one the user handed over is theirs, so that asks. */
async function close(tab) {
  const s = await state();
  if (tab.groupId !== s.group) await allowAction(webOrigin(tab.url), `close the tab "${tab.title}"`, 'is not in the Turbid group');
  await effect(() => chrome.tabs.remove(tab.id));
  shots.delete(tab.id);
}

async function press(tabId, combo) {
  keyEvent(combo);
  const active = async () => inFrame(tabId, await focused(tabId), 'activeFacts');
  const facts = await active();
  if (facts.blocked && typesText(combo)) throw new Error('a password or card field has the focus; ask the user to fill it in');
  const reason = keyReason(combo, facts);
  if (reason) {
    await allowAction(facts.origin, `press ${combo} in ${facts.role} "${facts.name}"`, reason);
    await scopedTab(tabId);
    if (!sameTarget(facts, await active())) throw new Error('the focus moved before the key; look again');
  }
  await effect(() => sendKey(tabId, combo));
}

async function fill(tabId, ref, text) {
  await debug(tabId, 'Page.enable');
  const done = await page(tabId, 'prepareFill', ref, text);
  if (done) return;
  await effect(() => (text ? debug(tabId, 'Input.insertText', { text }) : sendKey(tabId, 'Backspace')));
}

async function shot(tabId, target, region) {
  let clip = null;
  if (region) {
    const s = lastShot(tabId);
    if ((await page(tabId, 'doc')) !== s.doc) throw new Error('the page changed since the last shot; take another');
    const [x, y, width, height] = region.map((n) => n / s.scale);
    clip = { x: s.area.x + x, y: s.area.y + y, width, height };
  } else if (typeof target === 'number') {
    const b = await page(tabId, 'box', target);
    await sleep(60);
    const { x, y } = await outward(tabId, await ownerOf(tabId, target), b, false);
    const { cssLayoutViewport: v } = await debug(tabId, 'Page.getLayoutMetrics');
    clip = { x: x + v.pageX, y: y + v.pageY, width: b.width, height: b.height };
  } else if (target) {
    throw new Error('shot takes a ref, a name or a region x,y,width,height');
  }
  const { data, area, scale, doc } = await capture(tabId, clip, region ? ZOOM : 1);
  shots.set(tabId, { doc, area, scale });
  return data;
}

/** The width in a JPEG's header. */
function jpegWidth(data) {
  const b = Uint8Array.from(atob(data.slice(0, 65536 - (65536 % 4))), (c) => c.charCodeAt(0));
  for (let i = 2; i + 8 < b.length; i += 2 + b[i + 2] * 256 + b[i + 3]) {
    if (b[i + 1] >= 0xc0 && b[i + 1] <= 0xc2) return b[i + 7] * 256 + b[i + 8];
  }
  return null;
}

/** Image pixels per pixel asked for: more than one on a dense screen. */
let density = 1;

/** A JPEG of `clip` or of the window, with secrets hidden. */
async function capture(tabId, clip, zoom) {
  await mask(tabId, true);
  try {
    const { cssVisualViewport: v } = await debug(tabId, 'Page.getLayoutMetrics');
    const area = clip ?? { x: v.pageX, y: v.pageY, width: v.clientWidth, height: v.clientHeight };
    const want = Math.min(zoom, SHOT_WIDTH / Math.max(area.width, area.height, 1));
    const doc = await page(tabId, 'doc');
    let data;
    let scale;
    for (let i = 0; i < 2; i++) {
      ({ data } = await debug(tabId, 'Page.captureScreenshot', { format: 'jpeg', quality: 60, clip: { ...area, scale: want / density } }));
      scale = (jpegWidth(data) ?? area.width * want) / area.width;
      // Pixels cost tokens, and points are told in them.
      if (Math.abs(scale / want - 1) < 0.05 || area.width * want < 20) break;
      density *= scale / want;
    }
    // Not handed on if the tab moved to another site meanwhile.
    await ready(tabId);
    return { data, area, scale, doc };
  } finally {
    await mask(tabId, false).catch(() => {});
  }
}

// ---- recording

const films = new Map();

/** Adds what the tab shows now, while it is recorded. A picture that fails stops nothing. */
async function film(tabId) {
  const f = films.get(tabId);
  if (!f?.on) return null;
  try {
    const { data, scale } = await capture(tabId, null, 1);
    const frame = { data, scale, marks: [] };
    f.frames.push(frame);
    if (f.frames.length > MAX_FRAMES) { f.frames.shift(); f.lost++; }
    return frame;
  } catch {
    return null;
  }
}

async function record(tabId, m) {
  if (m.on) {
    films.set(tabId, { on: true, frames: [], lost: 0 });
    if (!(await film(tabId))) { films.delete(tabId); throw new Error('the tab could not be recorded'); }
    return { tab: tabId };
  }
  const f = films.get(tabId);
  if (!f) throw new Error('nothing was recorded in this tab; use record start');
  f.on = false;
  if (!m.save) return { tab: tabId };
  const images = [];
  for (const { data } of f.frames) {
    images.push(await createImageBitmap(await (await fetch(`data:image/jpeg;base64,${data}`)).blob()));
  }
  const width = Math.max(...images.map((i) => i.width));
  const height = Math.max(...images.map((i) => i.height));
  const ctx = new OffscreenCanvas(width, height).getContext('2d', { willReadFrequently: true });
  const gif = new Gif(width, height);
  images.forEach((image, i) => {
    const { marks, scale } = f.frames[i];
    ctx.fillStyle = '#fff';
    ctx.fillRect(0, 0, width, height);
    ctx.drawImage(image, 0, 0);
    marks.forEach((p, k) => {
      const [x, y] = [p.x * scale, p.y * scale];
      ctx.strokeStyle = ctx.fillStyle = '#f60';
      ctx.lineWidth = 3;
      if (k) { ctx.beginPath(); ctx.moveTo(marks[0].x * scale, marks[0].y * scale); ctx.lineTo(x, y); ctx.stroke(); }
      ctx.beginPath(); ctx.arc(x, y, 12, 0, 7); ctx.stroke();
      ctx.beginPath(); ctx.arc(x, y, 3, 0, 7); ctx.fill();
    });
    gif.add(ctx.getImageData(0, 0, width, height).data, i === images.length - 1 ? 2500 : marks.length ? 700 : 1200);
    image.close();
  });
  const file = gif.end();
  if (file.length > MAX_FILE) throw new Error(`the recording is over ${sizeOf(MAX_FILE)}`);
  return { tab: tabId, file: await toBase64(new Blob([file])), name: '', notes: f.lost ? [`only the last ${MAX_FRAMES} frames were kept`] : [] };
}

// ---- requests from the daemon

async function run(m) {
  const s = await state();
  if (s.stopped) throw new Error('the user stopped Turbid Navigate; they can resume it from the extension');
  notes = [];
  opened = [];

  if (m.op === 'tabs') {
    const tabs = [];
    for (const t of await chrome.tabs.query({})) {
      if (!(await inScope(t))) continue;
      const known = s.sites.concat(await alwaysSites()).includes(webOrigin(t.url));
      tabs.push({ id: t.id, title: known ? t.title : '(site not approved yet)', url: webOrigin(t.url) ?? '' });
    }
    return { tabs };
  }

  let tabId = m.tab;
  if (m.op === 'open') {
    if (tabId !== undefined && tabId !== null) await scopedTab(tabId);
    await allowSite(m.url);
    if (tabId === undefined || tabId === null) tabId = await newTab(m.url);
    else await effect(() => chrome.tabs.update(tabId, { url: m.url }));
    await settle(tabId);
    const out = await finish(tabId);
    await film(tabId);
    return out;
  }

  const tab = await ready(tabId);
  // Left alone for long, the debugger lets go of the tab and its phone's screen with it.
  if (phones.has(tabId)) await debug(tabId, 'Page.enable');
  switch (m.op) {
    case 'see': return finish(tabId);
    case 'close': await close(tab); return {};
    case 'pause': await sleep(Math.min(m.seconds, 10) * 1000); return finish(tabId);
    case 'window':
      await chrome.windows.update(tab.windowId, { state: 'normal' });
      // Chrome refuses a size that would put most of the window off the screen from where it is.
      await chrome.windows.update(tab.windowId, { width: m.width, height: m.height })
        .catch(() => chrome.windows.update(tab.windowId, { width: m.width, height: m.height, left: 0, top: 0 }));
      await settle(tabId);
      return finish(tabId);
    case 'console': return listed(tab, (log) => log.showConsole(m.text, m.errors));
    case 'network': return listed(tab, (log) => log.showNetwork(m.text));
    case 'response': return response(tab, m.n);
    case 'text': return { tab: tabId, text: await read(tabId, m.ref) };
    case 'find': return { tab: tabId, found: await find(tabId, m.text), snap: await snapshot(tabId) };
    case 'wait': {
      const end = Date.now() + WAIT_MS;
      while (Date.now() < end) {
        await ready(tabId);
        if ((await everywhere(tabId, 'shows', m.text).catch(() => [])).includes(true)) return finish(tabId);
        await sleep(200);
      }
      throw new Error(`"${m.text}" did not show within ${WAIT_MS / 1000} s`);
    }
  }

  // What follows needs the tab drawn: bring it to the front of its own window.
  if (!tab.active) await chrome.tabs.update(tabId, { active: true });
  acting = tabId;
  try {
    switch (m.op) {
      case 'record': return await record(tabId, m);
      case 'js': {
        const text = await js(tabId, m.code);
        await settle(tabId);
        await film(tabId);
        return { tab: tabId, text, notes, opened };
      }
      case 'pdf': return { tab: tabId, ...(await pdf(tabId)) };
      case 'download': return { tab: tabId, ...(await download(tabId, m.ref)) };
      case 'upload': await upload(tabId, m.ref, m.files, m.drop); break;
      case 'shot': return { tab: tabId, image: await shot(tabId, m.ref ?? null, m.region ?? null) };
      case 'back': await effect(() => chrome.tabs.goBack(tabId)); break;
      case 'forward': await effect(() => chrome.tabs.goForward(tabId)); break;
      case 'click': await click(tabId, m.ref, m); break;
      case 'hover': {
        const at = await aim(tabId, m.ref, 'hover', null);
        await effect(() => mouse(tabId, 'mouseMoved', at));
        break;
      }
      case 'drag': await drag(tabId, m.ref, m.onto); break;
      case 'type': await type(tabId, m.text); break;
      case 'fill': await fill(tabId, (await locate(tabId, m.ref)).ref, m.text); break;
      case 'select': await page(tabId, 'select', (await locate(tabId, m.ref)).ref, m.text); break;
      case 'press': for (let i = 0; i < (m.times ?? 1); i++) await press(tabId, m.key); break;
      case 'scroll':
        if (m.to === 'ref') await page(tabId, 'scrollTo', (await locate(tabId, m.ref)).ref);
        else await scroll(tabId, m.to, m.times ?? 1);
        break;
      case 'phone': await phone(tabId, m.size); break;
      default: throw new Error(`unknown operation ${m.op}; update the extension`);
    }
    await settle(tabId);
  } finally {
    acting = null;
  }
  return effect(async () => {
    const out = await finish(tabId);
    await film(tabId);
    return out;
  });
}

async function finish(tabId) {
  const out = { tab: tabId, snap: await snapshot(tabId) };
  if (notes.length) out.notes = notes;
  if (opened.length) out.opened = opened;
  return out;
}

// ---- the popup and the approval window

chrome.runtime.onMessage.addListener((m, sender, reply) => {
  if (sender.id !== chrome.runtime.id || !sender.url?.startsWith(chrome.runtime.getURL(''))) return false;
  (async () => {
    const s = await state();
    const a = m.id && asks.get(m.id);
    if (m.type === 'question') return a?.question ?? null;
    if (m.type === 'answer') { a?.finish(m.answer); return true; }
    if (m.type === 'hand') {
      s.handed = s.handed.filter((t) => t !== m.tab);
      if (m.on) s.handed.push(m.tab);
    }
    if (m.type === 'resume') s.stopped = false;
    if (m.type === 'stop') s.stopped = true;
    if (m.type === 'revoke') {
      s.sites = s.sites.filter((o) => o !== m.origin);
      s.dev = s.dev.filter((o) => o !== m.origin);
      await chrome.storage.local.set({ sites: (await alwaysSites()).filter((o) => o !== m.origin) });
    }
    await save();
    if (m.type === 'name') {
      const { me } = await chrome.storage.local.get('me');
      await chrome.storage.local.set({ me: { id: me?.id ?? crypto.randomUUID(), name: String(m.name).trim().slice(0, 40) || 'Chrome' } });
      if (port) await greet(port);
    }
    if (m.type === 'status') connect();
    const { me } = await chrome.storage.local.get('me');
    return { name: me?.name ?? 'Chrome', bridge, stopped: s.stopped, handed: s.handed, group: s.group, session: s.sites, dev: s.dev, always: await alwaysSites() };
  })().then(reply);
  return true;
});
