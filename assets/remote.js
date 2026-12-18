'use strict';
const $ = id => document.getElementById(id);
// Where the pairing is kept: IndexedDB, which holds the signing key as a CryptoKey that
// cannot be exported. Older versions kept the key's bytes in localStorage.
const database = 'bhai-remote', legacyKey = 'bhai.remote.pairing.v1';
let pairing = null, privateKey = null, token = '', generation = 0, authenticating = null;
let selected = '', currentState = {}, polling = false, actionBusy = false, lastSessions = 0;
let stream = null, scanTimer = null, detector = null, cameraEpoch = 0;
const scanCanvas = document.createElement('canvas');
const scanContext = scanCanvas.getContext('2d', { willReadFrequently: true });
const scanHelp = 'Scan live or choose a QR photo. Images are decoded only on this device. Camera access requires HTTPS and your permission.';
const rendered = new Map();
function viewport() { document.documentElement.style.setProperty('--app-height', (window.visualViewport?.height || window.innerHeight) + 'px'); }
window.visualViewport?.addEventListener('resize', viewport);
window.addEventListener('resize', viewport); viewport();
function view(name) {
  document.body.dataset.view = name;
  for (const tab of ['chat', 'tools', 'connection']) $('view-' + tab).setAttribute('aria-pressed', String(tab === name));
}
for (const tab of ['chat', 'tools', 'connection']) $('view-' + tab).onclick = () => view(tab);
const pretty = value => typeof value === 'string' ? value : JSON.stringify(value, null, 2);
function text(id, value) { $(id).textContent = pretty(value ?? ''); }
function notice(message = '') { text('notice', message); $('notice').hidden = !message; }
function status(message) { text('status', message.split(' · ')[0]); $('status').title = message; }
function node(tag, value, className) {
  const el = document.createElement(tag);
  if (value !== undefined) el.textContent = value;
  if (className) el.className = className;
  return el;
}
function button(parent, title, action, danger = false) {
  const el = node('button', title, danger ? 'danger' : '');
  el.type = 'button';
  el.onclick = () => run(action, el);
  parent.append(el);
  return el;
}
async function run(fn, el) {
  if (el) el.disabled = true;
  try { await fn(); } catch (error) { notice(error.message || 'Operation failed'); }
  finally { if (el) el.disabled = false; }
}
function decode(value) {
  if (typeof value !== 'string' || !/^[A-Za-z0-9_-]+={0,2}$/.test(value)) throw new Error('Invalid base64url');
  const raw = atob(value.replace(/-/g, '+').replace(/_/g, '/'));
  return Uint8Array.from(raw, c => c.charCodeAt(0));
}
function encode(bytes) {
  return btoa(String.fromCharCode(...new Uint8Array(bytes))).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}
