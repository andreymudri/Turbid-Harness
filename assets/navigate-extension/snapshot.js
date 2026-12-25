// Runs in the page's isolated world. Lists what a reader could act on or needs to notice:
// controls, headings, dialogs and alerts. Refs stay with their element for the document's life.
globalThis.__turbidNavigate ??= (() => {
  const NAME_MAX = 80;
  const VALUE_MAX = 60;
  const CONTROLS =
    'a[href],button,input,select,textarea,summary,[contenteditable=""],[contenteditable="true"],' +
    '[role=button],[role=link],[role=checkbox],[role=radio],[role=switch],[role=tab],' +
    '[role=menuitem],[role=menuitemcheckbox],[role=menuitemradio],[role=option],' +
    '[role=combobox],[role=textbox],[role=searchbox],[role=slider],[role=spinbutton]';
  const HEADINGS = 'h1,h2,h3,[role=heading]';
  const ALERTS = '[role=alert],[role=status],[aria-live=assertive]';
  const DIALOGS = 'dialog[open],[role=dialog],[role=alertdialog]';
  const SKIP = new Set(['SCRIPT', 'STYLE', 'NOSCRIPT', 'TEMPLATE', 'HEAD']);

  const ids = new WeakMap();
  const elements = new Map();
  let next = 1;
  // Tells this document from the next one in the same tab.
  const doc = `${performance.timeOrigin}-${Math.random().toString(36).slice(2)}`;

  // Refs go on counting from the tab's last document, so an old ref can never name a new element.
  const startAt = (n) => { if (n > next) next = n; };

  const refOf = (el) => {
    let id = ids.get(el);
    if (!id) {
      id = next++;
      ids.set(el, id);
      elements.set(id, new WeakRef(el));
    }
    return id;
  };

  const resolve = (id) => {
    const el = elements.get(id)?.deref();
    return el?.isConnected ? el : null;
  };

  const squash = (s, max) => {
    const t = (s ?? '').replace(/\s+/g, ' ').trim();
    return t.length > max ? t.slice(0, max - 1) + '…' : t;
  };

  const visible = (el) =>
    el.checkVisibility({ visibilityProperty: true, opacityProperty: true });

  // Secrets: never read, never filled.
  const blocked = (el) => {
    if (el.tagName !== 'INPUT' && el.tagName !== 'TEXTAREA') return false;
    if (el.type === 'password') return true;
    const auto = (el.getAttribute('autocomplete') ?? '').toLowerCase();
    if (/(^|\s)(cc-\S+|current-password|new-password|one-time-code)(\s|$)/.test(auto)) return true;
    const hint = `${el.name} ${el.id} ${el.getAttribute('aria-label') ?? ''} ${el.placeholder ?? ''}`;
    return /card.?(number|num|no)\b|\b(cvv2?|cvc2?|csc)\b|n[uú]mero do cart[aã]o|c[oó]digo de seguran[cç]a/i.test(hint);
  };

  const roleOf = (el) => {
    const explicit = el.getAttribute('role');
    if (explicit) return explicit.split(' ')[0];
    switch (el.tagName) {
      case 'A': return 'link';
      case 'BUTTON':
      case 'SUMMARY': return 'button';
      case 'SELECT': return 'select';
      case 'TEXTAREA': return 'textbox';
      case 'INPUT':
        if (['button', 'submit', 'reset', 'image'].includes(el.type)) return 'button';
        if (['checkbox', 'radio', 'file', 'range'].includes(el.type)) return el.type;
        return 'textbox';
      default: return el.isContentEditable ? 'textbox' : el.tagName.toLowerCase();
    }
  };

  // A label's own words, without the options or text of a control inside it.
  const labelText = (label) => {
    const walk = document.createTreeWalker(label, NodeFilter.SHOW_TEXT);
    let out = '';
    while (walk.nextNode()) {
      const parent = walk.currentNode.parentElement;
      if (!parent.closest('select,textarea,button,script,style') && visible(parent)) out += `${walk.currentNode.data} `;
    }
    return out;
  };

  const nameOf = (el) => {
    const by = el.getAttribute('aria-labelledby');
    if (by) {
      const root = el.getRootNode();
      const text = by.split(/\s+/).map((id) => root.getElementById?.(id)?.textContent ?? '').join(' ');
      if (text.trim()) return squash(text, NAME_MAX);
    }
    const field = /^(INPUT|SELECT|TEXTAREA)$/.test(el.tagName);
    const button = field && ['button', 'submit', 'reset'].includes(el.type);
    const candidates = [
      el.getAttribute('aria-label'),
      field && el.labels?.length ? [...el.labels].map(labelText).join(' ') : '',
      button ? el.value || el.type : '',
      field || el.isContentEditable ? '' : el.innerText,
      el.getAttribute('alt') ?? el.querySelector?.('img[alt]:not([alt=""])')?.alt,
      el.querySelector?.('svg title')?.textContent,
      el.getAttribute('title'),
      el.getAttribute('placeholder'),
      field ? el.name : '',
    ];
    return squash(candidates.find((c) => c && c.trim()), NAME_MAX);
  };

  const valueOf = (el, role) => {
    if (blocked(el)) return undefined;
    if (el.tagName === 'SELECT') return squash(el.selectedOptions[0]?.text, VALUE_MAX);
    if (role !== 'textbox' && role !== 'searchbox' && role !== 'combobox') return undefined;
    return squash(el.isContentEditable ? el.innerText : el.value, VALUE_MAX) || undefined;
  };

  const stateOf = (el) => {
    const s = [];
    if (el.disabled || el.getAttribute('aria-disabled') === 'true') s.push('disabled');
    if (el.checked || el.getAttribute('aria-checked') === 'true') s.push('checked');
    if (el.getAttribute('aria-selected') === 'true') s.push('selected');
    const expanded = el.getAttribute('aria-expanded');
    if (expanded === 'true' || (el.tagName === 'SUMMARY' && el.parentElement?.open)) s.push('open');
    if (el.required) s.push('required');
    if (blocked(el)) s.push('user-only');
    return s;
  };

  const zoneOf = (el, zone) => {
    if (el.matches(DIALOGS)) return 'dialog';
    if (zone === 'dialog') return zone;
    if (el.matches('nav,[role=navigation]')) return 'nav';
    if (el.matches('main,[role=main]')) return 'main';
    // A header or footer inside an article belongs to the article.
    if (el.matches('header,[role=banner]') && !el.closest('main,article,section')) return 'nav';
    if (el.matches('footer,[role=contentinfo]') && !el.closest('main,article,section')) return 'footer';
    if (el.matches('aside,[role=complementary]')) return 'aside';
    return zone;
  };

  // Where a frame is under this window, by position: [2, 0] is the first frame of the third.
  const framePath = (el) => {
    const path = [];
    for (let w = el.contentWindow; w && w !== window; w = w.parent) {
      const { parent } = w;
      let i = 0;
      while (i < parent.length && parent[i] !== w) i++;
      if (i === parent.length || parent === w) return null;
      path.unshift(i);
    }
    return path.length ? path : null;
  };

  const collect = () => {
    const nodes = [];
    let frames = 0;
    const walk = (el, zone) => {
      if (SKIP.has(el.tagName)) return;
      if (el.getAttribute('aria-hidden') === 'true') return;
      const style = getComputedStyle(el);
      if (style.display === 'none') return;
      zone = zoneOf(el, zone);
      if (el.tagName === 'IFRAME' || el.tagName === 'FRAME') {
        const body = (() => { try { return el.contentDocument?.body; } catch { return null; } })();
        if (body) walk(body, zone);
        else if (visible(el) && el.clientWidth > 50 && el.clientHeight > 50) {
          // The extension fills in what is inside, when the user allows that site.
          const path = framePath(el);
          if (path) nodes.push({ r: refOf(el), k: 'frame', n: '', z: zone, path });
          else frames++;
        }
        return;
      }
      if (el.matches(CONTROLS) && el.type !== 'hidden') {
        if (visible(el)) {
          const role = roleOf(el);
          const node = { r: refOf(el), k: role, n: nameOf(el), z: zone };
          const v = valueOf(el, role);
          const s = stateOf(el);
          if (v !== undefined) node.v = v;
          if (s.length) node.s = s;
          nodes.push(node);
        }
        // A link or button is one line; anything inside it is already its name.
        if (!el.isContentEditable && !el.querySelector(CONTROLS)) return;
      } else if (el.matches(HEADINGS)) {
        const n = visible(el) ? squash(el.innerText, NAME_MAX) : '';
        if (n) nodes.push({ r: refOf(el), k: 'heading', n, z: zone });
      } else if (el.matches(ALERTS)) {
        const n = visible(el) ? squash(el.innerText, 200) : '';
        if (n) nodes.push({ r: refOf(el), k: 'alert', n, z: zone });
      }
      for (const child of (el.shadowRoot ?? el).children) walk(child, zone);
      if (el.shadowRoot) for (const child of el.children) walk(child, zone);
    };
    if (document.body) walk(document.body, 'main');
    return { doc, next, url: location.href, title: squash(document.title, 120), nodes, frames };
  };

  return { CONTROLS, doc, startAt, last: () => next, framePath, collect, refOf, resolve, blocked, roleOf, nameOf, visible, squash };
})();
