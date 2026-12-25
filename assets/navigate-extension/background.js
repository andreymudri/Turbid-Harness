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

async function allowSite(url) {
  const origin = webOrigin(url);
  if (!origin) throw new Error('only http and https pages can be used');
  const s = await state();
  if (s.sites.includes(origin) || (await alwaysSites()).includes(origin)) return;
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

async function inject(tabId) {
  await chrome.scripting.executeScript({ target: { tabId }, files: ['snapshot.js', 'page.js'] });
}

/** Calls `fn` of page.js in the tab, with its error as ours. */
async function page(tabId, fn, ...args) {
  await inject(tabId);
  const [{ result }] = await chrome.scripting.executeScript({
    target: { tabId },
    func: async (name, a) => {
      const origin = location.origin;
      try { return { origin, value: await globalThis.__turbidPage[name](...a) }; }
      catch (e) { return { origin, error: e.message }; }
    },
    args: [fn, args],
  });
  if (!result) throw new Error('the page went away');
  // The tab may have moved to another site since it was checked. `quiet` tells nothing of the page.
  if (fn !== 'quiet') await allowSite(result.origin);
  if (result.error) throw new Error(result.error);
  return result.value;
}

/** The tab, once it is in scope and its site is approved. */
async function ready(tabId) {
  const tab = await scopedTab(tabId);
  await allowSite(tab.url || tab.pendingUrl);
  return tab;
}

async function snapshot(tabId) {
  const tab = await ready(tabId);
  await inject(tabId);
  const s = await state();
  const [{ result }] = await chrome.scripting.executeScript({
    target: { tabId },
    func: (n) => { globalThis.__turbidNavigate.startAt(n); return globalThis.__turbidNavigate.collect(); },
    args: [s.next[tabId] ?? 1],
  });
  if (!result) throw new Error('the page could not be read');
  // The page may have moved on after the check above.
  if (webOrigin(result.url) !== webOrigin(tab.url)) return snapshot(tabId);
  s.next[tabId] = result.next;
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
  }
  clearTimeout(attached.get(tabId));
  attached.set(tabId, setTimeout(() => {
    attached.delete(tabId);
    logs.delete(tabId);
    chrome.debugger.detach({ tabId }).catch(() => {});
  }, logs.has(tabId) ? LOG_MS : DETACH_MS));
  return chrome.debugger.sendCommand({ tabId }, method, params);
}
chrome.debugger.onDetach.addListener(async ({ tabId }, reason) => {
  clearTimeout(attached.get(tabId));
  attached.delete(tabId);
  logs.delete(tabId);
  if (reason === 'canceled_by_user') {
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
  const { ref, x, y } = await page(tabId, 'at', s.area.x + target.x / s.scale, s.area.y + target.y / s.scale, s.doc);
  return { ref, at: { x, y } };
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
  const spot = again.at ?? await page(tabId, 'point', ref);
  // The page had time to change while the user was reading.
  if (again.ref !== ref || !sameTarget(facts, await page(tabId, 'facts', ref))) {
    throw new Error(`${at ? 'what is at that point' : `e${ref}`} changed before the ${verb}; look again`);
  }
  return spot;
}

const actReason = (facts, at) => (at ? pointReason(facts) : clickReason(facts));
/** The console and network of the tabs where a step asked for them. */
const logs = new Map();
const mouse = (tabId, type, at, more = {}) => debug(tabId, 'Input.dispatchMouseEvent', { type, ...at, ...more });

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
    const now = await page(tabId, 'point', first.ref);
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
  const s = typeof from === 'number' ? await page(tabId, 'spot', from) : { ...start, seen: true };
  const e = typeof onto === 'number' ? await page(tabId, 'spot', onto) : { ...(await locate(tabId, onto)).at, seen: true };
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
  await page(tabId, 'checkFocus');
  await debug(tabId, 'Page.enable');
  await effect(() => debug(tabId, 'Input.insertText', { text }));
}

/** The id of the page's own script world or, with `ours`, of the one page.js is in. */
async function world(tabId, ours) {
  const { frameTree } = await debug(tabId, 'Page.getFrameTree');
  const mine = chrome.runtime.getURL('').slice(0, -1);
  let found = null;
  const see = (source, method, p) => {
    if (source.tabId !== tabId || method !== 'Runtime.executionContextCreated') return;
    const { origin, auxData: a, uniqueId } = p.context;
    if (a?.frameId === frameTree.frame.id && (ours ? origin === mine : a.isDefault)) found = { origin, id: uniqueId };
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

/** Runs `code` where page.js is, and gives a handle to the result. */
async function handle(tabId, code) {
  await inject(tabId);
  try {
    const { id } = await world(tabId, true);
    const { result, exceptionDetails } = await debug(tabId, 'Runtime.evaluate', { expression: code, uniqueContextId: id });
    if (exceptionDetails || !result.objectId) throw new Error('the target could not be reached');
    return result.objectId;
  } finally {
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
    const { origin, id } = await world(tabId, false);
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
  const field = await handle(tabId, drop ? '__turbidPage.dropField()' : `__turbidNavigate.resolve(${Number(ref)})`);
  await effect(async () => {
    await debug(tabId, 'DOM.setFileInputFiles', { objectId: field, files: files.map((f) => f.path) });
    // Between the question and here a file may have been replaced.
    await page(tabId, 'sentFiles', drop ? null : ref, files.map((f) => f.size));
    if (drop) await page(tabId, 'drop', ref);
  });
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
  await page(tabId, 'maskSecrets', true);
  try {
    const { data } = await debug(tabId, 'Page.printToPDF', { printBackground: true });
    await ready(tabId);
    if (data.length > MAX_FILE * 1.4) throw new Error(`the PDF is over ${sizeOf(MAX_FILE)}`);
    return { file: data, name: '' };
  } finally {
    await page(tabId, 'maskSecrets', false).catch(() => {});
  }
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
  const facts = await page(tabId, 'activeFacts');
  if (facts.blocked && typesText(combo)) throw new Error('a password or card field has the focus; ask the user to fill it in');
  const reason = keyReason(combo, facts);
  if (reason) {
    await allowAction(facts.origin, `press ${combo} in ${facts.role} "${facts.name}"`, reason);
    await scopedTab(tabId);
    if (!sameTarget(facts, await page(tabId, 'activeFacts'))) throw new Error('the focus moved before the key; look again');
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
    clip = await page(tabId, 'box', target);
  } else if (target) {
    throw new Error('shot takes a ref, a name or a region x,y,width,height');
  }
  const { data, area, scale, doc } = await capture(tabId, clip, region ? ZOOM : 1);
  shots.set(tabId, { doc, area, scale });
  return data;
}

/** A JPEG of `clip` or of the window, with secrets hidden. */
async function capture(tabId, clip, zoom) {
  await page(tabId, 'maskSecrets', true);
  try {
    const { cssVisualViewport: v } = await debug(tabId, 'Page.getLayoutMetrics');
    const area = clip ?? { x: v.pageX, y: v.pageY, width: v.clientWidth, height: v.clientHeight };
    const scale = Math.min(zoom, SHOT_WIDTH / Math.max(area.width, area.height, 1));
    const doc = await page(tabId, 'doc');
    const { data } = await debug(tabId, 'Page.captureScreenshot', { format: 'jpeg', quality: 60, clip: { ...area, scale } });
    // Not handed on if the tab moved to another site meanwhile.
    await ready(tabId);
    return { data, area, scale, doc };
  } finally {
    await page(tabId, 'maskSecrets', false).catch(() => {});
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
  switch (m.op) {
    case 'see': return finish(tabId);
    case 'close': await close(tab); return {};
    case 'pause': await sleep(Math.min(m.seconds, 10) * 1000); return finish(tabId);
    case 'window':
      await chrome.windows.update(tab.windowId, { state: 'normal' });
      await chrome.windows.update(tab.windowId, { width: m.width, height: m.height });
      await settle(tabId);
      return finish(tabId);
    case 'console': return listed(tab, (log) => log.showConsole(m.text, m.errors));
    case 'network': return listed(tab, (log) => log.showNetwork(m.text));
    case 'response': return response(tab, m.n);
    case 'text': return { tab: tabId, text: await page(tabId, 'text', m.ref ? (await locate(tabId, m.ref)).ref : null) };
    case 'find': return { tab: tabId, found: await page(tabId, 'findText', m.text), snap: await snapshot(tabId) };
    case 'wait': {
      const end = Date.now() + WAIT_MS;
      while (Date.now() < end) {
        await ready(tabId);
        if (await page(tabId, 'shows', m.text).catch(() => false)) return finish(tabId);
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
        else await page(tabId, 'scroll', m.to, m.times ?? 1);
        break;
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
