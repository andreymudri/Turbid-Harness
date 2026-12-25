// Runs in the page's isolated world, after snapshot.js: finds and describes one element.
globalThis.__turbidPage ??= (() => {
  const nav = globalThis.__turbidNavigate;
  const need = (id) => {
    const el = nav.resolve(id);
    if (!el) throw new Error(`e${id} is no longer on the page`);
    return el;
  };
  const view = (el) => el.ownerDocument.defaultView;

  const isSearch = (form) => {
    if (!form || form.querySelector('input[type=password]')) return false;
    if (form.matches('[role=search]') || form.closest('[role=search],search')) return true;
    const typed = [...form.elements].filter((e) =>
      (e.tagName === 'INPUT' && ['text', 'search', 'email', 'tel', 'url', 'number'].includes(e.type)) ||
      e.tagName === 'TEXTAREA');
    return form.method === 'get' && typed.length === 1 &&
      (typed[0].type === 'search' || /^(q|s|query|search|busca|pesquisa|term|termo)$/i.test(typed[0].name));
  };

  const describe = (el) => {
    // A label or an icon acts on the control around it or tied to it.
    const control = el.closest('button,a[href],input,select,textarea,summary,[role=button],[role=link]') ?? el;
    const form = control.form ?? control.closest('form');
    const button = /^(BUTTON|INPUT)$/.test(control.tagName);
    return {
      // Whether it is something meant to be acted on, for points that hit just anything.
      control: control.matches(nav.CONTROLS),
      blank: el === document.body || el === document.documentElement,
      role: nav.roleOf(control),
      name: nav.nameOf(control),
      href: control.href ? String(control.href) : null,
      action: form ? String(form.getAttribute('action') ?? '') : null,
      submits: Boolean(form && button && ['submit', 'image'].includes(control.type)),
      inForm: Boolean(form),
      searchForm: isSearch(form),
      multiline: control.tagName === 'TEXTAREA' || control.isContentEditable,
      blocked: nav.blocked(control),
      disabled: Boolean(control.disabled) || control.getAttribute('aria-disabled') === 'true',
      type: control.type ?? null,
      origin: location.origin,
    };
  };

  const deepActive = () => {
    let el = document.activeElement;
    for (;;) {
      let inner = el?.shadowRoot?.activeElement;
      try { inner ??= el?.contentDocument?.activeElement; } catch { /* another site */ }
      if (!inner) return el;
      el = inner;
    }
  };

  // The point to click, in the top frame's coordinates. Fails when something covers it.
  const point = (id) => {
    const el = need(id);
    el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
    if (!nav.visible(el)) throw new Error(`e${id} is not visible`);
    const rects = [...el.getClientRects()].filter((r) => r.width > 0 && r.height > 0);
    if (!rects.length) throw new Error(`e${id} has no size`);
    let cover = null;
    for (const r of rects) {
      const x = r.left + r.width / 2;
      const y = r.top + r.height / 2;
      const hit = el.getRootNode().elementFromPoint(x, y);
      if (hit && (el.contains(hit) || hit.contains(el) || [...(el.labels ?? [])].some((l) => l.contains(hit)))) {
        let [px, py] = [x, y];
        for (let w = view(el); w.frameElement; w = w.parent) {
          const f = w.frameElement.getBoundingClientRect();
          px += f.left + w.frameElement.clientLeft;
          py += f.top + w.frameElement.clientTop;
        }
        return { x: px, y: py };
      }
      cover ??= hit;
    }
    const by = cover ? `${cover.tagName.toLowerCase()} "${nav.squash(cover.innerText, 40)}"` : 'the edge of the page';
    throw new Error(`e${id} is covered by ${by}`);
  };

  // What is at a point of the page, given in its coordinates when document `doc` was shot.
  const at = (x, y, doc) => {
    if (doc !== nav.doc) throw new Error('the page changed since the last shot; take another');
    if (x < scrollX || y < scrollY || x >= scrollX + innerWidth || y >= scrollY + innerHeight) {
      scrollTo({ left: x - innerWidth / 2, top: y - innerHeight / 2, behavior: 'instant' });
    }
    const here = { x: x - scrollX, y: y - scrollY };
    let el = document.elementFromPoint(here.x, here.y);
    for (let [px, py] = [here.x, here.y]; el;) {
      let inner = el.shadowRoot?.elementFromPoint(px, py);
      try {
        if (!inner && el.contentDocument) {
          const f = el.getBoundingClientRect();
          px -= f.left + el.clientLeft;
          py -= f.top + el.clientTop;
          inner = el.contentDocument.elementFromPoint(px, py);
        }
      } catch { /* another site */ }
      if (!inner || inner === el) break;
      el = inner;
    }
    if (!el) throw new Error('nothing is at that point');
    return { ref: nav.refOf(el), ...here };
  };

  // The middle of an element as the window stands, and whether that is in the window.
  const spot = (id) => {
    const r = need(id).getBoundingClientRect();
    const [x, y] = [r.left + r.width / 2, r.top + r.height / 2];
    return { x, y, seen: x >= 0 && y >= 0 && x < innerWidth && y < innerHeight };
  };

  const box = (id) => {
    const el = need(id);
    el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
    const r = el.getBoundingClientRect();
    return { x: r.left + scrollX, y: r.top + scrollY, width: r.width, height: r.height };
  };

  const checkField = (el, id) => {
    if (nav.blocked(el)) throw new Error(`e${id} is a password or card field; ask the user to fill it in`);
    if (el.disabled || el.readOnly) throw new Error(`e${id} cannot be edited`);
  };

  const checkFiles = (id, count) => {
    const el = need(id);
    if (el.tagName !== 'INPUT' || el.type !== 'file') throw new Error(`e${id} is not a file field; find it, or use drop for a drop area`);
    if (count > 1 && !el.multiple) throw new Error(`e${id} takes one file`);
  };
  // A field nobody sees, to turn paths into files the page can be given.
  let hidden = null;
  const dropField = () => {
    hidden = document.createElement('input');
    hidden.type = 'file';
    hidden.multiple = true;
    return hidden;
  };
  const sentFiles = (id, sizes) => {
    const el = id === null ? hidden : need(id);
    const got = [...el.files].map((f) => f.size);
    // Some pages take the files and clear the field at once.
    if (id !== null && !got.length) return;
    if (got.join() !== sizes.join()) {
      el.value = '';
      throw new Error('a file changed after it was approved');
    }
  };
  const drop = (id) => {
    const el = need(id);
    const data = new DataTransfer();
    for (const f of hidden.files) data.items.add(f);
    hidden = null;
    const r = el.getBoundingClientRect();
    const at = { clientX: r.left + r.width / 2, clientY: r.top + r.height / 2 };
    for (const type of ['dragenter', 'dragover', 'drop']) {
      el.dispatchEvent(new DragEvent(type, { bubbles: true, cancelable: true, composed: true, dataTransfer: data, ...at }));
    }
  };

  const checkFocus = () => {
    const el = deepActive();
    if (!el || nav.blocked(el)) throw new Error('a password or card field has the focus; ask the user to fill it in');
    const typed = el.isContentEditable || el.tagName === 'TEXTAREA' ||
      (el.tagName === 'INPUT' && !['checkbox', 'radio', 'file', 'button', 'submit', 'reset', 'image', 'range', 'color'].includes(el.type));
    if (!typed) throw new Error('no text field has the focus; click one first, or use press');
    if (el.disabled || el.readOnly) throw new Error('the field with the focus cannot be edited');
  };

  // Scrolls what is in the middle of the window, or the page when that cannot scroll that way.
  const scroll = (to, times) => {
    const side = to === 'left' || to === 'right';
    const sign = to === 'down' || to === 'right' ? 1 : -1;
    const room = (el) => {
      const [pos, size, all] = side ? [el.scrollLeft, el.clientWidth, el.scrollWidth] : [el.scrollTop, el.clientHeight, el.scrollHeight];
      return sign > 0 ? pos + size < all - 1 : pos > 0;
    };
    let el = document.elementFromPoint(innerWidth / 2, innerHeight / 2);
    while (el && el !== document.body && el !== document.documentElement) {
      const flow = getComputedStyle(el)[side ? 'overflowX' : 'overflowY'];
      if (/auto|scroll/.test(flow) && room(el)) break;
      el = el.parentElement ?? el.getRootNode().host;
    }
    const top = !el || el === document.body || el === document.documentElement;
    const box = top ? window : el;
    const step = 0.8 * sign * times * (side ? (top ? innerWidth : el.clientWidth) : (top ? innerHeight : el.clientHeight));
    box.scrollBy({ [side ? 'left' : 'top']: step, behavior: 'instant' });
  };

  // Selects the field's content, for the typed text to replace. True when the value was set
  // directly, for pickers that cannot be typed into.
  const prepareFill = (id, text) => {
    const el = need(id);
    checkField(el, id);
    if (el.tagName === 'INPUT') {
      if (['checkbox', 'radio', 'file', 'button', 'submit', 'reset', 'image'].includes(el.type)) {
        throw new Error(`e${id} takes no text`);
      }
      if (['date', 'time', 'month', 'week', 'datetime-local', 'color', 'range'].includes(el.type)) {
        Object.getOwnPropertyDescriptor(view(el).HTMLInputElement.prototype, 'value').set.call(el, text);
        if (el.value !== text) throw new Error(`e${id} (${el.type}) did not accept "${text}"`);
        el.dispatchEvent(new Event('input', { bubbles: true }));
        el.dispatchEvent(new Event('change', { bubbles: true }));
        return true;
      }
    } else if (el.tagName !== 'TEXTAREA' && !el.isContentEditable) {
      throw new Error(`e${id} is not a text field`);
    }
    el.focus();
    if (el.isContentEditable) view(el).getSelection().selectAllChildren(el);
    else el.select();
    if (deepActive() !== el && !el.contains(deepActive())) throw new Error(`e${id} did not take the focus`);
    return false;
  };

  const select = (id, option) => {
    const el = need(id);
    if (el.tagName !== 'SELECT') throw new Error(`e${id} is not a select; click it and then the option`);
    if (el.disabled) throw new Error(`e${id} is disabled`);
    const want = option.trim().toLowerCase();
    const found = [...el.options].find((o) => o.text.trim().toLowerCase() === want || o.value === option);
    if (!found) {
      const all = [...el.options].slice(0, 20).map((o) => `"${nav.squash(o.text, 40)}"`).join(', ');
      throw new Error(`no option "${option}"; it has ${all}`);
    }
    found.selected = true;
    el.dispatchEvent(new Event('input', { bubbles: true }));
    el.dispatchEvent(new Event('change', { bubbles: true }));
  };

  const bodyText = () => document.body?.innerText ?? '';

  const text = (id) => {
    const el = id ? need(id) : document.querySelector('main,[role=main],article') ?? document.body;
    if (nav.blocked(el)) throw new Error(`e${id} is a password or card field and is not read`);
    const raw = 'value' in el && typeof el.value === 'string' ? el.value : el.innerText;
    return raw.replace(/[ \t\u00a0]+/g, ' ').replace(/ ?\n ?/g, '\n').replace(/\n{3,}/g, '\n\n').trim();
  };

  // Up to five places where `query` shows, with some text around each.
  const findText = (query) => {
    const all = bodyText().replace(/\s+/g, ' ');
    const low = all.toLowerCase();
    const want = query.toLowerCase();
    const hits = [];
    let total = 0;
    for (let i = low.indexOf(want); i >= 0; i = low.indexOf(want, i + want.length)) {
      total++;
      const last = hits.at(-1);
      if (hits.length < 5 && (!last || i > last.end)) {
        hits.push({ text: all.slice(Math.max(0, i - 80), i + want.length + 80), end: i + want.length + 80 });
      }
    }
    return { total, hits: hits.map((h) => h.text) };
  };

  const quiet = (still, max) => new Promise((done) => {
    let timer = setTimeout(finish, still);
    const cap = setTimeout(finish, max);
    const watch = new MutationObserver(() => { clearTimeout(timer); timer = setTimeout(finish, still); });
    watch.observe(document, { subtree: true, childList: true, attributes: true, characterData: true });
    function finish() { watch.disconnect(); clearTimeout(timer); clearTimeout(cap); done(true); }
  });

  // Hides what is written in secret fields while a screenshot is taken.
  const maskSecrets = (on) => {
    for (const el of document.querySelectorAll('input,textarea')) {
      if (nav.blocked(el)) el.style.webkitTextSecurity = on ? 'disc' : '';
    }
  };

  return {
    facts: (id) => describe(need(id)),
    activeFacts: () => describe(deepActive() ?? document.body),
    shows: (t) => bodyText().toLowerCase().includes(t.toLowerCase()),
    scrollTo: (id) => need(id).scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' }),
    doc: () => nav.doc,
    checkFiles, dropField, sentFiles, drop,
    at, spot, checkFocus, scroll, point, box, prepareFill, select, text, findText, quiet, maskSecrets,
  };
})();
