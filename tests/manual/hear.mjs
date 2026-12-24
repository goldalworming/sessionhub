// The 🎤G key on the key bar: a recording goes through the daemon to Gemini
// on OpenRouter, and what was said is typed into the terminal, not sent.
// A real call: needs OPENROUTER_API_KEY, and headless Chrome on :9222 started
// with a spoken WAV for a microphone:
//   --use-fake-ui-for-media-stream --use-fake-device-for-media-stream
//   --use-file-for-fake-audio-capture=<say.wav>%noloop
// where the WAV says "list the files in this folder and run the tests".

import { mkdirSync, rmSync, writeFileSync } from 'node:fs';
import { spawn, spawnSync } from 'node:child_process';

const SP = process.env.SP || 'C:/Users/user/AppData/Local/Temp/sessionhub-hear';
const BIN = process.env.SH_BIN || 'C:/data/code/terminal-editor2/sessionhubd/target/debug/sessionhubd.exe';
const win = (p) => p.replaceAll('/', String.fromCharCode(92));
const PORT = 7826, TOKEN = 'uji-suara', HOME = `${SP}/home`, PROJ = `${SP}/proj`;
const steps = [];
const check = (c, m) => { steps.push(c); console.log(`  [${c ? ' ok ' : 'FAIL'}] ${m}`); };
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

rmSync(HOME, { recursive: true, force: true });
mkdirSync(`${HOME}/.sessionhub`, { recursive: true });
mkdirSync(PROJ, { recursive: true });
writeFileSync(`${HOME}/.sessionhub/config.toml`, `port = ${PORT}\nlan_access = false\ntoken = "${TOKEN}"\nprojects = ['${win(PROJ)}']\n`);
const daemon = spawn(BIN, ['start', '--foreground', '--no-open', '--no-tray', '--home', HOME], { stdio: 'ignore' });
await sleep(3500);
const { SESSIONHUB_TERMINAL: _own, ...bare } = process.env;
const cli = (args) => spawnSync(BIN, [...args, '--home', HOME], { encoding: 'utf8', env: bare }).stdout.trim();
const tid = cli(['spawn', '--agent', 'terminal', '--project', win(PROJ)]);

const targets = await (await fetch('http://127.0.0.1:9222/json')).json();
const cdp = new WebSocket(targets.find((t) => t.type === 'page').webSocketDebuggerUrl);
await new Promise((r) => { cdp.onopen = r; });
let seq = 0; const pending = new Map();
cdp.onmessage = (e) => { const m = JSON.parse(e.data); if (m.id && pending.has(m.id)) { pending.get(m.id)(m); pending.delete(m.id); } };
const cmd = (method, params = {}) => { const i = ++seq; cdp.send(JSON.stringify({ id: i, method, params })); return new Promise((r) => pending.set(i, r)); };
const ev = async (e) => (await cmd('Runtime.evaluate', { expression: e, returnByValue: true, awaitPromise: true })).result?.result?.value;
const waitFor = async (expr, ms) => { const until = Date.now() + ms; while (Date.now() < until) { if (await ev(expr)) return true; await sleep(200); } return false; };

await cmd('Page.enable');
await cmd('Emulation.setDeviceMetricsOverride', { width: 390, height: 800, deviceScaleFactor: 2, mobile: true });
await cmd('Page.addScriptToEvaluateOnNewDocument', { source: `{
  const real = window.matchMedia.bind(window);
  window.matchMedia = (q) => /pointer: (coarse|fine|none)/.test(q) ? { matches: q.includes('coarse') } : real(q);
}` });
await cmd('Page.navigate', { url: `http://127.0.0.1:${PORT}/?token=${TOKEN}&t=${tid}` });
check(await waitFor(`!document.getElementById('keybar')?.hidden && !!document.querySelector('.tab.active')`, 15000), 'on a phone the key bar is up');
await sleep(1500);

const tap = (sel) => ev(`document.querySelector(${JSON.stringify(sel)}).dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, cancelable: true }))`);
const key = `#keybar [data-act="hear"]`;
await tap('#keybar [data-more]');
await tap(key);
check(await waitFor(`document.querySelector(${JSON.stringify(key)}).classList.contains('armed')`, 5000), 'tapped, the 🎤G key shows it is recording');
await sleep(4000);
await tap(key);
check(await waitFor(`document.querySelector(${JSON.stringify(key)}).textContent === '…'`, 3000), 'tapped again, it shows it is waiting for the words');

const screen = () => cli(['capture', tid]);
let out = '';
for (let i = 0; i < 60 && !/run the tests/i.test(out); i++) { await sleep(500); out = screen(); }
const typed = out.split('\n').filter((l) => /run the tests/i.test(l));
check(typed.length === 1 && /list the files/i.test(typed[0]), `what was said is on the command line, not run (${typed.length} line: ${typed[0]?.trim()})`);
check(await ev(`document.querySelector(${JSON.stringify(key)}).textContent === '🎤G'`), 'and the key is itself again');

cli(['stop']);
daemon.kill();
cdp.close();
console.log(`\n${steps.filter(Boolean).length}/${steps.length} steps passed`);
process.exit(steps.every(Boolean) ? 0 : 1);
