// A terminal an agent started hangs under that agent's terminal; `unparent`
// takes it out from under it. A scratch daemon, no browser.

import { mkdirSync, rmSync, writeFileSync } from 'node:fs';
import { spawn, spawnSync } from 'node:child_process';

const SP = process.env.SP || 'C:/Users/user/AppData/Local/Temp/sessionhub-unparent';
const BIN = process.env.SH_BIN || 'C:/data/code/terminal-editor2/sessionhubd/target/debug/sessionhubd.exe';
const win = (p) => p.replaceAll('/', String.fromCharCode(92));
const PORT = 7822, TOKEN = 'uji-lepas', HOME = `${SP}/home`, PROJ = `${SP}/proj`;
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
const cli = (args, env = bare) => spawnSync(BIN, [...args, '--home', HOME], { encoding: 'utf8', env }).stdout.trim();
const a = Number(cli(['spawn', '--agent', 'terminal', '--project', win(PROJ)]));
// Started from inside the first one, as an agent there would.
const b = Number(cli(['spawn', '--agent', 'terminal', '--project', win(PROJ)], { ...bare, SESSIONHUB_TERMINAL: String(a) }));

const ws = new WebSocket(`ws://127.0.0.1:${PORT}/ws?token=${TOKEN}`);
let terminals = [];
ws.onmessage = (e) => { if (typeof e.data !== 'string') return; const m = JSON.parse(e.data); if (Array.isArray(m.terminals)) terminals = m.terminals; };
await new Promise((r) => { ws.onopen = r; });
await sleep(1500);
const parentOf = (id) => terminals.find((t) => t.id === id)?.parent ?? null;
check(a > 0 && b > a && parentOf(b) === a, `the second terminal hangs under the first (${a} ← ${b})`);
ws.send(JSON.stringify({ t: 'unparent', id: b }));
await sleep(1000);
check(terminals.some((t) => t.id === b) && parentOf(b) === null, 'detached, it stands on its own');
check(terminals.some((t) => t.id === a && t.alive), 'and its former parent is untouched');

cli(['stop']);
daemon.kill();
ws.close();
console.log(`\n${steps.filter(Boolean).length}/${steps.length} steps passed`);
process.exit(steps.every(Boolean) ? 0 : 1);
