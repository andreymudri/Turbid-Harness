// What a tab's console and network lists keep and show. Fed with the debugger's events; no
// browser API here, so it can be tested without one.

const MAX_ENTRIES = 500;
const SHOWN = 40;
const LINE = 300;
const SECRET_NAME = /pass|pwd|secret|token|auth|session|credential|signature|jwt|otp|api[-_]?key|access[-_]?key|private[-_]?key|^(?:sid|sig|key|code|state)$/i;
const QUIET = new Set(['Script', 'Stylesheet', 'Image', 'Font', 'Media', 'Manifest']);

const cut = (s, n = LINE) => (s.length > n ? `${s.slice(0, n)}…` : s);
const size = (n) => (n < 1024 ? `${n} B` : `${(n / 1024).toFixed(1)} KB`);
/** Long, and with letters and digits mixed as no word or number has them. */
const random = (s) => /^[\w+/=.~-]{24,}$/.test(s) && /\d/.test(s) && /[a-z]/i.test(s) && !/^[\da-f]{8}(-[\da-f]{4}){3}-[\da-f]{12}$/i.test(s);

/** `text` without what looks like a credential. A heuristic: it can miss one. */
export function redact(text) {
  return text
    .replace(/\beyJ[\w-]{8,}\.[\w-]+(?:\.[\w-]*)?/g, '[hidden]')
    .replace(/\b(bearer|basic)\s+[\w+/=.~-]{8,}/gi, '$1 [hidden]')
    .replace(/(["']?)([\w-]{2,40})\1(\s*[:=]\s*)("[^"]*"|'[^']*'|[^\s,;&}"']+)/g, (all, q, name, sep) =>
      (SECRET_NAME.test(name) ? `${q}${name}${q}${sep}[hidden]` : all));
}

/** An address as shown: short for the page's own site, and without credentials. */
export function address(url, origin) {
  let u;
  try { u = new URL(url); } catch { return cut(redact(url), 60); }
  if (!/^https?:$/.test(u.protocol)) return cut(url, 40);
  const query = [...u.searchParams].map(([k, v]) => `${k}=${SECRET_NAME.test(k) || random(v) ? '[hidden]' : v}`).join('&');
  return cut(redact(`${u.origin === origin ? '' : u.origin}${u.pathname}`) + (query && `?${query}`), 160);
}

/** A console argument as text. */
function show(a) {
  if (a.type === 'string') return a.value;
  if (a.unserializableValue) return a.unserializableValue;
  if (a.preview && !['error', 'node'].includes(a.subtype)) {
    const list = a.preview.subtype === 'array';
    const parts = a.preview.properties.map((p) => (list ? '' : `${p.name}: `) + (p.value ?? p.type));
    if (a.preview.overflow) parts.push('…');
    return list ? `[${parts.join(', ')}]` : `{${parts.join(', ')}}`;
  }
  return a.description ?? String(a.value ?? a.type);
}

const place = (f) => (f?.url ? ` (${cut(f.url.split(/[?#]/)[0].split('/').at(-1) || '/', 40)}:${f.lineNumber + 1})` : '');

export class Log {
  constructor(origin) {
    this.origin = origin;
    this.console = [];
    this.network = [];
    this.open = new Map();
    this.last = 0;
  }

