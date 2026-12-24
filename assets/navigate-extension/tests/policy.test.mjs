import assert from 'node:assert/strict';
import { test } from 'node:test';
import { clickReason, keyReason, sameTarget, typesText, webOrigin } from '../policy.js';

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
