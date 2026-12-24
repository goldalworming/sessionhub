// "Restart sessionhub" from Settings: the daemon goes down and another one
// comes up on the same port and the same home, by itself. A scratch daemon,
// no browser. (Which sessions come back is `save_revive`'s own unit test.)

import { mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { spawn, spawnSync } from 'node:child_process';

const SP = process.env.SP || 'C:/Users/user/AppData/Local/Temp/sessionhub-restart';
const BIN = process.env.SH_BIN || 'C:/data/code/terminal-editor2/sessionhubd/target/debug/sessionhubd.exe';
const PORT = 7824, TOKEN = 'uji-ulang', HOME = `${SP}/home`;
const steps = [];
const check = (c, m) => { steps.push(c); console.log(`  [${c ? ' ok ' : 'FAIL'}] ${m}`); };
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const { SESSIONHUB_TERMINAL: _own, ...bare } = process.env;

rmSync(HOME, { recursive: true, force: true });
mkdirSync(`${HOME}/.sessionhub`, { recursive: true });
writeFileSync(`${HOME}/.sessionhub/config.toml`, `port = ${PORT}\nlan_access = false\ntoken = "${TOKEN}"\n`);
const daemon = spawn(BIN, ['start', '--foreground', '--no-open', '--no-tray', '--home', HOME], { stdio: 'ignore', env: bare });
await sleep(3500);
const pid = async () => { try { return (await (await fetch(`http://127.0.0.1:${PORT}/api/status?token=${TOKEN}`)).json()).pid; } catch { return null; } };
const first = await pid();
check(first > 0, `a daemon is up (pid ${first})`);

const ws = new WebSocket(`ws://127.0.0.1:${PORT}/ws?token=${TOKEN}`);
await new Promise((r) => { ws.onopen = r; });
ws.send(JSON.stringify({ t: 'restart_daemon' }));

let second = null;
for (let i = 0; i < 60 && !(second && second !== first); i++) { await sleep(500); second = await pid(); }
// The same port: the first one has to be gone for the second to hold it.
check(second > 0 && second !== first, `another came up on the same port by itself (pid ${second})`);
const log = readFileSync(`${HOME}/.sessionhub/sessionhubd.log`, 'utf8');
check(/restart asked for from the settings panel/.test(log) && (log.match(/listening on 127\.0\.0\.1/g) || []).length === 2, 'the log shows one restart, asked for from Settings');

spawnSync(BIN, ['stop', '--home', HOME], { env: bare });
daemon.kill();
check((await pid()) === null, '(stopped again)');
console.log(`\n${steps.filter(Boolean).length}/${steps.length} steps passed`);
process.exit(steps.every(Boolean) ? 0 : 1);