  #keep(list, entry) {
    list.push(entry);
    if (list.length > MAX_ENTRIES) {
      const gone = list.shift();
      if (this.open.get(gone.id) === gone) this.open.delete(gone.id);
    }
  }

  #say(level, text, time) {
    // Turning the console on again tells everything a second time.
    if (this.console.some((e) => e.time === time && e.text === text)) return;
    this.#keep(this.console, { level, text, time });
  }

  /** The tab shows another document: one of another site must not tell of the last. */
  moved(origin, loader) {
    if (origin === this.origin) return;
    this.origin = origin;
    this.console = [];
    this.network = this.network.filter((e) => e.loader === loader);
    this.open = new Map(this.network.map((e) => [e.id, e]));
  }

  event(method, p) {
    const e = this.open.get(p.requestId);
    switch (method) {
      case 'Runtime.consoleAPICalled':
        if (['clear', 'endGroup'].includes(p.type)) return;
        this.#say(p.type === 'assert' ? 'error' : p.type, redact(p.args.map(show).join(' ')) + place(p.stackTrace?.callFrames[0]), p.timestamp);
        return;
      case 'Runtime.exceptionThrown': {
        const d = p.exceptionDetails;
        const what = d.exception?.description?.split('\n')[0] ?? (d.exception ? show(d.exception) : d.text);
        this.#say('error', redact(`uncaught ${what}`) + place(d), p.timestamp);
        return;
      }
      case 'Network.requestWillBeSent': {
        if (e && p.redirectResponse) Object.assign(e, { status: p.redirectResponse.status, redirected: true });
        const entry = { n: ++this.last, id: p.requestId, loader: p.loaderId, method: p.request.method, url: p.request.url, type: p.type ?? 'Other', start: p.timestamp };
        this.open.set(p.requestId, entry);
        this.#keep(this.network, entry);
        return;
      }
      case 'Network.responseReceived':
        if (e) Object.assign(e, { status: p.response.status, mime: p.response.mimeType, type: p.type ?? e.type });
        return;
      case 'Network.loadingFinished':
        if (e) Object.assign(e, { done: true, size: p.encodedDataLength, ms: Math.round((p.timestamp - e.start) * 1000) });
        return;
      case 'Network.loadingFailed':
        if (e) e.failed = p.canceled ? 'canceled' : p.blockedReason ?? p.errorText;
    }
  }

  /** The newest lines with `text` in them (`a|b` for either), of `lines`. */
  static #newest(lines, text, none) {
    const words = text?.toLowerCase().split('|').filter(Boolean);
    const all = words?.length ? lines.filter((l) => words.some((w) => l.toLowerCase().includes(w))) : lines;
    if (!all.length) return none;
    const more = all.length - SHOWN;
    return (more > 0 ? `… ${more} older; filter by text\n` : '') + all.slice(-SHOWN).join('\n');
  }

  showConsole(text, errors) {
    const lines = [];
    let last = null;
    // Some arrive late, after a look at what they hold.
    for (const e of this.console.toSorted((a, b) => a.time - b.time)) {
      if (errors && e.level !== 'error') continue;
      const line = `${e.level === 'log' ? '' : `[${e.level}] `}${cut(e.text)}`;
      if (last?.line === line) { last.times++; lines[lines.length - 1] = `${line} x${last.times}`; continue; }
      last = { line, times: 1 };
      lines.push(line);
    }
    return Log.#newest(lines, text, 'no such console messages');
  }

  showNetwork(text) {
    if (!this.last) return 'recording from now on; reload or act, then use network again';
    // Files of the page itself are most of the list and seldom the question.
    const quiet = (e) => !text && QUIET.has(e.type) && !e.failed && !(e.status >= 400);
    const shown = this.network.filter((e) => !quiet(e));
    const lines = shown.map((e) => {
      const how = e.failed ?? e.status ?? 'pending';
      const end = e.done && !e.redirected ? ` ${size(e.size)} ${e.ms} ms` : '';
      return `${e.n} ${e.method} ${how} ${e.type.toLowerCase()} ${address(e.url, this.origin)}${end}`;
    });
    const hidden = this.network.length - shown.length;
    return Log.#newest(lines, text, 'no such requests')
      + (hidden ? `\n(${hidden} scripts, styles, images and fonts left out; network 'text' finds them too)` : '');
  }

  /** The request a body can be asked for by its number. */
  request(n) {
    const e = this.network.find((r) => r.n === n);
    if (!e) throw new Error(`there is no request ${n}; see network`);
    if (e.redirected) throw new Error(`request ${n} was a redirect and has no body`);
    if (!e.done) throw new Error(`request ${n} ${e.failed ? `failed: ${e.failed}` : 'is not finished'}`);
    return e;
  }
}