function rawToDer(raw) {
  raw = new Uint8Array(raw);
  if (raw.length !== 64) throw new Error('Expected a P256 signature');
  function integer(part) {
    let offset = 0;
    while (offset < part.length - 1 && part[offset] === 0) offset++;
    part = Array.from(part.slice(offset));
    if (part[0] & 128) part.unshift(0);
    return [2, part.length, ...part];
  }
  const body = [...integer(raw.slice(0, 32)), ...integer(raw.slice(32))];
  return new Uint8Array([48, body.length, ...body]);
}
async function prepare(data) {
  if (!crypto.subtle) throw new Error('WebCrypto requires a secure HTTPS browser context');
  let value;
  try {
    value = typeof data === 'string' ? JSON.parse(data) : data;
  } catch { value = { v: 1, key: data.trim(), relay: $('relay').value.trim() }; }
  if (!value || value.v !== 1 || typeof value.key !== 'string') throw new Error('Expected v:1 pairing JSON or a private key');
  const relay = new URL(value.relay);
  const loopback = relay.protocol === 'http:' && ['localhost', '127.0.0.1', '[::1]'].includes(relay.hostname);
  if ((!loopback && relay.protocol !== 'https:') || relay.username || relay.password || relay.search || relay.hash || relay.pathname !== '/') throw new Error('Relay must be an HTTPS origin (HTTP is allowed only on loopback)');
  if (relay.origin !== location.origin) throw new Error('Open the pairing relay website before importing this key');
  try {
    // The public key is read from a copy that can be exported and is dropped here. The
    // key that is kept can only sign.
    const bytes = decode(value.key), curve = { name: 'ECDSA', namedCurve: 'P-256' };
    const jwk = await crypto.subtle.exportKey('jwk', await crypto.subtle.importKey('pkcs8', bytes, curve, true, ['sign']));
    const pub = new Uint8Array([4, ...decode(jwk.x), ...decode(jwk.y)]);
    if (value.public_key && encode(decode(value.public_key)) !== encode(pub)) throw new Error('Public key mismatch');
    const signingKey = await crypto.subtle.importKey('pkcs8', bytes, curve, false, ['sign']);
    return { data: { v: 2, relay: relay.href.replace(/\/$/, ''), public_key: encode(pub) }, key: signingKey };
  } catch { throw new Error('Invalid P256 pairing key or mismatched public key'); }
}
// One request against the pairing store, which is made on first use.
function stored(mode, work) {
  return new Promise((resolve, reject) => {
    const opening = indexedDB.open(database, 1);
    opening.onupgradeneeded = () => opening.result.createObjectStore('pairing');
    opening.onerror = () => reject(opening.error);
    opening.onsuccess = () => {
      const db = opening.result, transaction = db.transaction('pairing', mode);
      const asked = work(transaction.objectStore('pairing'));
      transaction.oncomplete = () => { db.close(); resolve(asked.result); };
      transaction.onabort = transaction.onerror = () => { db.close(); reject(transaction.error); };
    };
  });
}
async function savePairing(prepared) {
  if (prepared.key.extractable) throw new Error('Refusing to save a key that can be exported');
  await stored('readwrite', store => store.put({ ...prepared.data, key: prepared.key }, 'controller'));
}
async function forgetPairing() {
  localStorage.removeItem(legacyKey);
  await stored('readwrite', store => store.delete('controller'));
}
// The saved pairing, if there is one. A key an older version left in localStorage is
// moved to the store as a key that cannot be exported, and its bytes are removed.
async function loadPairing() {
  const legacy = localStorage.getItem(legacyKey);
  if (legacy) {
    try { await savePairing(await prepare(legacy)); }
    finally { localStorage.removeItem(legacyKey); }
  }
  const saved = await stored('readonly', store => store.get('controller'));
  if (!saved) return null;
  const { key, ...data } = saved;
  if (!(key instanceof CryptoKey) || key.extractable || new URL(data.relay).origin !== location.origin) throw new Error('Saved pairing is not usable');
  return { data, key };
}
async function importPairing(data) {
  const prepared = await prepare(data);
  if (!confirm('Save a permanent controller key for ' + prepared.data.relay + '?')) return;
  try { await savePairing(prepared); }
  catch { throw new Error('Browser storage is unavailable. Enable storage to save this pairing.'); }
  generation++;
  pairing = prepared.data; privateKey = prepared.key; token = ''; authenticating = null;
  selected = ''; resetView(); stopCamera(); $('pair-data').value = ''; $('relay').value = '';
  $('pairing').open = false; notice();
  await authenticate(); await refresh();
}
async function request(path, method = 'GET', body, authenticated = true) {
  if (!pairing) throw new Error('Pair this browser first');
  const headers = { Accept: 'application/json' };
  if (authenticated) headers.Authorization = 'Bearer ' + token;
  if (body !== undefined) headers['Content-Type'] = 'application/json';
  if (authenticated && method === 'POST') headers['X-Bhai-Request-Id'] = body.request_id;
  const response = await fetch(pairing.relay + '/api' + path, {
    method, headers, body: body === undefined ? undefined : JSON.stringify(body),
    cache: 'no-store', credentials: 'omit', referrerPolicy: 'no-referrer', redirect: 'error', signal: AbortSignal.timeout(15000)
  });
  if (!response.ok) {
    if (authenticated && (response.status === 401 || response.status === 403)) token = '';
    // Pairing errors can contain submitted data, so only show session prompt errors.
    if (authenticated && path.endsWith('/prompt') && response.status === 400) {
      const body = await response.json().catch(() => ({}));
      if (typeof body.error === 'string') {
        const error = new Error(body.error); error.rejected = true; throw error;
      }
    }
    throw new Error('Request failed (HTTP ' + response.status + '). Refresh before repeating an action.');
  }
  return response.status === 204 ? {} : response.json();
}
async function authenticate() {
  if (authenticating) return authenticating;
  const epoch = generation;
  const task = (async () => {
    status('Authenticating');
    const { nonce } = await request('/challenge', 'GET', undefined, false);
    if (epoch !== generation) return;
    if (typeof nonce !== 'string') throw new Error('Invalid relay challenge');
    const raw = await crypto.subtle.sign({ name: 'ECDSA', hash: 'SHA-256' }, privateKey,
      new TextEncoder().encode('bhai-rc-v1\ncontroller\n' + nonce));
    if (epoch !== generation) return;
    const result = await request('/auth', 'POST', { nonce, role: 'controller', public_key: pairing.public_key, signature: encode(rawToDer(raw)) }, false);
    if (epoch !== generation) return;
    if (typeof result.token !== 'string' || !result.token) throw new Error('Relay returned no token');
    token = result.token; text('machine', result.machine); status('Connected');
  })();
  authenticating = task;
  try { await task; } finally { if (authenticating === task) authenticating = null; }
}
function resetView() {
  rendered.clear(); currentState = {}; $('controls').hidden = true; view('connection');
  $('session').replaceChildren(node('option', 'Choose a session'));
  $('session').firstChild.value = ''; lastSessions = 0;
  text('machine', 'Not connected'); text('session-status', 'Waiting for connection');
  for (const id of ['transcript', 'children', 'background', 'schedules', 'monitors', 'context', 'permissions', 'state', 'goal-state']) {
    $(id).replaceChildren(); delete $(id).dataset.rendered;
  }
  $('approval').hidden = true;
}
async function sessionGet(route, id = selected) {
  return request('/sessions/' + encodeURIComponent(id) + '/' + route);
}
async function act(route, body = {}, confirmText = '') {
  if (actionBusy) throw new Error('Another action is in flight');
  if (!selected) throw new Error('Choose a session');
  if (confirmText && !confirm(confirmText)) return false;
  actionBusy = true;
  const id = selected, epoch = generation;
  try {
    if (!token) await authenticate();
    if (epoch !== generation || id !== selected) throw new Error('Connection changed. Action not sent.');
    // Some session routes reserve id for the target or numeric approval id.
    const requestId = crypto.randomUUID();
    const payload = { id: requestId, ...body, request_id: requestId };
    const result = await request('/sessions/' + encodeURIComponent(id) + '/' + route, 'POST', payload);
    notice(result.message || (result.queued ? 'Queued at position ' + result.queued : 'Action accepted'));
    lastSessions = 0;
    return true;
  } catch (error) {
    if (error.rejected) throw error;
    throw new Error(error.message + ' The action was not retried; its outcome may be unknown.');
  } finally { actionBusy = false; }
}
async function transfer(route, method = 'GET', body) {
  if (actionBusy || !selected || !pairing) throw new Error('Choose a connected session with no action in flight');
  actionBusy = true;
  const id = selected, epoch = generation;
  try {
    if (!token) await authenticate();
    if (epoch !== generation || id !== selected) throw new Error('Connection changed. File request not sent.');
    const headers = { Authorization: 'Bearer ' + token };
    if (method === 'POST') {
      headers['Content-Type'] = 'application/octet-stream';
      headers['X-Bhai-Request-Id'] = crypto.randomUUID();
    }
    const response = await fetch(pairing.relay + '/api/sessions/' + encodeURIComponent(id) + '/' + route, {
      method, headers, body, cache: 'no-store', credentials: 'omit', referrerPolicy: 'no-referrer', redirect: 'error', signal: AbortSignal.timeout(30000)
    });
    if (!response.ok) {
      if (response.status === 401) token = '';
      throw new Error('File request failed (HTTP ' + response.status + '). Check state before retrying.');
    }
    return response;
  } finally { actionBusy = false; }
}
function updateSessions(rows) {
  const list = JSON.stringify(rows);
  if (rendered.get('sessions') === list) return;
  rendered.set('sessions', list);
  const options = [node('option', 'Choose a session')]; options[0].value = '';
  for (const row of rows) {
    const option = node('option', (row.title || 'bhai') + ' · ' + row.id.slice(0, 8) + ' · ' + (row.project || '') + (row.connected ? '' : ' (offline)'));
    option.value = row.id; options.push(option);
  }
  if (selected && !rows.some(row => row.id === selected)) {
    const offline = node('option', 'Reconnecting to ' + selected);
    offline.value = selected; options.push(offline);
  }
  $('session').replaceChildren(...options);
  $('session').value = selected;
  const connected = rows.filter(row => row.connected);
  if (!selected && connected.length === 1) {
    $('session').value = connected[0].id; $('session').onchange();
  }
}
function inline(parent, value) {
  const pattern = /(`[^`\n]+`|\*\*[^*\n]+\*\*|\*[^*\n]+\*|\[[^\]\n]+\]\([^\s)]+\))/g;
  let offset = 0;
  for (const match of value.matchAll(pattern)) {
    parent.append(document.createTextNode(value.slice(offset, match.index)));
    const part = match[0];
    if (part.startsWith('`')) parent.append(node('code', part.slice(1, -1)));
    else if (part.startsWith('**')) parent.append(node('strong', part.slice(2, -2)));
    else if (part.startsWith('*')) parent.append(node('em', part.slice(1, -1)));
    else {
      const link = /^\[([^\]]+)\]\(([^\s)]+)\)$/.exec(part);
      if (/^https?:\/\//i.test(link[2])) {
        const a = node('a', link[1]); a.href = link[2]; a.target = '_blank'; a.rel = 'noopener noreferrer'; parent.append(a);
      } else parent.append(document.createTextNode(part));
    }
    offset = match.index + part.length;
  }
  parent.append(document.createTextNode(value.slice(offset)));
}
function message(value) {
  const container = node('div', undefined, 'message');
  const lines = String(value).split('\n');
  let paragraph = [], list = null;
  function flush() {
    if (paragraph.length) { const p = node('p'); inline(p, paragraph.join('\n')); container.append(p); paragraph = []; }
    list = null;
  }
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i], fence = /^\s*```([^`]*)$/.exec(line);
    if (fence) {
      flush(); const code = [];
      while (++i < lines.length && !/^\s*```\s*$/.test(lines[i])) code.push(lines[i]);
      const block = node('div', undefined, 'code-block'), bar = node('div', undefined, 'row');
      bar.append(node('span', fence[1].trim() || 'code'));
      button(bar, 'Copy', async () => { await navigator.clipboard.writeText(code.join('\n')); });
      const pre = node('pre'); pre.append(node('code', code.join('\n'))); block.append(bar, pre); container.append(block);
    } else if (line.includes('|') && i + 1 < lines.length && /^\s*\|?\s*:?-{3,}:?\s*(\|\s*:?-{3,}:?\s*)+\|?\s*$/.test(lines[i + 1])) {
      flush(); const table = node('table'), scroll = node('div', undefined, 'table-scroll');
      function cells(row) { return row.trim().replace(/^\||\|$/g, '').split('|').map(cell => cell.trim()); }
      function tableRow(row, tag) {
        const tr = node('tr');
        for (const cell of cells(row)) { const td = node(tag); inline(td, cell); tr.append(td); }
        return tr;
      }
      const head = node('thead'), body = node('tbody'); head.append(tableRow(line, 'th')); i++;
      while (i + 1 < lines.length && lines[i + 1].trim() && lines[i + 1].includes('|')) body.append(tableRow(lines[++i], 'td'));
      table.append(head, body); scroll.append(table); container.append(scroll);
    } else if (!line.trim()) flush();
    else if (/^#{1,6}\s/.test(line)) {
      flush(); const heading = /^(#{1,6})\s+(.*)$/.exec(line), el = node('h' + Math.min(4, heading[1].length + 1));
      inline(el, heading[2]); container.append(el);
    } else if (/^\s*(?:[-*+] |\d+\. )/.test(line)) {
      const item = /^\s*([-*+]|\d+\.)\s+(.*)$/.exec(line), tag = /^\d/.test(item[1]) ? 'ol' : 'ul';
      if (!list || list.localName !== tag) { flush(); list = node(tag); container.append(list); }
      const li = node('li'); inline(li, item[2]); list.append(li);
    } else if (/^>\s?/.test(line)) {
      flush(); const quote = node('blockquote'); inline(quote, line.replace(/^>\s?/, '')); container.append(quote);
    } else { if (list) flush(); paragraph.push(line); }
  }
  flush(); return container;
}
function entries(parent, rows) {
  const fingerprint = JSON.stringify(rows);
  if (parent.dataset.rendered === fingerprint) return;
  parent.dataset.rendered = fingerprint;
  const top = parent.scrollTop;
  const wasFollowing = parent.id === 'transcript' && $('follow').checked;
  if (!rows?.length) {
    parent.replaceChildren(node('p', 'Start a conversation. Your messages and bhai’s replies appear here.', 'empty-chat'));
    return;
  }
  for (const [index, entry] of rows.entries()) {
    const signature = JSON.stringify(entry), previous = parent.children[index];
    if (previous?.dataset.entry === signature) continue;
    const kind = entry.kind || 'info', value = entry.data ?? entry.text ?? '';
    const el = node('article', undefined, 'entry');
    if (['user', 'assistant', 'commentary', 'command', 'running', 'output', 'diff', 'reasoning', 'summary', 'info', 'done', 'automatic', 'failed', 'error', 'rejected'].includes(kind)) el.classList.add(kind);
    el.dataset.entry = signature;
    if (['output', 'diff', 'reasoning', 'summary'].includes(kind)) {
      const fold = node('details'); fold.open = !!previous?.querySelector('details')?.open;
      fold.append(node('summary', { output: 'Tool output', diff: 'Changes', reasoning: 'Thinking', summary: 'Conversation summary' }[kind]), node('pre', pretty(value))); el.append(fold);
    } else if (kind === 'command') {
      el.append(node('div', value.tool || 'Tool', 'kind'), node('pre', value.summary || pretty(value)));
    } else if (kind === 'running') {
      el.append(node('div', 'Running · ' + (value.lines || 0) + ' lines', 'kind'), node('pre', value.tail || ''));
    } else if (['assistant', 'commentary', 'summary'].includes(kind)) {
      el.append(node('div', kind === 'assistant' ? 'bhai' : 'Working', 'kind'), message(pretty(value)));
    } else if (kind === 'user') {
      const body = node('div', undefined, 'message'); body.append(node('p', pretty(value)));
      el.append(node('div', 'You', 'kind'), body);
    } else el.append(node('div', kind, 'kind'), node('pre', pretty(value)));
    if (previous) previous.replaceWith(el); else parent.append(el);
  }
  while (parent.children.length > rows.length) parent.lastChild.remove();
  parent.scrollTop = wasFollowing ? parent.scrollHeight : top;
}
function approval(pending) {
  const fingerprint = JSON.stringify(pending);
  if (rendered.get('approval') === fingerprint) return;
  rendered.set('approval', fingerprint);
  $('approval').hidden = !pending;
  $('approval-buttons').replaceChildren();
  if (!pending) return;
  text('approval-text', pending); $('approval-text').scrollTop = 0;
  const target = { id: pending.id };
  button($('approval-buttons'), 'Approve once', () => act('approve', target));
  for (const remember of ['exact', 'prefix']) {
    if (pending[remember]) button($('approval-buttons'), 'Approve + remember ' + remember,
      () => act('approve', { ...target, remember }, 'Remember permission rule: ' + pending[remember] + '?'));
  }
  button($('approval-buttons'), 'Reject', () => act('reject', target), true);
}
function snapshot(data) {
  currentState = data.state || {};
  const s = currentState;
  text('session-status', (s.pending ? 'Approval needed' : s.working ? 'Working' : 'Ready') + ' · ' + (s.model || 'bhai') + ' · ' + (s.mode || 'ask') + ((s.queued || []).length ? ' · ' + s.queued.length + ' queued' : ''));
  $('stop-turn').hidden = !s.working;
  text('state', s); text('goal-state', { goal: s.goal, plan: s.plan });
  approval(s.pending); entries($('transcript'), data.transcript || []);
  for (const id of ['model', 'effort', 'mode']) {
    if (document.activeElement !== $(id) && !$(id).dataset.dirty) $(id).value = s[id] || '';
  }
  if (document.activeElement !== $('fast') && !actionBusy) $('fast').checked = !!s.fast;
  renderChildren(data.children || []);
}
function renderChildren(rows) {
  const fingerprint = JSON.stringify(rows);
  if (rendered.get('children') === fingerprint || $('children').contains(document.activeElement)) return;
  const drafts = new Map(Array.from($('children').children, panel => [panel.dataset.id,
    { open: panel.open, text: panel.querySelector('textarea')?.value || '' }]));
  rendered.set('children', fingerprint); $('children').replaceChildren();
  if (!rows.length) $('children').append(node('p', 'No children'));
  for (const row of rows) {
    const child = row.child || {}, panel = node('details');
    panel.dataset.id = child.id; panel.open = !!drafts.get(child.id)?.open;
    panel.append(node('summary', (child.name || child.id) + ' · ' + (child.status || '')), node('pre', pretty(child)));
    const transcript = node('div'); entries(transcript, row.entries); panel.append(transcript);
    const form = node('form'), label = node('label', 'Steer child'), input = node('textarea');
    input.required = true; input.value = drafts.get(child.id)?.text || '';
    label.append(input); form.append(label, node('button', 'Send to child'));
    form.onsubmit = event => { event.preventDefault(); run(async () => { if (await act('steer', { id: child.id, text: input.value })) input.value = ''; }, form.lastChild); };
    panel.append(form);
    button(panel, 'Interrupt child', () => act('children/' + encodeURIComponent(child.id) + '/interrupt', {}, 'Interrupt this child?'), true);
    $('children').append(panel);
  }
}
async function extras(id, epoch) {
  for (const [panel, route] of [['background-panel', 'background'], ['background-panel', 'monitors'], ['schedules-panel', 'schedules']]) {
    if (!$(panel).open) continue;
    try {
      const data = await sessionGet(route, id);
      if (selected !== id || generation !== epoch) return;
      const fingerprint = JSON.stringify(data);
      if (rendered.get(route) === fingerprint) continue;
      rendered.set(route, fingerprint);
      if (route === 'monitors') { text('monitors', data); continue; }
      const container = $(route); container.replaceChildren();
      for (const row of data[route] || []) {
        const el = node('article', undefined, 'entry'); el.append(node('pre', pretty(row)));
        if (route === 'schedules') button(el, 'Cancel schedule', () => act('schedule/cancel', { id: row.id }, 'Cancel this schedule?'), true);
        else button(el, 'Stop', () => act('background/kill', { id: row.id, kind: row.kind }, 'Stop this background item?'), true);
        container.append(el);
      }
      if (!(data[route] || []).length) container.append(node('p', 'No ' + route));
      if (data.unreadable?.length) container.append(node('pre', pretty(data.unreadable)));
    } catch (error) {
      if (selected === id && generation === epoch) { rendered.delete(route); text(route, error.message); }
    }
  }
}
async function refresh() {
  if (polling || !pairing) return;
  polling = true;
  const epoch = generation;
  try {
    if (!token) await authenticate();
    if (epoch !== generation || !token) return;
    if (Date.now() - lastSessions > 5000) {
      const result = await request('/sessions');
      if (epoch !== generation) return;
      updateSessions(result.sessions || []); lastSessions = Date.now();
    }
    const id = selected;
    if (id) {
      const data = await sessionGet('snapshot', id);
      if (selected !== id || generation !== epoch) return;
      snapshot(data); await extras(id, epoch);
    }
    if (epoch === generation) status('Connected · updated ' + new Date().toLocaleTimeString());
  } catch (error) { if (epoch === generation) { status('Disconnected · retrying reads'); notice(error.message); } }
  finally { polling = false; }
}
async function loadContext() {
  const id = selected, epoch = generation;
  if (!id) return;
  for (const route of ['context', 'permissions']) {
    try {
      const data = await sessionGet(route, id);
      if (selected === id && generation === epoch) text(route, data);
    } catch (error) { if (selected === id && generation === epoch) text(route, error.message); }
  }
}
function form(id, route, body, clear) {
  $(id).onsubmit = event => {
    event.preventDefault();
    run(async () => { if (await act(route, body()) && clear) clear(); }, $(id).querySelector('button'));
  };
}
function sizePrompt() {
  $('prompt').style.height = 'auto';
  $('prompt').style.height = Math.min(140, $('prompt').scrollHeight) + 'px';
}
$('prompt').oninput = sizePrompt;
$('stop-turn').onclick = () => run(() => act('interrupt'), $('stop-turn'));
$('transcript').onscroll = () => {
  const el = $('transcript');
  $('follow').checked = el.scrollHeight - el.scrollTop - el.clientHeight < 60;
};
$('follow').onchange = () => { if ($('follow').checked) $('transcript').scrollTop = $('transcript').scrollHeight; };
form('prompt-form', 'prompt', () => ({ text: $('prompt').value }), () => { $('prompt').value = ''; sizePrompt(); });
$('shell-form').onsubmit = event => {
  event.preventDefault();
  run(async () => {
    if (await act('shell', { command: $('shell-command').value }, 'Run this shell command on the laptop as you?')) $('shell-command').value = '';
  }, $('shell-form').querySelector('button'));
};
$('shell-background').onclick = () => run(() => act('shell/background'), $('shell-background'));
$('upload-file').onchange = () => { if (!$('upload-path').value) $('upload-path').value = $('upload-file').files[0]?.name || ''; };
$('upload-form').onsubmit = event => {
  event.preventDefault();
  run(async () => {
    const file = $('upload-file').files[0];
    if (!file || file.size > 16 * 1024 * 1024) throw new Error('Choose a file no larger than 16 MiB');
    if ($('overwrite').checked && !confirm('Replace the file at this project-relative path?')) return;
    const query = new URLSearchParams({ path: $('upload-path').value, overwrite: $('overwrite').checked ? '1' : '0' });
    await transfer('upload?' + query, 'POST', file);
    notice('File uploaded. Mention its project-relative path in your prompt.');
  }, $('upload-form').querySelector('button'));
};
$('download-form').onsubmit = event => {
  event.preventDefault();
  run(async () => {
    const path = $('download-path').value;
    const response = await transfer('file?' + new URLSearchParams({ path }));
    const url = URL.createObjectURL(await response.blob());
    const link = node('a'); link.href = url; link.download = path.split('/').pop() || 'download';
    document.body.append(link); link.click(); link.remove(); setTimeout(() => URL.revokeObjectURL(url), 1000);
  }, $('download-form').querySelector('button'));
};
button($('turn-actions'), 'Clear queued prompts', () => act('queue/clear', {}, 'Clear all queued prompts?'), true);
form('model-form', 'model', () => ({ model: $('model').value.trim(), ...($('effort').value.trim() ? { effort: $('effort').value.trim() } : {}) }), () => {
  delete $('model').dataset.dirty; delete $('effort').dataset.dirty;
});
form('mode-form', 'mode', () => {
  if ($('mode').value === 'bypass' && !confirm('Enable bypass mode without tool approvals?')) throw new Error('Mode unchanged');
  return { mode: $('mode').value };
}, () => { delete $('mode').dataset.dirty; });
for (const id of ['model', 'effort', 'mode']) $(id).oninput = () => { $(id).dataset.dirty = 'true'; };
form('goal-form', 'goal', () => ({ text: $('goal-text').value }));
form('allow-form', 'allow', () => {
  if (!confirm('Allow rule ' + $('rule').value + '?')) throw new Error('Rule unchanged');
  return { rule: $('rule').value };
});
form('schedule-form', 'schedule', () => ({ spec: $('spec').value, text: $('schedule-text').value,
  times: $('times').value ? Number($('times').value) : null, lasts: $('lasts').value || null }));
for (const [label, route] of [['Interrupt', 'interrupt'], ['Interrupt parent turn', 'interrupt/turn'], ['Retry failed turn', 'retry'], ['Resume turn', 'resume']]) {
  button($('turn-actions'), label, () => act(route), route.startsWith('interrupt'));
}
for (const command of ['pause', 'resume', 'clear']) button($('goal-actions'), command + ' goal', () => act('goal', { text: command }, command === 'clear' ? 'Clear this goal?' : ''));
button($('trust-actions'), 'Trust project', () => act('trust', {}, 'Trust this project and its instructions?'), true);
button($('trust-actions'), 'Untrust project', () => act('untrust'));
$('fast').onchange = () => run(() => act('fast', { on: $('fast').checked }), $('fast'));
$('session').onchange = () => {
  selected = $('session').value; rendered.delete('approval'); rendered.delete('children');
  $('controls').hidden = !selected; $('approval').hidden = true;
  $('follow').checked = true;
  view(selected ? 'chat' : 'connection');
  for (const id of ['model', 'effort', 'mode']) delete $(id).dataset.dirty;
  for (const id of ['transcript', 'children', 'background', 'schedules', 'monitors', 'context', 'permissions', 'state', 'goal-state']) {
    $(id).replaceChildren(); delete $(id).dataset.rendered; rendered.delete(id);
  }
  run(refresh);
};
$('refresh').onclick = () => run(refresh);
$('context-refresh').onclick = () => run(loadContext, $('context-refresh'));
$('reconnect').onclick = () => run(async () => { token = ''; await authenticate(); lastSessions = 0; await refresh(); }, $('reconnect'));
$('pair-form').onsubmit = event => { event.preventDefault(); run(() => importPairing($('pair-data').value.trim()), $('pair-form').querySelector('button')); };
$('forget').onclick = () => run(async () => {
  if (!confirm('Forget the saved controller key on this browser? This does not revoke copies on other devices.')) return;
  await forgetPairing(); generation++; token = ''; pairing = null; privateKey = null; authenticating = null; selected = '';
  stopCamera(); resetView(); $('pairing').open = true; $('pair-data').value = ''; $('relay').value = ''; notice(); status('Key forgotten');
});
async function readQR(source) {
  if (detector) {
    try {
      const codes = await detector.detect(source);
      if (codes.length) return codes[0].rawValue;
    } catch { detector = null; }
  }
  if (!scanContext || typeof window.jsQR !== 'function') throw new Error('QR scanner unavailable. Reload or paste pairing data.');
  const width = source.videoWidth || source.naturalWidth;
  const height = source.videoHeight || source.naturalHeight;
  if (!width || !height) return '';
  const scale = Math.min(1, (source === $('video') ? 1280 : 2048) / Math.max(width, height));
  scanCanvas.width = Math.max(1, Math.round(width * scale));
  scanCanvas.height = Math.max(1, Math.round(height * scale));
  scanContext.drawImage(source, 0, 0, scanCanvas.width, scanCanvas.height);
  const pixels = scanContext.getImageData(0, 0, scanCanvas.width, scanCanvas.height);
  try {
    return window.jsQR(pixels.data, pixels.width, pixels.height)?.data || '';
  } finally { scanCanvas.width = scanCanvas.height = 0; }
}
function stopCamera() {
  cameraEpoch++;
  clearTimeout(scanTimer); scanTimer = null;
  if (stream) stream.getTracks().forEach(track => track.stop());
  stream = null; $('video').srcObject = null; $('video').hidden = true; $('stop-camera').hidden = true;
  text('scan-help', scanHelp);
}
async function scanCamera(epoch) {
  if (!stream || epoch !== cameraEpoch) return;
  try {
    const data = await readQR($('video'));
    if (!stream || epoch !== cameraEpoch) return;
    if (data) { stopCamera(); await run(() => importPairing(data)); return; }
  } catch {
    if (epoch !== cameraEpoch) return;
    stopCamera(); notice('Camera frame could not be read. Try a QR photo or paste pairing data.'); return;
  }
  if (stream && epoch === cameraEpoch) scanTimer = setTimeout(() => scanCamera(epoch), 300);
}
$('stop-camera').onclick = stopCamera;
$('pairing').addEventListener('toggle', () => { if (!$('pairing').open) stopCamera(); });
$('camera').onclick = () => run(async () => {
  stopCamera();
  const epoch = cameraEpoch;
  text('scan-help', 'Requesting camera access. Allow access to scan your pairing QR.');
  try {
    const camera = await navigator.mediaDevices.getUserMedia({ video: { facingMode: { ideal: 'environment' } }, audio: false });
    if (epoch !== cameraEpoch || !$('pairing').open || document.hidden) { camera.getTracks().forEach(track => track.stop()); return; }
    stream = camera;
    $('video').srcObject = stream; $('video').hidden = false; $('stop-camera').hidden = false;
    await $('video').play();
    if (epoch !== cameraEpoch) return;
    text('scan-help', 'Scanning on this device. Point the rear camera at the entire QR code in good light.');
    await scanCamera(epoch);
  } catch (error) {
    if (epoch !== cameraEpoch) return;
    stopCamera();
    throw new Error(error.name === 'NotAllowedError' ? 'Camera permission denied. Allow camera access in browser settings, choose a QR photo, or paste pairing data.' : 'Camera could not start. Choose a QR photo or paste pairing data.');
  }
}, $('camera'));
$('photo').onchange = () => run(async () => {
  const file = $('photo').files[0]; if (!file) return;
  stopCamera();
  const url = URL.createObjectURL(file), image = new Image();
  try {
    text('scan-help', 'Reading QR photo on this device.');
    await new Promise((resolve, reject) => {
      image.onload = resolve;
      image.onerror = () => reject(new Error('Photo could not be opened. Try a PNG or JPEG, or paste pairing data.'));
      image.src = url;
    });
    const data = await readQR(image);
    if (!data) throw new Error('No QR code found. Try a clear, cropped photo or paste pairing data.');
    await importPairing(data);
  } finally { URL.revokeObjectURL(url); image.src = ''; $('photo').value = ''; text('scan-help', scanHelp); }
}, $('photo'));
async function init() {
  // Pairing secrets are never accepted through URLs.
  if (location.hash) history.replaceState(null, '', location.pathname + location.search);
  try {
    if ('BarcodeDetector' in window && (await BarcodeDetector.getSupportedFormats()).includes('qr_code')) detector = new BarcodeDetector({ formats: ['qr_code'] });
  } catch { detector = null; }
  const scanner = !!detector || (typeof window.jsQR === 'function' && !!scanContext);
  $('camera').disabled = !scanner || !navigator.mediaDevices?.getUserMedia;
  $('photo').disabled = !scanner;
  text('scan-help', !scanner ? 'QR scanner unavailable. Reload or paste pairing data.' : !navigator.mediaDevices?.getUserMedia ? 'Camera unavailable. Open this page over HTTPS, choose a QR photo, or paste pairing data. Photos are decoded only on this device.' : scanHelp);
  try {
    const saved = await loadPairing();
    if (saved) {
      pairing = saved.data; privateKey = saved.key;
      $('pairing').open = false; await refresh();
    }
  } catch { notice('Could not load saved pairing. Re-pair or forget the saved key.'); }
  setInterval(() => { if (!document.hidden) void refresh(); }, 1000);
}
document.addEventListener('visibilitychange', () => { if (document.hidden) stopCamera(); else void refresh(); });
window.addEventListener('pagehide', stopCamera);
void init();
