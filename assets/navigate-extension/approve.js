const id = new URLSearchParams(location.search).get('id');
const $ = (i) => document.getElementById(i);
const answer = (a) => chrome.runtime.sendMessage({ type: 'answer', id, answer: a });

const q = await chrome.runtime.sendMessage({ type: 'question', id });
if (!q) {
  $('title').textContent = 'This request has expired';
} else {
  $('title').textContent = q.kind === 'site' ? 'Let Turbid use this site?' : 'Let Turbid do this?';
  $('origin').textContent = q.origin ?? '';
  $('what').textContent = q.what ?? 'It will read pages there and act on them with your login.';
  $('reason').textContent = q.reason ? `Asked because it ${q.reason}.` : '';
  const choices = q.kind === 'site'
    ? [['session', 'Until Chrome closes'], ['always', 'Always']]
    : [['once', 'Allow once']];
  for (const [value, label] of choices) {
    const b = document.createElement('button');
    b.textContent = label;
    b.disabled = true;
    b.onclick = (e) => { if (e.isTrusted) answer(value); };
    $('yes').append(b);
  }
  // A key or click meant for another window must not approve anything.
  setTimeout(() => { for (const b of $('yes').children) b.disabled = false; }, 600);
}
$('no').onclick = () => answer('no');
