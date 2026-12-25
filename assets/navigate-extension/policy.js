// What needs the user's approval. Pure functions, so they can be tested without a browser.
// The word lists are a heuristic: they can miss a control, and ask about a harmless one.

const WORDS =
  'buy|purchase|pay|order|checkout|check out|subscribe|unsubscribe|donate|book|reserve|send|submit|' +
  'post|publish|tweet|reply|share|delete|remove|erase|discard|confirm|accept|agree|authorize|' +
  'authorise|allow|grant|approve|transfer|withdraw|invite|merge|deploy|sign up|register|' +
  'create account|cancel (?:order|subscription|account|plan)|close account|' +
  'comprar|compre|pagar|pague|finalizar|encomendar|assinar|assine|doar|reservar|enviar|envie|' +
  'publicar|postar|responder|compartilhar|excluir|apagar|remover|deletar|descartar|confirmar|' +
  'aceitar|aceito|concordo|concordar|autorizar|permitir|conceder|aprovar|transferir|sacar|' +
  'convidar|cadastrar|cadastre-se|inscrever|inscreva-se|criar conta|encerrar conta|' +
  'cancelar (?:pedido|assinatura|conta|plano)';
const SENSITIVE = new RegExp(`(?<![\\p{L}\\p{N}])(?:${WORDS})(?![\\p{L}\\p{N}])`, 'iu');
// A longer link is most likely a headline.
const LINK_WORDS = 4;

export const webOrigin = (url) => {
  try {
    const u = new URL(url);
    return u.protocol === 'http:' || u.protocol === 'https:' ? u.origin : null;
  } catch {
    return null;
  }
};

const soundsSensitive = (f) => {
  const name = f.name ?? '';
  if (f.role === 'link' && name.split(/\s+/).length > LINK_WORDS) return false;
  return SENSITIVE.test(name);
};

/** Why clicking the element described by `f` (see page.js `facts`) needs approval, or null. */
export function clickReason(f) {
  if (f.role === 'iframe' || f.role === 'frame') return 'is a page of another site that Turbid has not read';
  if (f.submits && !f.searchForm) return 'submits a form';
  if (soundsSensitive(f)) return 'may buy, send, publish, delete or grant something';
  if (f.role === 'button' && !f.name) return 'is a button without a name';
  return null;
}

/** The same for whatever is at a point: it may be drawn, or made of parts without a role. */
export function pointReason(f) {
  if (!f.control && !f.blank && (!f.name || ['canvas', 'iframe', 'embed', 'object'].includes(f.role))) {
    return 'is at a place Turbid cannot describe';
  }
  return clickReason(f);
}

/** Why pressing `key` with the element `f` focused needs approval, or null. */
export function keyReason(key, f) {
  const base = key.split('+').at(-1);
  if (base === 'Enter') {
    if (f.role === 'button' || f.role === 'link') return clickReason(f);
    if (f.searchForm) return null;
    if (f.inForm) return 'submits a form';
    if (f.multiline) return 'may send what is written';
    return null;
  }
  if (base === 'Space' && f.role === 'button') return clickReason(f);
  return null;
}

/** Keys that put a character in a field; never sent to a secret field. */
export const typesText = (key) => key.length === 1 || key === 'Space';

/** What must not change between the approval and the action. */
export const sameTarget = (a, b) =>
  ['role', 'name', 'href', 'action', 'submits', 'origin'].every((k) => a[k] === b[k]);

/** The name of a downloaded file: what the site says, else the end of its address. */
export function fileName(disposition, url) {
  const long = /filename\*\s*=\s*[\w-]+'[^']*'([^;]+)/i.exec(disposition ?? '');
  const short = /filename\s*=\s*(?:"([^"]*)"|([^;]+))/i.exec(disposition ?? '');
  try { if (long) return decodeURIComponent(long[1].trim()); } catch { /* fall back */ }
  if (short) return (short[1] ?? short[2]).trim();
  try { return decodeURIComponent(new URL(url).pathname.split('/').at(-1)); } catch { return ''; }
}
