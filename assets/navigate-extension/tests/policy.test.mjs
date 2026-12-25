import assert from 'node:assert/strict';
import { test } from 'node:test';
import { clickReason, fileName, pointReason, keyReason, sameTarget, typesText, webOrigin } from '../policy.js';

const button = (name, more = {}) => ({ role: 'button', name, ...more });

test('only web pages have an origin', () => {
  assert.equal(webOrigin('https://a.test/x?y'), 'https://a.test');
  for (const u of ['chrome://settings', 'file:///c:/x', 'javascript:1', 'data:text/html,x', '', undefined]) {
    assert.equal(webOrigin(u), null, String(u));
  }
});

test('sensitive names ask, in English and Portuguese', () => {
  for (const n of ['Buy now', 'Place order', 'Delete', 'SEND', 'Accept all', 'Comprar', 'Excluir conta',
    'Enviar mensagem', 'Finalizar compra', 'Cancelar assinatura', '🗑 Apagar', '']) {
    assert.ok(clickReason(button(n)), n);
  }
  for (const n of ['Next', 'Menu', 'Postal code', 'Reorder columns', 'Próxima página', 'Cancelar', 'Apagado']) {
    assert.equal(clickReason(button(n)), null, n);
  }
});

test('a short link can be sensitive, a headline is not', () => {
  assert.ok(clickReason({ role: 'link', name: 'Delete account' }));
  assert.equal(clickReason({ role: 'link', name: 'City to pay for new bridge repairs' }), null);
});

test('submitting asks unless the form is a search', () => {
  assert.ok(clickReason(button('Continue', { submits: true })));
  assert.equal(clickReason(button('Go', { submits: true, searchForm: true })), null);
  assert.ok(keyReason('Enter', { role: 'textbox', inForm: true }));
  assert.equal(keyReason('Enter', { role: 'textbox', inForm: true, searchForm: true }), null);
  assert.ok(keyReason('Ctrl+Enter', { role: 'textbox', multiline: true }));
  assert.ok(keyReason('Space', button('Delete')));
  assert.equal(keyReason('Tab', { role: 'textbox', inForm: true }), null);
});

test('typing keys and changed targets are recognised', () => {
  assert.ok(typesText('a') && typesText('Space') && !typesText('Enter'));
  const f = button('Pay', { action: '/pay', origin: 'https://a.test' });
  assert.ok(sameTarget(f, { ...f }));
  assert.ok(!sameTarget(f, { ...f, action: '/other' }));
});

test('a point on something undescribed asks; on the bare page or plain text it does not', () => {
  const at = (o) => pointReason({ role: 'div', name: '', control: false, blank: false, ...o });
  assert.match(at({}), /cannot describe/);
  assert.match(at({ role: 'canvas', name: 'Map' }), /cannot describe/);
  assert.equal(at({ role: 'body', blank: true }), null);
  assert.equal(at({ name: 'Some words' }), null);
  assert.match(at({ role: 'button', name: 'Pay now', control: true }), /may buy/);
});

test('a download is named by its header, else by its address', () => {
  assert.equal(fileName("attachment; filename=x.txt; filename*=UTF-8''r%C3%A9sum%C3%A9.pdf", 'https://a.test/z'), 'résumé.pdf');
  assert.equal(fileName('attachment; filename="a b.csv"', 'https://a.test/z'), 'a b.csv');
  assert.equal(fileName(null, 'https://a.test/d/report%20one.csv?x=1'), 'report one.csv');
  assert.equal(fileName(null, 'https://a.test/'), '');
});

test('a frame nobody read asks before a click', () => {
  assert.ok(clickReason({ role: 'iframe', name: 'Pay' }));
});
