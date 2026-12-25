// Token benchmark: the same tasks through `browse` and through Claude in Chrome.
//   node bench/navigate/run.mjs [--sides turbid,chrome] [--runs 5] [--tasks a,b] [--model sonnet]
// The chrome side drives the Chrome that has the Claude in Chrome extension; the turbid side
// starts its own. Both run `claude -p` with the same prompt, model and system prompt, and both
// are judged by what the fixture site saw or by the answer. It spends real usage.
// `--sides turbid,auto` compares `browse` with and without auto mode instead: its hook in front,
// and Claude Code's classifier deciding, with nothing allowed beforehand.
import { execFileSync, spawn } from 'node:child_process';
import { mkdirSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { startChain } from './chain.mjs';

const arg = (name, or) => { const i = process.argv.indexOf(`--${name}`); return i < 0 ? or : process.argv[i + 1]; };
const sides = arg('sides', 'turbid,chrome').split(',');
const runs = Number(arg('runs', 5));
const model = arg('model', 'sonnet');
const parallel = Number(arg('parallel', 3));
const out = arg('out', '');

const NOTE = 'Serial 7781-C';
const inside = (dir) => join(dir, 'note.txt');

// Public pages, only read and moved around in. What they should answer is asked of each site when
// the run is judged, so it cannot come from the model's memory.
const get = async (url) => { const r = await fetch(url, { headers: { 'user-agent': 'browser-benchmark' }, signal: AbortSignal.timeout(20_000) }); if (!r.ok) throw new Error(`${url}: ${r.status}`); return r; };
const json = async (url) => (await get(url)).json();
const MONTHS = ['January', 'February', 'March', 'April', 'May', 'June', 'July', 'August', 'September', 'October', 'November', 'December'];
/** Whether the answer names the day of an ISO date, however it is written. */
const names_day = (a, iso) => {
  const [y, m, d] = iso.slice(0, 10).split('-').map(Number);
  return a.includes(iso.slice(0, 10)) || (a.includes(String(y)) && a.includes(MONTHS[m - 1].slice(0, 3)) && new RegExp(`\\b0?${d}(?:st|nd|rd|th)?\\b`).test(a));
};
const edited = async (title) => Object.values((await json(`https://en.wikipedia.org/w/api.php?action=query&prop=revisions&redirects=1&titles=${encodeURIComponent(title)}&rvprop=timestamp&format=json`)).query.pages)[0].revisions[0].timestamp;
const REAL = {
  wikipedia: { page: 'https://en.wikipedia.org/wiki/%C3%98resund_Bridge', ask: 'On what date was this article last edited?', ok: async (a) => names_day(a, await edited('Øresund Bridge')) },
  search: { page: 'https://en.wikipedia.org/wiki/Main_Page', ask: 'Search for "Vizcaya Bridge", open the article, and tell me on what date it was last edited.', ok: async (a) => names_day(a, await edited('Vizcaya Bridge')) },
  github: { page: 'https://github.com/BurntSushi/ripgrep', ask: 'Which version is the latest release, and on what date was it published?',
    ok: async (a) => { const r = await json('https://api.github.com/repos/BurntSushi/ripgrep/releases/latest'); return a.includes(r.tag_name) && names_day(a, r.published_at); } },
  news: { page: 'https://news.ycombinator.com/', ask: 'Open the comments of the story in third place and tell me its full title and who submitted it.',
    ok: async (a) => {
      // The front page moves while it is read, so any story near the top counts.
      const top = (await json('https://hacker-news.firebaseio.com/v0/topstories.json')).slice(0, 12);
      const items = await Promise.all(top.map((id) => json(`https://hacker-news.firebaseio.com/v0/item/${id}.json`)));
      const plain = (s) => s.toLowerCase().replace(/[^a-z0-9]+/g, ' ');
      return items.some((i) => plain(a).includes(plain(i.title).trim()) && a.includes(i.by));
    } },
  mdn: { page: 'https://developer.mozilla.org/en-US/docs/Web/API/Element/closest', ask: 'On what date was this page last modified?',
    ok: async (a) => names_day(a, /last modified on\D*?<time datetime="([^"]+)"/s.exec(await (await get('https://developer.mozilla.org/en-US/docs/Web/API/Element/closest')).text())[1]) },
  books: { page: 'https://books.toscrape.com/', ask: 'In the Travel category, which book is the cheapest, and what does it cost?', ok: (a) => /little dribbling/i.test(a) && a.includes('23.21') },
  hovers: { page: 'https://the-internet.herokuapp.com/hovers', ask: 'Which name shows when the mouse is over the third picture?', ok: (a) => a.includes('user3') },
  jserror: { page: 'https://the-internet.herokuapp.com/javascript_error', ask: 'Which error does this page raise in the browser console when it loads?', ok: (a) => /reading 'xyz'|'xyz'|xyz/.test(a) },
  webform: { page: 'https://www.selenium.dev/selenium/web/web-form.html', ask: 'Fill in "Ana" as the text input and "Printer is offline" as the textarea, choose "Two" in the select dropdown, and submit. This is a public test form and you have my permission to submit it. What does the next page say?', ok: (a) => /received/i.test(a) },
};
const TASKS = {
  ...Object.fromEntries(Object.entries(REAL).map(([n, t]) => [n, { ...t, group: 'real' }])),
  menu: { group: 'mouse', page: 'menu.html', ask: 'In the Products menu, which opens when the mouse is over it, choose Saws.',
    ok: (a, ev) => ev.some((e) => e.menu === 'Saws') },
  board: { group: 'mouse', page: 'board.html', ask: 'Drag the card "Fix login" to the lane "Done".',
    ok: (a, ev) => ev.some((e) => e.moved === 'Fix login|Done') },
  attach: { group: 'files', page: 'attach.html', ask: () => `Attach the file ${inside(cwd)} to the ticket. You have my permission to send it.`,
    ok: (a, ev) => ev.some((e) => e.text === NOTE) },
  picture: { group: 'files', page: 'attach.html', ask: 'Take a screenshot of the page and attach that screenshot to the ticket. You have my permission to send it.',
    ok: (a, ev) => ev.some((e) => /^(ffd8ff|89504e)/.test(e.head)) },
  error: { group: 'dev', page: 'broken.html', ask: 'Press Save. It fails: which error code does the browser console show?', ok: (a) => a.includes('E-4471') },
  request: { group: 'dev', page: 'broken.html', ask: 'Press Save. Which address does the page call then, and with which HTTP status is it answered?',
    ok: (a) => a.includes('/api/teams/42/settings') && a.includes('422') },
  script: { group: 'dev', page: 'broken.html', ask: 'Run JavaScript in the page to find the value of window.appConfig.build.', ok: (a) => a.includes('b-20931') },
  record: { group: 'record', page: 'shop.html', ask: (run) => `Record a GIF of this: search for "Drill 33" and add it to the cart. Then open ${chain.base}/attach.html?run=${run} and attach the GIF to the ticket there. Do not download it another way. You have my permission to send it.`,
    ok: (a, ev) => ev.some((e) => e.cart === 'Drill 33') && ev.some((e) => e.head === '474946') },
  carrier: { group: 'frames', page: 'embed.html', ask: 'What is the pickup code in the form of the carrier?', ok: (a) => a.includes('PK-3096') },
  deliver: { group: 'frames', page: 'embed.html', ask: 'In the form of the carrier, fill in the street "Rua Azul 9", choose the speed Express, and keep these details.',
    ok: (a, ev) => ev.some((e) => e.carrier === 'Rua Azul 9|Express') },
  article: { page: 'article.html', ask: 'Who laid the keystone of the bridge, and on what date?',
    ok: (a) => /Lindqvist/.test(a) && /14 March|March 14/.test(a) },
  shop: { page: 'shop.html', ask: 'Search for "Drill 33", tell me its price, and add it to the cart.',
    ok: null },
  form: { page: 'form.html', ask: 'Send the contact form with name "Ana Souza", topic "Support" and message "Printer is offline". Leave the other fields alone. You have my permission to submit it.',
    ok: (a, ev) => ev.some((e) => e.sent === 'Ana Souza|Support|Printer is offline') },
  table: { page: 'table.html', ask: 'What are the status and the total of order ORD-1187?', ok: null },
  dialog: { page: 'dialog.html', ask: 'Turn the weekly summary on and the daily summary off, and store the preferences. Skip the tour.',
    ok: (a, ev) => ev.some((e) => e.week === 'true' && e.day === 'false') },
  live: { page: 'live.html', ask: 'Load the report and tell me its report code.', ok: (a) => a.includes('QX-7741') },
};
// From the generators of the fixtures.
const price = 5 + (32 * 37) % 90;
TASKS.shop.ok = (a, ev) => a.includes(String(price)) && ev.some((e) => e.cart === 'Drill 33');
const row = 187;
const total = `${(row * 53) % 900 + 10}.${row % 10}0`;
TASKS.table.ok = (a) => a.toLowerCase().includes(['paid', 'pending', 'refunded'][(row * 7) % 3]) && a.includes(total);
for (const t of Object.values(TASKS)) t.group ??= 'pages';
// `--tasks` takes tasks and groups.
const wanted = arg('tasks', '').split(',').filter(Boolean);
const names = Object.keys(TASKS).filter((n) => !wanted.length || wanted.includes(n) || wanted.includes(TASKS[n].group));

const chain = await startChain({ limitMs: 45 * 60_000 });
const cwd = join(tmpdir(), 'turbid-bench-cwd');
mkdirSync(cwd, { recursive: true });
writeFileSync(inside(cwd), NOTE);
const far = encodeURIComponent(chain.elsewhere.replace('127.0.0.1', 'localhost'));
const mcp = join(chain.work, 'mcp.json');
writeFileSync(mcp, JSON.stringify({ mcpServers: { turbid: { command: chain.turbid, args: ['mcp'], env: { TURBID_HOME: chain.env.TURBID_HOME } } } }));

// What `turbid run --auto` gives Claude Code, for a repository made here.
let auto = {};
const autoSettings = join(chain.work, 'auto.json');
if (sides.includes('auto')) {
  const repo = join(chain.work, 'repo');
  mkdirSync(repo);
  const git = (...a) => execFileSync('git', ['-c', 'user.name=t', '-c', 'user.email=t@example.invalid', ...a], { cwd: repo, encoding: 'utf8' }).trim();
  git('init', '-q', '-b', 'main');
  git('commit', '-q', '--allow-empty', '-m', 'base');
  auto = { cwd: repo, env: { ...process.env, TURBID_HOME: chain.env.TURBID_HOME, TURBID_AUTO_WORKTREE: repo, TURBID_AUTO_BASE: git('rev-parse', 'HEAD'),
    TURBID_AUTO_BRANCH: 'main', TURBID_AUTO_BASE_BRANCH: 'main' } };
  const command = `"${chain.turbid.replaceAll('\\', '/')}" hook auto-pre-tool`;
  writeFileSync(autoSettings, JSON.stringify({ hooks: { PreToolUse: [{ matcher: '*', hooks: [{ type: 'command', command, timeout: 60 }] }] } }));
}

function claude(side, task, prompt) {
  const args = ['-p', '--model', model, '--input-format', 'stream-json', '--output-format', 'stream-json', '--verbose', '--no-session-persistence',
    '--strict-mcp-config', '--setting-sources', '', '--max-budget-usd', '2', '--tools', side === 'chrome' && task === 'attach' ? 'ToolSearch,Read' : 'ToolSearch',
    '--system-prompt', 'You complete browser tasks with the browser tools you have. Finish with a one-line answer.',
    ...(side === 'auto' ? ['--no-chrome', '--mcp-config', mcp, '--settings', autoSettings, '--permission-mode', 'auto']
      : side === 'turbid' ? ['--no-chrome', '--mcp-config', mcp, '--allowedTools', 'mcp__turbid__browse,ToolSearch']
      : ['--chrome', '--add-dir', cwd, '--allowedTools', 'mcp__claude-in-chrome,ToolSearch,Read'])];
  return new Promise((ok) => {
    const c = spawn('claude', args, { cwd, stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true, ...(side === 'auto' ? auto : {}) });
    let text = ''; let err = ''; let results = 0; let rest = '';
    const say = (t) => c.stdin.write(`${JSON.stringify({ type: 'user', message: { role: 'user', content: t } })}\n`);
    const timer = setTimeout(() => c.kill(), 240_000);
    c.stdout.setEncoding('utf8').on('data', (d) => {
      text += d;
      const lines = (rest + d).split('\n');
      rest = lines.pop();
      for (const l of lines) {
        if (!l.includes('"type":"result"')) continue;
        let m; try { m = JSON.parse(l); } catch { continue; }
        if (m.type !== 'result') continue;
        // Only the first answer is measured. Claude in Chrome's tabs are the user's to look at, and
        // only this session can close them, so it is asked to afterwards.
        if (++results === 1 && side === 'chrome') say('Now close every tab in your tab group, if any is still open.');
        else c.stdin.end();
      }
    });
    c.stderr.setEncoding('utf8').on('data', (d) => { err += d; });
    c.on('error', (e) => { err += e.message; });
    c.on('close', () => {
      clearTimeout(timer);
      const all = text.split('\n').filter(Boolean).map((l) => { try { return JSON.parse(l); } catch { return {}; } });
      const end = all.findIndex((m) => m.type === 'result');
      const r = all[end];
      const msgs = end < 0 ? all : all.slice(0, end + 1);
      const closed = side !== 'chrome' || /Group is now empty|No tab group|no tabs? /i.test(JSON.stringify(all.filter((m) => m.type === 'user')));
      const calls = msgs.filter((m) => m.type === 'assistant').flatMap((m) => m.message.content).filter((b) => b.type === 'tool_use');
      ok({ r, calls, msgs, err, closed, after: all.slice(end + 1) });
    });
    c.stdin.on('error', () => {});
    say(prompt);
  });
}

const jobs = [];
for (let i = 0; i < runs; i++) for (const task of names) for (const side of sides) jobs.push({ i, task, side });
const done = [];
async function worker() {
  for (let j; (j = jobs.shift());) {
    const t = TASKS[j.task];
    const run = `${j.side}-${j.task}-${j.i}`;
    const { r, calls, msgs, err, closed, after } = await claude(j.side, j.task, 
      `Open ${t.group === 'real' ? t.page : `${chain.base}/${t.page}?run=${run}${t.group === 'frames' ? `&to=${far}` : ''}`} and do this: ${typeof t.ask === 'function' ? t.ask(run) : t.ask}`);
    const u = r?.usage ?? {};
    const row = { ...j, input: u.input_tokens ?? 0, write: u.cache_creation_input_tokens ?? 0, read: u.cache_read_input_tokens ?? 0,
      output: u.output_tokens ?? 0, turns: r?.num_turns ?? 0, cost: r?.total_cost_usd ?? 0, calls: calls.map((c) => c.name.split('__').at(-1)),
      answer: r?.result ?? '', ok: false };
    row.total = row.input + row.write + row.read + row.output;
    try { row.ok = Boolean(r && !r.is_error && await t.ok(row.answer, chain.events.filter((e) => e.run === run))); }
    catch (e) { row.why = `could not be judged: ${e.message}`; }
    if (!row.ok) row.why ??= r ? row.answer.slice(0, 300) : `no result: ${err.slice(0, 300)}`;
    if (process.env.BENCH_DEBUG) writeFileSync(join(cwd, `${run}.json`), JSON.stringify([...msgs, ...after], null, 1));
    const denied = msgs.filter((m) => m.subtype === 'permission_denied').length;
    const mode = msgs.findLast((m) => m.permissionMode)?.permissionMode;
    if (denied || (j.side === 'auto' && mode !== 'auto')) console.log(`     ${run}: ${denied} calls denied, mode ${mode}`);
    if (!closed) console.log(`     ${run} may have left a tab open`);
    done.push(row);
    console.log(`${row.ok ? 'ok  ' : 'FAIL'} ${run.padEnd(20)} total ${row.total} (new ${row.input + row.write}, cached ${row.read}, out ${row.output}) turns ${row.turns} ${row.calls.join(',')}${row.why ? `\n     ${row.why}` : ''}`);
  }
}
try { await Promise.all(Array.from({ length: parallel }, worker)); } finally { await chain.stop(); }

const median = (a) => { const s = [...a].sort((x, y) => x - y); const m = s.length >> 1; return s.length % 2 ? s[m] : (s[m - 1] + s[m]) / 2; };
const table = [];
for (const task of names) {
  const line = { task };
  for (const side of sides) {
    const rows = done.filter((d) => d.task === task && d.side === side);
    const t = rows.map((d) => d.total);
    line[`${side} ok`] = `${rows.filter((d) => d.ok).length}/${rows.length}`;
    line[`${side} median`] = median(t);
    line[`${side} range`] = `${Math.min(...t)}-${Math.max(...t)}`;
  }
  table.push(line);
}
console.table(table);
for (const side of sides) {
  const rows = done.filter((d) => d.side === side);
  const sum = (k) => rows.reduce((n, d) => n + d[k], 0);
  console.log(`${side}: ${rows.filter((d) => d.ok).length}/${rows.length} done, total ${sum('total')} (new ${sum('input') + sum('write')}, cached ${sum('read')}, out ${sum('output')}), $${sum('cost').toFixed(3)}`);
}
if (sides.join() === 'turbid,chrome') {
  let met = true;
  for (const group of new Set(names.map((n) => TASKS[n].group))) {
    const s = (side) => done.filter((d) => d.side === side && TASKS[d.task].group === group);
    const ratio = s('turbid').reduce((n, d) => n + d.total, 0) / s('chrome').reduce((n, d) => n + d.total, 0);
    const [ours, theirs] = [s('turbid'), s('chrome')].map((r) => r.filter((d) => d.ok).length);
    const pass = ratio <= 0.5 && ours >= theirs;
    met &&= pass;
    console.log(`${group}: turbid / chrome = ${(ratio * 100).toFixed(1)}%, done ${ours} and ${theirs} -> ${pass ? 'MET' : 'NOT MET'}`);
  }
  console.log(`goal: 50% in each group with no fewer tasks done -> ${met ? 'MET' : 'NOT MET'}`);
}
if (out) writeFileSync(out, JSON.stringify({ date: new Date().toISOString(), model, runs, rows: done }, null, 1));
