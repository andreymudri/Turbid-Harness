const id = new URLSearchParams(location.search).get('id');
const $ = (i) => document.getElementById(i);
const answer = (a) => chrome.runtime.sendMessage({ type: 'answer', id, answer: a });

const q = await chrome.runtime.sendMessage({ type: 'question', id });
if (!q) {
  $('title').textContent = 'This request has expired';
} else {
  $('title').textContent = { site: 'Let Turbid use this site?', developer: 'Let Turbid run scripts on this site?' }[q.kind] ?? 'Let Turbid do this?';
  $('origin').textContent = q.origin ?? '';
  $('what').textContent = q.what ?? (q.kind === 'developer'
    ? 'A script can read all the page can, passwords being typed included, and act with your login without asking again. Turbid could also read what this site answers.'
    : 'It will read pages there and act on them with your login.');
  $('reason').textContent = q.reason ? `Asked because it ${q.reason}.` : '';
  const choices = q.kind === 'site'
    ? [['session', 'Until Chrome closes'], ['always', 'Always']]
    : q.kind === 'developer' ? [['session', 'Until Chrome closes']] : [['once', 'Allow once']];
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
