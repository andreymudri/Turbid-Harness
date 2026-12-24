// node --test assets/navigate-extension/tests/  (needs Chrome; CHROME_PATH overrides where)
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { after, before, test } from 'node:test';
import { launch } from '../../../bench/navigate/cdp.mjs';

const source = readFileSync(new URL('../snapshot.js', import.meta.url), 'utf8');
let chrome;
before(async () => { chrome = await launch(); });
after(async () => { await chrome?.close(); });

async function open(html) {
  const page = await chrome.page('data:text/html;charset=utf-8,' + encodeURIComponent(html));
  await page.evaluate(source + ';0');
  return { ...page, collect: () => page.evaluate('__turbidNavigate.collect()') };
}
const named = (snap, n) => snap.nodes.find((x) => x.n === n);

test('lists visible controls and headings with their names', async () => {
  const page = await open(`<h1>Orders</h1><label>Email <input value="a@b.c"></label>
    <button aria-label="Close">x</button><a href="#a"><img alt="Home"></a>
    <button style="display:none">Hidden</button><button style="visibility:hidden">Unseen</button>`);
  const snap = await page.collect();
  assert.deepEqual(snap.nodes.map((n) => [n.k, n.n]),
    [['heading', 'Orders'], ['textbox', 'Email'], ['button', 'Close'], ['link', 'Home']]);
  assert.equal(named(snap, 'Email').v, 'a@b.c');
});

test('a ref stays with its element and is never reused', async () => {
  const page = await open('<button id=a>A</button><button id=b>B</button>');
  const first = await page.collect();
  await page.evaluate('a.remove(); document.body.insertAdjacentHTML("afterbegin", "<button>C</button>")');
  const second = await page.collect();
  assert.equal(named(second, 'B').r, named(first, 'B').r);
  assert.ok(!first.nodes.some((n) => n.r === named(second, 'C').r));
  assert.equal(await page.evaluate(`__turbidNavigate.resolve(${named(first, 'A').r})`), null);
});

test('secret fields are marked and their value never leaves the page', async () => {
  const page = await open(`<input type=password aria-label=Password value=hunter2>
    <input autocomplete="billing cc-number" aria-label=Card value=4111>
    <input name=cvv value=987><input autocomplete=one-time-code aria-label=Code value=5555>
    <input aria-label="Discard reason" value=ok>`);
  const snap = await page.collect();
  const secret = snap.nodes.filter((n) => n.s?.includes('user-only'));
  assert.equal(secret.length, 4);
  assert.doesNotMatch(JSON.stringify(snap.nodes), /hunter2|4111|987|5555/);
  assert.equal(named(snap, 'Discard reason').v, 'ok');
});

test('open shadow roots and same-origin frames are read; zones are told apart', async () => {
  const page = await open(`<nav><a href="#n">Nav</a></nav><main><div id=h></div>
    <iframe srcdoc="<button>Framed</button>"></iframe></main>
    <div role=dialog><button>Accept</button></div><footer><a href="#f">Foot</a></footer>`);
  await page.evaluate(`h.attachShadow({mode:'open'}).innerHTML = '<button>Shadow</button>'`);
  const snap = await page.collect();
  assert.deepEqual(['Nav', 'Shadow', 'Framed', 'Accept', 'Foot'].map((n) => named(snap, n)?.z),
    ['nav', 'main', 'main', 'dialog', 'footer']);
});

test('a label that wraps its control names it with its own words only', async () => {
  const page = await open(`<label>Topic <select><option>Sales<option>Support</select></label>
    <label>Note <textarea>draft</textarea></label>`);
  const snap = await page.collect();
  assert.deepEqual(snap.nodes.map((n) => [n.n, n.v]), [['Topic', 'Sales'], ['Note', 'draft']]);
});

test('states and alerts are reported', async () => {
  const page = await open(`<input type=checkbox checked aria-label=Agree><button disabled>Save</button>
    <div role=alert>Name is required</div><select aria-label=Size><option>S<option selected>M</select>`);
  const snap = await page.collect();
  assert.deepEqual(named(snap, 'Agree').s, ['checked']);
  assert.deepEqual(named(snap, 'Save').s, ['disabled']);
  assert.equal(named(snap, 'Name is required').k, 'alert');
  assert.equal(named(snap, 'Size').v, 'M');
});

test('refs of a new document start after the last one', async () => {
  const page = await open('<button>A</button>');
  await page.evaluate('__turbidNavigate.startAt(40)');
  const snap = await page.collect();
  assert.equal(named(snap, 'A').r, 40);
  assert.equal(snap.next, 41);
});
