const $ = (i) => document.getElementById(i);
const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });

async function show(message) {
  const s = await chrome.runtime.sendMessage(message);
  $('bridge').textContent =
    s.bridge === 'connected' ? 'Connected to Turbid.'
      : s.bridge === 'waiting' ? 'Waiting for Turbid: start it with "turbid run" and turn on features.navigate.'
        : `Not connected (${s.bridge}). Run "turbid navigate install".`;
  $('name').value = s.name;
  $('name').onchange = () => show({ type: 'name', name: $('name').value });
  const inGroup = s.group !== null && tab.groupId === s.group;
  const handed = s.handed.includes(tab.id);
  $('hand').textContent = inGroup ? 'This tab is in the Turbid group' : handed ? 'Take this tab back' : 'Hand this tab to Turbid';
  $('hand').disabled = inGroup || !/^https?:/.test(tab.url ?? '');
  $('hand').onclick = () => show({ type: 'hand', tab: tab.id, on: !handed });
  $('stop').textContent = s.stopped ? 'Resume' : 'Stop Turbid';
  $('stop').onclick = () => show({ type: s.stopped ? 'resume' : 'stop' });
  const sites = [...s.session.map((o) => [o, 'until Chrome closes']), ...s.always.map((o) => [o, 'always']), ...s.dev.map((o) => [o, 'scripts and responses, until Chrome closes'])];
  $('sites').replaceChildren(...sites.map(([origin, how]) => {
    const li = document.createElement('li');
    const b = document.createElement('button');
    b.textContent = 'Revoke';
    b.onclick = () => show({ type: 'revoke', origin });
    li.append(`${origin} (${how}) `, b);
    return li;
  }));
  if (!sites.length) $('sites').textContent = 'None yet.';
}
show({ type: 'status' });
