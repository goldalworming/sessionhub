// config.toml edited by hand while the daemon runs is taken in without a
// restart, and is not overwritten by the daemon's next save. A scratch
// daemon, no browser.

import { appendFileSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { spawn, spawnSync } from 'node:child_process';

const SP = process.env.SP || 'C:/Users/user/AppData/Local/Temp/sessionhub-confighand';
const BIN = process.env.SH_BIN || 'C:/data/code/terminal-editor2/sessionhubd/target/debug/sessionhubd.exe';
const PORT = 7823, TOKEN = 'uji-tangan', HOME = `${SP}/home`, FILE = `${HOME}/.sessionhub/config.toml`;
const steps = [];
const check = (c, m) => { steps.push(c); console.log(`  [${c ? ' ok ' : 'FAIL'}] ${m}`); };
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

rmSync(HOME, { recursive: true, force: true });
mkdirSync(`${HOME}/.sessionhub`, { recursive: true });
writeFileSync(FILE, `port = ${PORT}\nlan_access = false\ntoken = "${TOKEN}"\n`);
const daemon = spawn(BIN, ['start', '--foreground', '--no-open', '--no-tray', '--home', HOME], { stdio: 'ignore' });
await sleep(3500);

const ws = new WebSocket(`ws://127.0.0.1:${PORT}/ws?token=${TOKEN}`);
let machines = null;
ws.onmessage = (e) => { if (typeof e.data !== 'string') return; const m = JSON.parse(e.data); if (m.t === 'remotes') machines = m.remotes.map((r) => r.name); };
await new Promise((r) => { ws.onopen = r; });
ws.send(JSON.stringify({ t: 'remotes' }));
await sleep(800);
check(Array.isArray(machines) && machines.length === 0, 'no machines to begin with');

machines = null;
appendFileSync(FILE, `\n[[remotes]]\nname = "ditulis-tangan"\naddr = "127.0.0.1:1"\ntoken = "x"\n`);
await sleep(5000);
check(machines?.includes('ditulis-tangan'), `a machine written into the file shows up by itself (${machines})`);

// A save of the daemon's own, after: the hand edit has to survive it.
ws.send(JSON.stringify({ t: 'set_remote_commands', enabled: true }));
await sleep(3000);
const after = readFileSync(FILE, 'utf8');
check(after.includes('ditulis-tangan') && /remote_commands = true/.test(after), 'and is still in the file after the daemon saves a setting');

// A file caught half-typed: nothing is lost, nothing is rewritten.
const broken = after + '\n[[remotes]]\nname = ';
writeFileSync(FILE, broken);
await sleep(5000);
machines = null;
ws.send(JSON.stringify({ t: 'remotes' }));
await sleep(800);
check(machines?.includes('ditulis-tangan') && readFileSync(FILE, 'utf8') === broken, 'a file that cannot be read is left alone, and what runs stays');

const { SESSIONHUB_TERMINAL: _own, ...bare } = process.env;
writeFileSync(FILE, after);
spawnSync(BIN, ['stop', '--home', HOME], { env: bare });
daemon.kill();
ws.close();
console.log(`\n${steps.filter(Boolean).length}/${steps.length} steps passed`);
process.exit(steps.every(Boolean) ? 0 : 1);
