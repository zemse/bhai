// Run with node --test tests/remote_ui.mjs (Node 22+ and Chrome).
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';

// The page as the relay serves it: the same files at the same paths, under the policy
// `security()` in src/relay.rs sends, so what the policy would block fails here too.
const file = path => readFileSync(new URL('../' + path, import.meta.url));
const policy = /const CSP: &str = "([^"]+)";/.exec(file('src/relay.rs').toString())[1];
const served = {
  '/': ['assets/remote.html', 'text/html; charset=utf-8'],
  '/static/remote.js': ['assets/remote.js', 'text/javascript; charset=utf-8'],
  '/static/remote.css': ['assets/remote.css', 'text/css; charset=utf-8'],
  '/static/jsQR.js': ['assets/vendor/jsQR.js', 'text/javascript; charset=utf-8'],
};

const chrome = process.env.CHROME_BIN || [
  '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
  '/usr/bin/google-chrome', '/usr/bin/chromium',
].find(existsSync);

test('remote conversation is rich, safe and visible on phone screens', { skip: !chrome, timeout: 30000 }, async () => {
  const profile = mkdtempSync(join(tmpdir(), 'bhai-remote-ui-'));
  const child = spawn(chrome, ['--headless=new', '--remote-debugging-port=0', '--no-first-run',
    '--no-default-browser-check', '--user-data-dir=' + profile, 'about:blank'], { stdio: ['ignore', 'ignore', 'pipe'] });
  const relay = createServer((request, response) => {
    const found = served[request.url];
    response.writeHead(found ? 200 : 404, { 'content-type': found?.[1] ?? 'application/json', 'content-security-policy': policy });
    response.end(found ? file(found[0]) : '{"error":"not here"}');
  });
  await new Promise(resolve => relay.listen(0, '127.0.0.1', resolve));
  const origin = 'http://127.0.0.1:' + relay.address().port;
  let socket;
  const exited = new Promise(resolve => child.once('close', resolve));
  try {
    const address = await new Promise((resolve, reject) => {
      let output = '';
      const timer = setTimeout(() => reject(new Error('Chrome startup timed out')), 10000);
      child.once('error', reject);
      child.stderr.on('data', data => {
        output += data;
        const match = /DevTools listening on (ws:\/\/[^\s]+)/.exec(output);
        if (match) { clearTimeout(timer); resolve(match[1]); }
      });
    });
    socket = new WebSocket(address);
    await new Promise((resolve, reject) => { socket.onopen = resolve; socket.onerror = reject; });
    let next = 0, session;
    const pending = new Map(), errors = [];
    socket.onmessage = event => {
      const data = JSON.parse(event.data);
      if (data.method === 'Runtime.exceptionThrown') errors.push(data.params.exceptionDetails.text);
      if (!data.id) return;
      const waiter = pending.get(data.id); pending.delete(data.id);
      if (data.error) waiter.reject(new Error(JSON.stringify(data.error))); else waiter.resolve(data.result);
    };
    const call = (method, params = {}) => new Promise((resolve, reject) => {
      const id = ++next; pending.set(id, { resolve, reject });
      socket.send(JSON.stringify({ id, method, params, ...(session ? { sessionId: session } : {}) }));
    });
    const { targetId } = await call('Target.createTarget', { url: 'about:blank' });
    session = (await call('Target.attachToTarget', { targetId, flatten: true })).sessionId;
    await call('Runtime.enable');
    const evaluate = async expression => {
      const result = await call('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true });
      if (result.exceptionDetails) throw new Error(result.exceptionDetails.exception?.description || result.exceptionDetails.text);
      return result.result.value;
    };
    await call('Emulation.setDeviceMetricsOverride', { width: 390, height: 844, deviceScaleFactor: 1, mobile: true });
    await call('Page.enable');
    await call('Page.addScriptToEvaluateOnNewDocument', { source:
      'window.blocked = []; document.addEventListener("securitypolicyviolation", event => blocked.push(event.effectiveDirective + " " + event.blockedURI));' });
    await call('Page.navigate', { url: origin + '/' });
    for (let i = 0; i < 100; i++) {
      if (await evaluate('typeof snapshot === "function"')) break;
      await new Promise(resolve => setTimeout(resolve, 50));
    }
    const transcript = [
      { kind: 'user', data: 'Make the mobile chat readable.' },
      { kind: 'commentary', data: 'I will check the layout and preserve **approvals**.' },
      { kind: 'command', data: { tool: 'bash', summary: 'cargo test --locked' } },
      { kind: 'output', data: '221 tests passed' },
      { kind: 'assistant', data: '# Mobile chat\n\nReadable **messages**, *emphasis* and `inline code`.\n\n- Conversation first\n- Tools stay accessible\n\n```rust\nlet ready = true;\n```\n\n[Docs](https://example.com)\n\n<img src=x onerror=alert(1)> [bad](javascript:alert)\n\n> Keep the key private.' },
    ];
    transcript[4].data += '\n\n| Check | Result |\n| --- | --- |\n| **Mobile** | Ready |';
    const state = { model: 'gpt-test', mode: 'ask', working: true, queued: [] };
    const data = { title: 'Mobile UI', state, transcript, children: [] };
    await evaluate(`updateSessions([{ id: 'test-session', title: 'Mobile UI', project: '/project', connected: true }]); snapshot(${JSON.stringify(data)});`);
    assert.equal(await evaluate('document.body.dataset.view'), 'chat');
    assert.equal(await evaluate('$("controls").hidden'), false);
    await evaluate('status("Connected · updated 5:00:00 PM")');
    assert.equal(await evaluate('$("status").textContent'), 'Connected');
    assert.equal(await evaluate('$("transcript").querySelector("table tbody strong").textContent'), 'Mobile');
    assert.equal(await evaluate('$("transcript").querySelector("strong").textContent'), 'approvals');
    assert.equal(await evaluate('$("transcript").querySelector(".command pre").textContent'), 'cargo test --locked');
    assert.equal(await evaluate('$("transcript").querySelector(".code-block code").textContent'), 'let ready = true;');
    assert.equal(await evaluate('$("transcript").querySelectorAll("img, script, a[href^=javascript]").length'), 0);
    assert.equal(await evaluate('$("transcript").querySelector("a").rel'), 'noopener noreferrer');
    assert.equal(await evaluate('$("transcript").querySelector(".output details").open'), false);
    await evaluate('window.firstEntry = $("transcript").firstChild; $("transcript").querySelector(".output details").open = true');
    data.transcript.push({ kind: 'assistant', data: 'One more streaming update.' });
    await evaluate(`snapshot(${JSON.stringify(data)})`);
    assert.equal(await evaluate('window.firstEntry === $("transcript").firstChild'), true);
    assert.equal(await evaluate('$("transcript").querySelector(".output details").open'), true);
    for (const width of [320, 390, 768, 1280]) {
      await call('Emulation.setDeviceMetricsOverride', { width, height: 844, deviceScaleFactor: 1, mobile: true });
      await evaluate('new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))');
      const geometry = await evaluate(`(() => {
        const chat = $('transcript').getBoundingClientRect(), prompt = $('prompt').getBoundingClientRect();
        return { height: chat.height, bottom: prompt.bottom, viewport: visualViewport.height,
          width: document.documentElement.clientWidth, scroll: document.documentElement.scrollWidth };
      })()`);
      assert.ok(geometry.height > 250, JSON.stringify({ width, geometry }));
      assert.ok(geometry.bottom <= geometry.viewport, JSON.stringify({ width, geometry }));
      assert.ok(geometry.scroll <= geometry.width, JSON.stringify({ width, geometry }));
    }
    await call('Emulation.setDeviceMetricsOverride', { width: 390, height: 844, deviceScaleFactor: 1, mobile: true });
    await evaluate('new Promise(resolve => requestAnimationFrame(resolve))');
    if (process.env.BHAI_UI_SCREENSHOT) {
      await evaluate('$("transcript").scrollTop = 0');
      const image = await call('Page.captureScreenshot', { format: 'png' });
      writeFileSync(process.env.BHAI_UI_SCREENSHOT, Buffer.from(image.data, 'base64'));
    }
    await call('Emulation.setDeviceMetricsOverride', { width: 390, height: 500, deviceScaleFactor: 1, mobile: true });
    await evaluate('new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))');
    assert.ok(await evaluate('$("prompt").getBoundingClientRect().bottom <= visualViewport.height'));
    assert.ok(await evaluate('$("transcript").clientHeight > 80'));
    await call('Emulation.setDeviceMetricsOverride', { width: 390, height: 844, deviceScaleFactor: 1, mobile: true });
    await evaluate('new Promise(resolve => requestAnimationFrame(resolve))');
    data.state.pending = { id: 7, tool: 'bash', command: 'cargo test' };
    await evaluate(`snapshot(${JSON.stringify(data)})`);
    assert.equal(await evaluate('$("approval").hidden'), false);
    assert.ok(await evaluate('$("transcript").clientHeight > 100'));
    await evaluate(`window.sent = []; window.originalRequest = request;
      request = async (path, method, body) => { sent.push({ path, method, body }); return {}; };
      token = 'synthetic-test-token'; $('prompt').value = 'Hello from the phone';
      $('prompt-form').onsubmit(new Event('submit', { cancelable: true }));
      new Promise(resolve => setTimeout(resolve, 0));`);
    assert.equal(await evaluate('sent[0].path'), '/sessions/test-session/prompt');
    assert.equal(await evaluate('sent[0].body.text'), 'Hello from the phone');
    assert.equal(await evaluate('$("prompt").value'), '');
    await evaluate('$("approval-buttons").firstChild.onclick()');
    assert.equal(await evaluate('sent[1].path'), '/sessions/test-session/approve');
    assert.equal(await evaluate('sent[1].body.id'), 7);
    await evaluate('$("stop-turn").onclick()');
    assert.equal(await evaluate('sent[2].path'), '/sessions/test-session/interrupt');
    await evaluate(`request = async () => ({ message: 'first line\\nsecond line' });
      $('prompt').value = '/plan';
      $('prompt-form').onsubmit(new Event('submit', { cancelable: true }));
      new Promise(resolve => setTimeout(resolve, 0));`);
    assert.equal(await evaluate('$("notice").textContent'), 'first line\nsecond line');
    await evaluate('request = window.originalRequest; token = ""');
    await evaluate('$("view-tools").click()');
    assert.equal(await evaluate('getComputedStyle($("tools")).display === "none"'), false);
    assert.equal(await evaluate('getComputedStyle($("chat-panel")).display'), 'none');
    await evaluate('$("view-connection").click()');
    assert.equal(await evaluate('getComputedStyle($("pairing")).display === "none"'), false);
    await evaluate('$("view-chat").click()');
    const many = Array.from({ length: 40 }, (_, i) => ({ kind: 'assistant', data: 'Message ' + i + '\n\nA readable conversation.' }));
    await evaluate(`entries($('transcript'), ${JSON.stringify(many)}); $('follow').checked = false; $('transcript').scrollTop = 0;`);
    many.push({ kind: 'assistant', data: 'New answer' });
    await evaluate(`entries($('transcript'), ${JSON.stringify(many)})`);
    assert.equal(await evaluate('$("transcript").scrollTop'), 0);
    await evaluate('$("follow").checked = true; $("follow").onchange()');
    assert.ok(await evaluate('$("transcript").scrollTop > 0'));
    await evaluate('entries($("transcript"), [])');
    assert.match(await evaluate('$("transcript").textContent'), /Start a conversation/);

    // The page loaded and ran with nothing the policy had to block, and nothing in the
    // page is inline: no script, style or handler in the markup.
    assert.deepEqual(await evaluate('blocked'), []);
    assert.doesNotMatch(policy, /unsafe/);
    assert.doesNotMatch(file('assets/remote.html').toString(), /<script(?![^>]* src=)|<style|\sstyle=|\son[a-z]+=/);
    assert.equal(await evaluate('typeof jsQR'), 'function');

    // A pairing an older page left in localStorage, the key's bytes included, moves to
    // IndexedDB as a key that signs and cannot be exported, and the bytes are gone.
    const pair = await crypto.subtle.generateKey({ name: 'ECDSA', namedCurve: 'P-256' }, true, ['sign', 'verify']);
    const b64 = bytes => Buffer.from(bytes).toString('base64url');
    const secret = b64(await crypto.subtle.exportKey('pkcs8', pair.privateKey));
    const publicKey = b64(await crypto.subtle.exportKey('raw', pair.publicKey));
    await evaluate(`localStorage.setItem(legacyKey, ${JSON.stringify(JSON.stringify({ v: 1, relay: origin, key: secret }))})`);
    const kept = await evaluate(`(async () => {
      const saved = await loadPairing();
      const record = await stored('readonly', store => store.get('controller'));
      const signature = await crypto.subtle.sign({ name: 'ECDSA', hash: 'SHA-256' }, saved.key, new TextEncoder().encode('hello'));
      const verifier = await crypto.subtle.importKey('raw', decode(saved.data.public_key), { name: 'ECDSA', namedCurve: 'P-256' }, false, ['verify']);
      return {
        data: saved.data, extractable: saved.key.extractable, usages: saved.key.usages,
        exported: await crypto.subtle.exportKey('pkcs8', saved.key).then(() => true, () => false),
        jwk: await crypto.subtle.exportKey('jwk', saved.key).then(() => true, () => false),
        fields: Object.keys(record).sort(), isKey: record.key instanceof CryptoKey,
        signs: await crypto.subtle.verify({ name: 'ECDSA', hash: 'SHA-256' }, verifier, signature, new TextEncoder().encode('hello')),
        legacy: localStorage.getItem(legacyKey), everything: JSON.stringify({ ...localStorage }) + JSON.stringify(record),
      };
    })()`);
    assert.deepEqual(kept.data, { v: 2, relay: origin, public_key: publicKey });
    assert.deepEqual([kept.extractable, kept.exported, kept.jwk], [false, false, false]);
    assert.deepEqual([kept.usages, kept.fields, kept.isKey, kept.signs], [['sign'], ['key', 'public_key', 'relay', 'v'], true, true]);
    assert.equal(kept.legacy, null);
    assert.ok(!kept.everything.includes(secret));
    // A pairing typed or scanned in is kept the same way, and forgetting removes it.
    assert.equal(await evaluate('document.getElementById("export")'), null);
    await evaluate(`(async () => { await forgetPairing(); await savePairing(await prepare(${JSON.stringify(JSON.stringify({ v: 1, relay: origin, key: secret }))})); })()`);
    assert.equal(await evaluate('loadPairing().then(saved => saved.key.extractable)'), false);
    assert.equal(await evaluate(`savePairing({ data: {}, key: { extractable: true } }).then(() => 'saved', () => 'refused')`), 'refused');
    await evaluate('forgetPairing()');
    assert.equal(await evaluate('loadPairing()'), null);
    assert.equal(await evaluate('prepare(' + JSON.stringify(JSON.stringify({ v: 1, relay: 'https://elsewhere.example', key: secret })) + ').then(() => "taken", () => "refused")'), 'refused');
    assert.deepEqual(errors, []);

    // Script that reaches the page as markup does not run.
    await evaluate(`(() => { const script = document.createElement('script'); script.textContent = 'window.ranInline = 1'; document.head.append(script);
      document.body.insertAdjacentHTML('beforeend', '<img src="/missing" onerror="window.ranHandler = 1"><p id="styled" style="color: red"></p>'); })()`);
    await new Promise(resolve => setTimeout(resolve, 200));
    assert.deepEqual(await evaluate('[window.ranInline ?? null, window.ranHandler ?? null, $("styled").style.color]'), [null, null, '']);
    assert.ok((await evaluate('blocked')).some(what => what.startsWith('script-src')));
  } finally {
    socket?.close(); child.kill('SIGTERM'); await exited; relay.close();
    rmSync(profile, { recursive: true, force: true });
  }
});
