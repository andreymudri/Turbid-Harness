import assert from 'node:assert/strict';
import test from 'node:test';
import { Log, address, redact } from '../devtools.js';

const A = 'https://a.test';
const say = (log, text, time, type = 'log') => log.event('Runtime.consoleAPICalled', { type, timestamp: time, args: [{ type: 'string', value: text }] });
const ask = (log, id, url, more = {}) => log.event('Network.requestWillBeSent', { requestId: id, loaderId: 'L1', request: { method: 'GET', url }, type: 'Fetch', timestamp: 1, ...more });
const end = (log, id, status = 200) => {
  log.event('Network.responseReceived', { requestId: id, response: { status, mimeType: 'application/json' }, type: 'Fetch' });
  log.event('Network.loadingFinished', { requestId: id, encodedDataLength: 2048, timestamp: 1.05 });
};

test('credentials are hidden, ordinary text is not', () => {
  for (const s of ['token=abc123', '{"password":"hunter2"}', "api_key: 'k-1'", 'Authorization: Bearer abcdefgh12345', 'jwt eyJhbGciOiJI.eyJzdWIiOiIx.c2ln']) {
    assert.match(redact(s), /\[hidden\]/, s);
    assert.doesNotMatch(redact(s), /abc123|hunter2|k-1|abcdefgh12345|c2ln/, s);
  }
  for (const s of ['total: 3 items', 'loaded a.js in 20 ms', 'user=ana', 'https://a.test/x?page=2']) assert.equal(redact(s), s);
});

test('an address is short for its own site and hides credentials in it', () => {
  assert.equal(address(`${A}/api/list?page=2`, A), '/api/list?page=2');
  assert.equal(address('https://b.test/x?access_token=zzz&q=drill', A), 'https://b.test/x?access_token=[hidden]&q=drill');
  assert.equal(address('https://u:pw@b.test/x#frag', A), 'https://b.test/x');
  assert.equal(address(`${A}/x?t=a1b2c3d4e5f6a7b8c9d0e1f2a3b4`, A), '/x?t=[hidden]');
  assert.ok(address(`data:text/plain,${'x'.repeat(500)}`, A).length < 50);
});

test('console: levels, objects, repeats, a replay and filters', () => {
  const log = new Log(A);
  say(log, 'hello', 1); say(log, 'hello', 2); say(log, 'hello', 2); say(log, 'careful', 3, 'warning');
  log.event('Runtime.consoleAPICalled', { type: 'log', timestamp: 4, args: [{ type: 'object', preview: { properties: [{ name: 'a', value: '1' }], overflow: true } }] });
  log.event('Runtime.exceptionThrown', { timestamp: 5, exceptionDetails: { text: 'Uncaught', url: `${A}/js/app.js?v=1`, lineNumber: 9, exception: { type: 'object', description: 'TypeError: x is null\n  at y' } } });
  assert.equal(log.showConsole(null, false), 'hello x2\n[warning] careful\n{a: 1, …}\n[error] uncaught TypeError: x is null (app.js:10)');
  assert.equal(log.showConsole(null, true), '[error] uncaught TypeError: x is null (app.js:10)');
  assert.equal(log.showConsole('CAREFUL|nothing', false), '[warning] careful');
  assert.equal(log.showConsole('nope', false), 'no such console messages');
});

test('network: one line per request, files left out unless asked for or failed', () => {
  const log = new Log(A);
  ask(log, '1', `${A}/api/a`); end(log, '1');
  ask(log, '2', `${A}/app.js`, { type: 'Script' });
  ask(log, '3', `${A}/gone.png`, { type: 'Image' }); log.event('Network.loadingFailed', { requestId: '3', errorText: 'net::ERR_FAILED' });
  ask(log, '4', `${A}/old`); ask(log, '4', `${A}/new`, { redirectResponse: { status: 302 } }); end(log, '4');
  assert.equal(log.showNetwork(null), [
    '1 GET 200 fetch /api/a 2.0 KB 50 ms', '3 GET net::ERR_FAILED image /gone.png', '4 GET 302 fetch /old', '5 GET 200 fetch /new 2.0 KB 50 ms',
    "(1 scripts, styles, images and fonts left out; network 'text' finds them too)"].join('\n'));
  assert.match(log.showNetwork('app.js'), /^2 GET pending script \/app\.js$/);
  assert.equal(log.request(1).id, '1');
  assert.throws(() => log.request(2), /not finished/);
  assert.throws(() => log.request(4), /redirect/);
  assert.throws(() => log.request(99), /no request 99/);
});

test('another site starts a new list, and lists are bounded', () => {
  const log = new Log(A);
  say(log, 'of a', 1); ask(log, '1', `${A}/x`);
  log.moved(A, 'L1');
  assert.match(log.showConsole(null, false), /of a/);
  ask(log, '2', 'https://b.test/', { loaderId: 'L2', type: 'Document' });
  log.moved('https://b.test', 'L2');
  assert.equal(log.showConsole(null, false), 'no such console messages');
  assert.equal(log.showNetwork(null), '2 GET pending document /');
  for (let i = 0; i < 700; i++) { say(log, `m${i}`, i + 10); ask(log, `r${i}`, `https://b.test/${i}`); }
  assert.equal(log.console.length, 500); assert.equal(log.network.length, 500); assert.ok(log.open.size <= 500);
  assert.match(log.showConsole(null, false), /^… 460 older/);
  assert.match(log.showConsole(null, false), /m699$/);
});
