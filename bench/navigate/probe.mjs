// Outline size and self-made changes on real pages: node bench/navigate/probe.mjs [url...]
// Sizes are characters, not tokens. The benchmark, not this probe, judges the token goal.
import { readFileSync } from 'node:fs';
import { setTimeout as sleep } from 'node:timers/promises';
import { launch } from './cdp.mjs';

const source = readFileSync(
  new URL('../../assets/navigate-extension/snapshot.js', import.meta.url), 'utf8');
const urls = process.argv.length > 2 ? process.argv.slice(2) : [
  'https://en.wikipedia.org/wiki/Web_browser',
  'https://news.ycombinator.com/',
  'https://github.com/rust-lang/rust',
  'https://developer.mozilla.org/en-US/docs/Web/HTML',
  'https://www.bbc.com/news',
  'https://www.python.org/',
];
const line = (n) =>
  `e${n.r} ${n.k} "${n.n}"${n.v ? ` = "${n.v}"` : ''}${n.s ? ` [${n.s.join(' ')}]` : ''}`;

const chrome = await launch();
try {
  const rows = await Promise.all(urls.map(async (url) => {
    try {
      const page = await chrome.page(url);
      await sleep(1500);
      await page.evaluate(source + ';0');
      const shoot = async () => {
        const t = await page.evaluate(
          '(() => { const t = performance.now(); const s = __turbidNavigate.collect(); s.ms = performance.now() - t; return s; })()');
        return { ...t, lines: t.nodes.map(line) };
      };
      const a = await shoot();
      await sleep(3000);
      const b = await shoot();
      const before = new Set(a.lines);
      const after = new Set(b.lines);
      const added = b.lines.filter((l) => !before.has(l));
      const removed = a.lines.filter((l) => !after.has(l));
      const row = {
        page: new URL(url).hostname,
        title: a.title.slice(0, 30),
        lines: a.lines.length,
        main: a.nodes.filter((n) => n.z === 'main').length,
        unnamed: a.nodes.filter((n) => !n.n).length,
        outlineChars: a.lines.join('\n').length,
        htmlChars: await page.evaluate('document.documentElement.outerHTML.length'),
        ms: Math.round(a.ms),
        idleAdded: added.length,
        idleRemoved: removed.length,
        frames: a.frames,
      };
      await page.close();
      return row;
    } catch (e) {
      return { page: url, title: `FAILED: ${e.message}` };
    }
  }));
  console.table(rows);
} finally {
  await chrome.close();
}
