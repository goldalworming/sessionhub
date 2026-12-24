//! The state actor: the sole owner of the terminal map and the client list.
//! Every other thread talks to it over a channel; no shared state is held
//! while writing to a socket.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam_channel::{Receiver, Sender, TrySendError};
use tracing::{info, warn};

use crate::config::Config;
use crate::proto::{
    encode_frame, pack, AgentBrief, AgentInfo, ClientMsg, MemInfo, ProjectInfo, SavedInfo, ServerMsg,
    SessionInfo, TerminalInfo, DEFLATE_MIN,
};
use crate::pty::{Pty, PtyEvent};
use crate::registry;
use crate::ring::Ring;
use crate::typed::TypedLine;

pub type ClientId = u64;

/// Queue capacity per client. When full, the oldest chunk is dropped — the PTY
/// reader must never stall because one client is slow.
pub const CLIENT_QUEUE: usize = 256;

/// How much output history is kept per terminal for replay on attach.
pub const RING_CAP: usize = 2 * 1024 * 1024;

/// Limits for `Cmd::TermSpawn`'s per-terminal environment — generous for a
/// handful of account/config-dir variables, bounded so a script gone wrong
/// cannot hand the PTY an unbounded environment block.
const MAX_ENV_VARS: usize = 32;
const MAX_ENV_VALUE_LEN: usize = 4096;
/// A session name longer than this is cut: it has to fit a tab and a sidebar row.
const NAME_MAX: usize = 120;

pub enum Cmd {
    /// `page`: which open page this socket belongs to (`page_id`), when it said.
    /// `kind`: what opened it, coarsely (`http::client_kind`), for telemetry.
    ClientUp { id: ClientId, tx: Sender<Out>, rx: Receiver<Out>, page: Option<String>, kind: Option<&'static str>, hidden: bool },
    /// `why`: how the connection ended, as its reader saw it (`http::read_loop`).
    ClientDown { id: ClientId, why: &'static str },
    ClientMsg { id: ClientId, msg: ClientMsg },
    /// `at`: when a browser's keystroke arrived, for `Lags`; `None` for
    /// input the daemon makes up itself.
    ClientInput { term: u32, data: Vec<u8>, at: Option<Instant> },
    /// A file dragged from the browser. `term` only decides which terminal the
    /// path is later offered back to.
    ClientDrop { id: ClientId, term: u32, name: String, data: Vec<u8> },
    /// `run` names which process this came from, not just which terminal.
    ///
    /// A relaunch keeps the terminal id — that is what makes it the same tab —
    /// so for a moment the old process and the new one both answer to it. The
    /// old one's dying EOF would otherwise mark the new terminal dead the
    /// instant it started.
    /// `at`: when it was read from the PTY, for `Lags`.
    Pty { term: u32, run: u64, event: PtyEvent, at: Instant },
    /// The latest registry scan from the registry thread.
    Registry(Vec<ProjectInfo>),
    /// The latest reading from the machine sampler.
    Load { cpu_percent: f32, ram_used: u64, ram_total: u64 },
    /// What each live terminal's process tree and transcript say about work
    /// running under it. Sampled off the actor, on the load tick.
    Background(Vec<(u32, u32, Vec<crate::proto::BgJob>)>),
    /// Answer with (live terminals, total terminals) for `sessionhubd status`.
    Stats { reply: Sender<(usize, usize)> },
    /// Answer with the remote entry of this name. The actor holds the live
    /// config; the HTTP layer's snapshot is taken once at start and is already
    /// stale the moment a new machine is paired.
    Remote { name: String, reply: Sender<Option<crate::config::Remote>> },
    /// Kill every terminal, then end the actor.
    Shutdown,
    /// config.toml was written (`config::watch`) — by this actor, or by hand.
    ConfigFile,
    /// Note the agent sessions to bring back; the `Shutdown` is right behind.
    SaveRevive,

    // -------------------------------------------------------- scripted control
    //
    // `sessionhubd ls/spawn/send/capture` (main.rs), reaching in from an HTTP
    // handler rather than a WebSocket client — there is no `ClientId` here,
    // and none of these should need one. Same reply-channel shape as `Stats`
    // and `Remote` above.
    /// Every live terminal, in the same shape `State` already sends.
    TermList { reply: Sender<Vec<TerminalInfo>> },
    /// Start a terminal the way `ClientMsg::Spawn` does, minus the viewer that
    /// message registers for its own caller — a script has no viewport to
    /// negotiate a size against. `name` is never written to `config.toml`;
    /// see `resolve_target` for why that matters.
    TermSpawn {
        project: String,
        agent: String,
        resume: Option<String>,
        name: Option<String>,
        /// The terminal the caller itself runs in, when it runs in one.
        parent: Option<u32>,
        /// Extra environment for this terminal alone, layered on top of
        /// `[agents.<name>.env]` — see `validate_env` for what is allowed in
        /// here. Empty for every caller except a script that asked for it.
        env: BTreeMap<String, String>,
        reply: Sender<Result<u32, (String, String)>>,
    },
    /// Write bytes into a terminal by id or by its in-memory name — the exact
    /// same write `Cmd::ClientInput` already does, just reachable without a
    /// live WebSocket client behind it.
    TermSend { target: TermTarget, data: Vec<u8>, reply: Sender<Result<u32, String>> },
    /// The raw scrollback for one terminal. Deliberately not built on
    /// `Attach`: attaching renegotiates the PTY's size to the smallest of all
    /// its viewers, and a script reading the screen must never be the thing
    /// that shrinks it out from under someone actually looking at it.
    TermCapture { target: TermTarget, reply: Sender<Result<Vec<u8>, String>> },
    /// `sessionhubd show`: tell every browser, which decides for itself
    /// whether it is the one looking. Answers how many were told.
    Show { path: String, dir: bool, terminal: Option<u32>, reply: Sender<usize> },
}

/// How a scripted-control command names the terminal it means.
pub enum TermTarget {
    Id(u32),
    Name(String),
}

/// Find the one live terminal a script meant by an id or a name.
///
/// An id is trusted outright — whether it exists is for the caller to find
/// out from `terminals.get`, same as `Kill`/`Attach` already leave it. A name
/// is resolved globally, not per-project the way `SaveTerminal`'s `(project,
/// name)` key is: a script has no "current project" the way a browser tab
/// does, so the only sensible scope left is "every live terminal right now."
fn resolve_target(terminals: &HashMap<u32, Terminal>, target: &TermTarget) -> Result<u32, String> {
    match target {
        TermTarget::Id(id) => Ok(*id),
        TermTarget::Name(name) => {
            let mut found = terminals.values().filter(|t| t.name.as_deref() == Some(name.as_str()));
            let Some(first) = found.next() else {
                return Err(format!("no live terminal named '{name}'"));
            };
            if found.next().is_some() {
                return Err(format!(
                    "more than one live terminal is named '{name}' — use its id instead"
                ));
            }
            Ok(first.id)
        }
    }
}

/// The daemon is the authoritative gate for `Cmd::TermSpawn`'s `env` — a
/// script could be talking through a relay to a machine whose CLI never
/// validated anything, so refusing here is what actually stops a bad
/// variable from reaching a child process. Checked before `spawn_terminal`
/// is called at all: a partly-applied environment is worse than no terminal.
fn validate_env(env: &BTreeMap<String, String>) -> Result<(), String> {
    if env.len() > MAX_ENV_VARS {
        return Err(format!("too many --env variables ({}, max {MAX_ENV_VARS})", env.len()));
    }
    for (name, value) in env {
        let mut chars = name.chars();
        let starts_ok = chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
        let rest_ok = chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !starts_ok || !rest_ok {
            return Err(format!(
                "'{name}' is not a valid environment variable name (letters, digits, _ only, cannot start with a digit)"
            ));
        }
        if value.len() > MAX_ENV_VALUE_LEN {
            return Err(format!("'{name}' is too long (max {MAX_ENV_VALUE_LEN} bytes)"));
        }
        if value.contains('\0') {
            return Err(format!("'{name}' contains a NUL byte"));
        }
    }
    Ok(())
}

/// `extra_env` is empty for every caller except a script that asked for it
/// (see `Cmd::TermSpawn`) — applied last, same reasoning as why the agent's
/// own `env` already overrides TERM/COLORTERM in `Pty::spawn`.
fn merged_env(
    agent_env: &BTreeMap<String, String>,
    extra_env: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut env = agent_env.clone();
    env.extend(extra_env.iter().map(|(k, v)| (k.clone(), v.clone())));
    env
}

/// `Terminal` as the wire wants it — the one place that mapping happens, used
/// by `send_state`'s broadcast and by `Cmd::TermList` alike.
fn terminal_info(t: &Terminal) -> TerminalInfo {
    TerminalInfo {
        id: t.id,
        project: t.project.clone(),
        agent: t.agent.clone(),
        alive: t.alive,
        cols: t.cols,
        rows: t.rows,
        session_id: t.session_id.clone(),
        name: t.name.clone(),
        parent: t.parent,
        color: t.color.clone(),
        working: t.working(),
        jobs: t.jobs.clone(),
    }
}

/// Write bytes into a terminal — the one thing a keystroke, a paste, and a
/// script's `send` all reduce to. Typed-line tracking only follows a plain
/// shell; an agent's own TUI reads keys for its own prompt, and "the last
/// line typed into claude" is a sentence of English, not a command worth
/// saving.
fn deliver_input(t: &mut Terminal, data: &[u8]) {
    if let Some(p) = t.pty.as_ref() {
        p.write_input(data);
    }
    if t.agent == crate::config::TERMINAL_AGENT {
        t.typed.feed(data);
    }
}

#[derive(Debug, Clone)]
pub enum Out {
    Text(String),
    Binary(Vec<u8>),
    Pong(Vec<u8>),
}

struct Client {
    tx: Sender<Out>,
    /// A copy of the receiving end, used only to drop the oldest chunk when the
    /// queue is full. Never used to read ordinary messages.
    rx: Receiver<Out>,
    /// A chunk was dropped and the client has not been told yet (see
    /// `send_to`). Only the actor touches it.
    lost: std::cell::Cell<bool>,
    /// The page said it is not on screen (`ClientMsg::Visibility`).
    hidden: std::cell::Cell<bool>,
    /// The open page this socket belongs to (`Cmd::ClientUp`).
    page: Option<String>,
    /// Only for `client_close`, which is what tells a flaky link from a page
    /// that closed on purpose.
    since: Instant,
    kind: Option<&'static str>,
}

/// How often `daemon_lag` is written, while there is anything to say.
const LAG_EVERY: Duration = Duration::from_secs(60);

/// ...and what counts as something to say: a worst wait of this many
/// microseconds. Written every minute it was 69% of the whole telemetry file,
/// and 96% of those lines had a worst wait under 5 ms.
const LAG_WORTH: u32 = 5000;

/// The daemon's own part of a keystroke's echo, in microseconds, between two
/// `daemon_lag` reports: summed up, never one event per keystroke. Mostly the
/// wait for the actor thread, which is what a machine with every core busy
/// stretches. The web's `typing` event times the whole round trip.
#[derive(Default)]
struct Lags {
    n: u32,
    max: u32,
    /// The first `LAG_KEEP` of the interval, for the percentiles.
    some: Vec<u32>,
}

const LAG_KEEP: usize = 4096;

impl Lags {
    fn add(&mut self, d: Duration) {
        let us = d.as_micros().min(u32::MAX as u128) as u32;
        self.n += 1;
        self.max = self.max.max(us);
        if self.some.len() < LAG_KEEP {
            self.some.push(us);
        }
    }

    /// `{n, p50, p90, max}` in microseconds, and start over.
    fn take(&mut self) -> serde_json::Value {
        let mut v = std::mem::take(&mut self.some);
        v.sort_unstable();
        let at = |q: usize| v.get(v.len().saturating_sub(1) * q / 100).copied().unwrap_or(0);
        let out = serde_json::json!({ "n": self.n, "p50": at(50), "p90": at(90), "max": self.max });
        *self = Lags::default();
        out
    }
}

/// Record a client going away, with what is needed to tell why connections
/// end — how long it lived, what it was, and whether it was out of sight.
fn track_close(id: ClientId, c: &Client, why: &str, left: usize) {
    info!(client = id, why, "client disconnected");
    crate::telemetry::track(
        "client_close",
        serde_json::json!({
            "client": id,
            "clients": left,
            "why": why,
            "ms": c.since.elapsed().as_millis() as u64,
            "hidden": c.hidden.get(),
            "via": c.kind == Some("relay"),
            "kind": c.kind,
        }),
    );
}

/// Forget a client: no longer a viewer of anything, and the terminals it held
/// at its size may grow (after `GROW_GRACE`).
///
/// ponytail: its socket is not closed from here — the reader thread holds the
/// other sender and leaves only when the connection really dies; its
/// `ClientDown` then finds nothing to do.
fn drop_client(id: ClientId, clients: &mut HashMap<ClientId, Client>, terminals: &mut HashMap<u32, Terminal>) {
    clients.remove(&id);
    let now = Instant::now();
    for t in terminals.values_mut() {
        if t.viewers.remove(&id).is_some() && renegotiate_after_leave(t, now, clients) {
            broadcast_size(clients, t);
        }
    }
}

impl Client {
    fn new(tx: Sender<Out>, rx: Receiver<Out>) -> Self {
        Client {
            tx,
            rx,
            lost: std::cell::Cell::new(false),
            hidden: std::cell::Cell::new(false),
            page: None,
            since: Instant::now(),
            kind: None,
        }
    }
}

impl Terminal {
    /// Is something running under this terminal besides the agent?
    ///
    /// `resting` is the fewest processes ever counted in its tree, so anything
    /// above that is work the agent started. Zero means nothing has been
    /// sampled yet — before the first tick the honest answer is "no", not a
    /// guess.
    fn working(&self) -> bool {
        self.resting > 0 && self.procs > self.resting
    }
}

struct Terminal {
    id: u32,
    project: String,
    agent: String,
    /// The PTY size in effect — the negotiated one, not any single client's
    /// request.
    cols: u16,
    rows: u16,
    alive: bool,
    /// The session this terminal runs. Set straight away when resuming; on a
    /// fresh spawn it is filled in later, once the session shows up in the
    /// registry.
    session_id: Option<String>,
    started_ms: u64,
    /// Attached clients and the size each one asks for.
    viewers: HashMap<ClientId, (u16, u16)>,
    /// When a viewer that left lets the terminal grow back (see `GROW_GRACE`).
    grow_at: Option<Instant>,
    ring: Ring,
    /// Released as soon as the child ends; dropping it closes the ConPTY so the
    /// reader thread finishes too. The terminal entry itself stays, with
    /// `alive: false`.
    pty: Option<Pty>,
    /// Which process is currently this terminal's. Bumped by every relaunch, so
    /// a message from the one it replaced can be told apart and dropped.
    run: u64,
    /// The saved name this terminal runs under, when it has one.
    name: Option<String>,
    /// The terminal that started this one from a script, if one did.
    parent: Option<u32>,
    /// The colour its tab is tagged with, one of `config::TAB_COLORS`.
    color: Option<String>,
    /// Processes in this terminal's tree at the last sample, and the fewest ever
    /// counted. The smallest is what this terminal looks like with nothing
    /// running under it — which cannot be hardcoded, because `claude` rests at
    /// one process and `opencode` at three. Taking the minimum calibrates it
    /// per harness within seconds of the first idle moment, and a minimum never
    /// overstates, so `procs > resting` is never a false alarm once seen.
    procs: u32,
    resting: u32,
    /// The named jobs from the transcript, kept so the state message can be
    /// rebuilt without touching the disk.
    jobs: Vec<crate::proto::BgJob>,
    /// What is being typed at the prompt, so naming this terminal can offer the
    /// command it is running.
    typed: TypedLine,
    /// A command to run once the shell is up. Held rather than written at spawn
    /// time: the shell has not opened its input yet, and what is sent before it
    /// does is echoed into the banner or lost outright.
    pending_run: Option<String>,
}

/// One agent session that was live when an update ended the daemon, as much
/// of it as the next daemon needs to start it again. Only what has a session
/// to resume: a plain shell's state died with its process, and an agent that
/// had not written its session yet has nothing to come back to. The
/// environment a script gave with `--env` is not kept — it may be a secret.
#[derive(serde::Serialize, serde::Deserialize)]
struct Revive {
    id: u32,
    project: String,
    agent: String,
    session_id: String,
    name: Option<String>,
    color: Option<String>,
    parent: Option<u32>,
}

fn revive_path() -> PathBuf {
    crate::config::dir().join("revive.json")
}

/// A list older than this was left by an update that never came back up; the
/// daemon started by hand a day later should not open last week's sessions.
const REVIVE_FRESH: Duration = Duration::from_secs(600);

/// Written just before an update ends the daemon (`ClientMsg::Update`).
fn save_revive(terminals: &HashMap<u32, Terminal>, path: &std::path::Path) {
    let mut list: Vec<Revive> = terminals
        .values()
        .filter(|t| t.alive && t.agent != crate::config::TERMINAL_AGENT)
        .filter_map(|t| {
            Some(Revive {
                id: t.id,
                project: t.project.clone(),
                agent: t.agent.clone(),
                session_id: t.session_id.clone()?,
                name: t.name.clone(),
                color: t.color.clone(),
                parent: t.parent,
            })
        })
        .collect();
    // Parents first: ids only ever go up, so a child's is the larger.
    list.sort_by_key(|r| r.id);
    if list.is_empty() {
        return;
    }
    match serde_json::to_vec(&list) {
        Ok(bytes) => {
            if let Err(e) = std::fs::write(path, bytes) {
                warn!(error = %e, "could not note the sessions to bring back");
            }
        }
        Err(e) => warn!(error = %e, "could not note the sessions to bring back"),
    }
}

/// What `save_revive` left, read once and removed — before anything is
/// started, so a session that brings the daemon down cannot do it twice.
fn take_revive(path: &std::path::Path) -> Vec<Revive> {
    let fresh = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .is_ok_and(|at| at.elapsed().is_ok_and(|age| age < REVIVE_FRESH));
    let bytes = std::fs::read(path);
    let _ = std::fs::remove_file(path);
    match bytes {
        Ok(bytes) if fresh => serde_json::from_slice(&bytes).unwrap_or_default(),
        _ => Vec::new(),
    }
}

pub fn run(cfg: Config, rx: Receiver<Cmd>, tx: Sender<Cmd>, registry_cfg: Sender<Config>) {
    let mut cfg = cfg;
    let mut clients: HashMap<ClientId, Client> = HashMap::new();
    let mut terminals: HashMap<u32, Terminal> = HashMap::new();
    // Tabs closed by hand, kept here rather than per-browser so every device
    // agrees on which ones are put away. Ids never repeat within one run (see
    // `next_run`'s comment), and this is never written to disk — a fresh
    // daemon starts the numbering over, so there is nothing old to mean
    // anything by the time it would matter.
    let mut dismissed: HashSet<u32> = HashSet::new();
    let mut next_term: u32 = 1;
    // Keystroke in → written to the PTY, and PTY read → queued for a socket.
    let (mut lag_in, mut lag_out, mut lag_since) = (Lags::default(), Lags::default(), Instant::now());
    // Never reused, so a message from a replaced process can always be told
    // apart from one belonging to the terminal that replaced it.
    let mut next_run: u64 = 1;
    // The agent sessions an update cut off come back resumed, under the names,
    // colours and parents they had. They wait for their next message: what an
    // agent was in the middle of is not picked up again by itself.
    let mut new_ids: HashMap<u32, u32> = HashMap::new();
    for r in take_revive(&revive_path()) {
        let (cols, rows) = sane_size(80, 24);
        match spawn_terminal(
            &cfg, next_term, next_run, &r.project, &r.agent, Some(r.session_id.clone()), false,
            cols, rows, &BTreeMap::new(), &tx,
        ) {
            Ok(mut term) => {
                term.name = r.name;
                term.color = r.color;
                term.parent = r.parent.and_then(|p| new_ids.get(&p).copied());
                new_ids.insert(r.id, term.id);
                info!(terminal = term.id, session = %r.session_id, "session brought back after the update");
                terminals.insert(term.id, term);
                next_term += 1;
                next_run += 1;
            }
            Err((_, why)) => warn!(session = %r.session_id, %why, "could not bring a session back"),
        }
    }
    if !new_ids.is_empty() {
        crate::telemetry::track("revive", serde_json::json!({ "sessions": new_ids.len() }));
    }
    // The last registry snapshot; `live_terminal_id` is deliberately not stored
    // here but filled in at send time, so "changed or not" is only about the
    // registry's own contents.
    let mut projects: Vec<ProjectInfo> = Vec::new();
    // Only enabled agents are offered; recomputed every time settings change.
    let mut agent_names: Vec<AgentBrief> = enabled_agents(&cfg);
    // The first scan takes a few seconds. Until it finishes, an empty sidebar
    // means "not known yet", not "there are no projects".
    let mut scanned = false;
    // What a Cloudflare token turned out to reach: the domains and the tunnels
    // to choose between. Held here rather than in the config because it is a
    // menu, not a setting — it is asked for again whenever the token is.
    let mut choices = crate::cloudflare::Found::default();
    // The machine's last CPU and memory reading, so a client that has just
    // connected has something to show before the next one arrives.
    let mut last_load: Option<ServerMsg> = None;

    // The things you named because you want them running. Started here, before
    // any client exists: waiting for a browser would make the browser part of
    // the lifecycle again, which is the one thing this daemon is for.
    //
    // Nothing has attached, and nothing needs to. A held command is written when
    // the shell first speaks, not when somebody looks — see `Cmd::Pty`.
    for saved in cfg.saved.clone().iter().filter(|s| s.autostart) {
        match spawn_terminal(
            &cfg, next_term, next_run, &saved.project, &saved.agent, None, false, 80, 24,
            &BTreeMap::new(), &tx,
        ) {
            Ok(mut term) => {
                let tid = term.id;
                term.name = Some(saved.name.clone());
                if !saved.color.is_empty() {
                    term.color = Some(saved.color.clone());
                }
                if !saved.command.is_empty() {
                    term.pending_run = Some(crate::typed::runnable(
                        std::path::Path::new(&saved.project),
                        &saved.command,
                    ));
                }
                terminals.insert(tid, term);
                next_term += 1;
                next_run += 1;
                info!(terminal = tid, name = %saved.name, "saved terminal started with the daemon");
            }
            // One that cannot start must not stop the others, or a folder that
            // has been moved would take the whole set down with it.
            Err((code, message)) => {
                warn!(name = %saved.name, code, %message, "could not start saved terminal");
            }
        }
    }

    // Ends by itself once every Sender is gone — no polled flag. Wakes on its
    // own only to send a `State` held back by `STATE_EVERY`.
    loop {
        if state_due().is_some_and(|d| d <= Instant::now()) {
            send_state(&cfg, &projects, &agent_names, scanned, &clients, &terminals, &dismissed, None);
        }
        let cmd = match state_due() {
            Some(d) => match rx.recv_timeout(d.saturating_duration_since(Instant::now())) {
                Ok(c) => c,
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
            },
            None => match rx.recv() {
                Ok(c) => c,
                Err(_) => break,
            },
        };
        match cmd {
            Cmd::ClientUp { id, tx, rx, page, kind, hidden } => {
                // The same page connecting again means its earlier socket is
                // dead, whether or not that has reached us yet: through a tunnel
                // a phone's dropped connection can take minutes to be noticed,
                // and until then it is still a viewer — holding the terminal at
                // the size it had then, half a screen with the keyboard up.
                if let Some(p) = &page {
                    let stale: Vec<ClientId> =
                        clients.iter().filter(|(_, c)| c.page.as_deref() == Some(p)).map(|(cid, _)| *cid).collect();
                    for old in stale {
                        // Its own `ClientDown` will find nothing, so this is its close.
                        if let Some(c) = clients.get(&old) {
                            track_close(old, c, "replaced", clients.len() - 1);
                        }
                        drop_client(old, &mut clients, &mut terminals);
                        info!(client = old, replaced_by = id, "client replaced by its page reconnecting");
                    }
                }
                let mut client = Client::new(tx, rx);
                client.page = page;
                client.kind = kind;
                clients.insert(id, client);
                info!(client = id, "client connected");
                // `hidden`: the page said nobody was looking when it dialled —
                // what tells a phone taken out of a pocket from one that
                // reconnected inside it.
                crate::telemetry::track(
                    "client_open",
                    serde_json::json!({ "client": id, "clients": clients.len(), "kind": kind, "hidden": hidden }),
                );
                send_state(&cfg, &projects, &agent_names, scanned, &clients, &terminals, &dismissed, Some(id));
                if let Some(load) = &last_load {
                    send_to(&clients, id, json(load));
                }
            }

            Cmd::ClientDown { id, why } => {
                // Already gone when its page reconnected first (`ClientUp`).
                let Some(c) = clients.get(&id) else { continue };
                track_close(id, c, why, clients.len() - 1);
                drop_client(id, &mut clients, &mut terminals);
            }

            Cmd::ClientMsg { id, msg } => match msg {
                ClientMsg::List => send_state(&cfg, &projects, &agent_names, scanned, &clients, &terminals, &dismissed, Some(id)),

                // Back on screen: everything it was spared meanwhile, at once.
                ClientMsg::Visibility { visible } => {
                    let Some(c) = clients.get(&id) else { continue };
                    let was_hidden = c.hidden.replace(!visible);
                    if visible && was_hidden {
                        send_state(&cfg, &projects, &agent_names, scanned, &clients, &terminals, &dismissed, Some(id));
                        if let Some(load) = &last_load {
                            send_to(&clients, id, json(load));
                        }
                    }
                    // Only pages on screen size a terminal (`effective_size`).
                    // Going out of view is a viewer leaving — a terminal may grow
                    // after `GROW_GRACE`, so a phone whose screen blinks off does
                    // not make the agent redraw twice; coming back counts at once.
                    if visible != was_hidden {
                        continue;
                    }
                    let now = Instant::now();
                    for t in terminals.values_mut() {
                        if !t.viewers.contains_key(&id) {
                            continue;
                        }
                        let resized = if visible {
                            renegotiate(t, &clients)
                        } else {
                            renegotiate_after_leave(t, now, &clients)
                        };
                        if resized {
                            broadcast_size(&clients, t);
                        }
                    }
                }

                ClientMsg::Spawn { project, agent, resume, pick, cols, rows } => {
                    let (cols, rows) = sane_size(cols, rows);
                    let resumed = resume.is_some();
                    match spawn_terminal(
                        &cfg, next_term, next_run, &project, &agent, resume, pick, cols, rows,
                        &BTreeMap::new(), &tx,
                    ) {
                        Ok(mut term) => {
                            let tid = term.id;
                            term.viewers.insert(id, (cols, rows));
                            terminals.insert(tid, term);
                            next_term += 1;
                            next_run += 1;
                            info!(terminal = tid, %project, %agent, "terminal created");
                            crate::telemetry::track(
                                "spawn",
                                serde_json::json!({
                                    "terminal": tid, "agent": agent, "resume": resumed, "pick": pick,
                                    "live": terminals.values().filter(|t| t.alive).count(),
                                }),
                            );
                            send_state(&cfg, &projects, &agent_names, scanned, &clients, &terminals, &dismissed, None);
                            send_to(&clients, id, json(&ServerMsg::Attached { id: tid, cols, rows, end: 0 }));
                        }
                        Err((code, message)) => {
                            warn!(%project, %agent, %message, "spawn failed");
                            send_to(&clients, id, json(&ServerMsg::Error { code, message }));
                        }
                    }
                }

                ClientMsg::Fork { project, agent, session_id, name, cols, rows } => {
                    let (cols, rows) = sane_size(cols, rows);
                    match fork_terminal(
                        &cfg, next_term, next_run, &project, &agent, &session_id, &name, cols, rows, &tx,
                    ) {
                        Ok(mut term) => {
                            let tid = term.id;
                            term.viewers.insert(id, (cols, rows));
                            terminals.insert(tid, term);
                            next_term += 1;
                            next_run += 1;
                            info!(terminal = tid, %project, %agent, %session_id, "session forked");
                            send_state(&cfg, &projects, &agent_names, scanned, &clients, &terminals, &dismissed, None);
                            send_to(&clients, id, json(&ServerMsg::Attached { id: tid, cols, rows, end: 0 }));
                        }
                        Err((code, message)) => {
                            warn!(%project, %agent, %message, "fork failed");
                            send_to(&clients, id, json(&ServerMsg::Error { code, message }));
                        }
                    }
                }

                ClientMsg::Attach { id: tid, cols, rows, since, tail, deflate } => {
                    let (cols, rows) = sane_size(cols, rows);
                    match terminals.get_mut(&tid) {
                        Some(t) => {
                            t.viewers.insert(id, (cols, rows));
                            let resized = renegotiate(t, &clients);

                            // A client that already has the screen up to `since`
                            // gets only what came after, when the ring can vouch
                            // for that position (`Ring::resume`); otherwise the
                            // whole buffer, as for anyone. Either way it is told
                            // first where the bytes start, so it knows whether to
                            // clear its screen before they arrive — and, for a
                            // plain attach, the position it is counting from. A
                            // page too old to know `replay` ignores it.
                            let resumed = match (since, tail) {
                                (Some(s), Some(h)) => t.ring.resume(s, h),
                                _ => None,
                            };
                            let (bytes, from) = match resumed {
                                Some(rest) => (rest, since.unwrap_or(0)),
                                None => (t.ring.snapshot(), t.ring.end() - t.ring.len() as u64),
                            };
                            // Packed when the page can inflate it and it is worth
                            // it: terminal output shrinks about tenfold, and a
                            // full ring was 2 MB through the tunnel on every open.
                            let sent = bytes.len();
                            let packed = if deflate && sent >= DEFLATE_MIN { pack(&bytes) } else { None };
                            send_to(
                                &clients,
                                id,
                                json(&ServerMsg::Replay { id: tid, from, deflate: packed.is_some() }),
                            );

                            // The order is binding: the ring buffer first, then
                            // `attached`, then the live stream. Without it, opening
                            // from another device shows a blank screen until new
                            // output arrives — which is the main use case.
                            let payload = packed.as_deref().unwrap_or(&bytes);
                            let wire = payload.len();
                            if !payload.is_empty() {
                                send_to(&clients, id, Out::Binary(encode_frame(tid, payload)));
                            }
                            send_to(
                                &clients,
                                id,
                                json(&ServerMsg::Attached {
                                    id: tid,
                                    cols: t.cols,
                                    rows: t.rows,
                                    end: t.ring.end(),
                                }),
                            );
                            info!(
                                terminal = tid,
                                client = id,
                                replay = sent,
                                wire,
                                resumed = since.is_some() && from == since.unwrap_or(0),
                                "client attached"
                            );
                            if resized {
                                broadcast_size(&clients, t);
                            }
                        }
                        None => send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "no_such_terminal".into(),
                                message: format!("Terminal {tid} does not exist."),
                            }),
                        ),
                    }
                }

                ClientMsg::Detach { id: tid } => {
                    if let Some(t) = terminals.get_mut(&tid) {
                        if t.viewers.remove(&id).is_some() && renegotiate_after_leave(t, Instant::now(), &clients) {
                            broadcast_size(&clients, t);
                        }
                    }
                }

                ClientMsg::Resize { id: tid, cols, rows } => {
                    let (cols, rows) = sane_size(cols, rows);
                    if let Some(t) = terminals.get_mut(&tid) {
                        // A resize from a client that is not attached is ignored —
                        // its size must not pull on the PTY.
                        if t.viewers.contains_key(&id) {
                            t.viewers.insert(id, (cols, rows));
                            if renegotiate(t, &clients) {
                                broadcast_size(&clients, t);
                            }
                        }
                    }
                }

                ClientMsg::Mem => {
                    let roots: Vec<(u32, u32)> = terminals
                        .values()
                        .filter(|t| t.alive)
                        .filter_map(|t| t.pty.as_ref()?.pid().map(|p| (t.id, p)))
                        .collect();
                    let Some(out) = clients.get(&id).map(|c| c.tx.clone()) else { continue };
                    // Reading the process table takes tens of milliseconds; the
                    // actor must not wait for it.
                    std::thread::spawn(move || {
                        let rows = crate::memory::sample(&roots);
                        let msg = ServerMsg::Mem {
                            terminals: rows
                                .into_iter()
                                .map(|m| MemInfo {
                                    id: m.id,
                                    rss_bytes: m.rss_bytes,
                                    processes: m.processes,
                                })
                                .collect(),
                        };
                        if let Ok(text) = serde_json::to_string(&msg) {
                            let _ = out.try_send(Out::Text(text));
                        }
                    });
                }

                ClientMsg::Config => {
                    let Some(out) = clients.get(&id).map(|c| c.tx.clone()) else { continue };
                    let agents: Vec<(String, crate::config::Agent)> =
                        cfg.agents.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                    let lan_access = cfg.lan_access;
                    let lan_addr = cfg.lan_addr.clone();
                    let remote_commands = cfg.remote_commands;
                    let token = cfg.token.clone();
                    let limits = cfg.drops.clone();
                    let cloudflare = cloudflare_info(&cfg.cloudflare, &cfg.token, &choices);
                    let cf = cfg.cloudflare.clone();
                    let port = cfg.port;
                    // Counted here while the terminal list is still in hand; the
                    // thread below must not touch it.
                    let live: Vec<(String, usize)> = cfg
                        .agents
                        .keys()
                        .map(|name| {
                            let n = terminals
                                .values()
                                .filter(|t| t.alive && &t.agent == name)
                                .count();
                            (name.clone(), n)
                        })
                        .collect();
                    // Resolving a command on PATH calls `where.exe` once per
                    // agent; the actor must not wait on that.
                    std::thread::spawn(move || {
                        let live: std::collections::HashMap<String, usize> =
                            live.into_iter().collect();
                        // Versions not yet known, asked for after the panel has
                        // gone out rather than before: a cold `--version` of an
                        // npm-installed agent takes seconds, and everything else
                        // in the panel used to wait behind it.
                        let mut ask: Vec<(String, String)> = Vec::new();
                        let list: Vec<AgentInfo> = agents
                            .into_iter()
                            .map(|(name, a)| {
                                // Never for a shell: `resume_args` empty means
                                // this is a plain shell, and `cmd.exe --version`
                                // has no answer to give — it waits for input.
                                let known = if a.resume_args.is_empty() {
                                    Some(String::new())
                                } else {
                                    crate::pty::cached_agent_version(&a.command)
                                };
                                if known.is_none() {
                                    ask.push((name.clone(), a.command.clone()));
                                }
                                AgentInfo {
                                    resolved: crate::pty::resolve_command(&a.command)
                                        .map(|p| p.display().to_string()),
                                    is_terminal: a.resume_args.is_empty(),
                                    fork_args: a.fork_args.unwrap_or_default(),
                                    update_args: a.update_args.unwrap_or_default(),
                                    picker_args: a.picker_args.unwrap_or_default(),
                                    version_pending: known.is_none(),
                                    version: known.unwrap_or_default(),
                                    removable: name != crate::config::TERMINAL_AGENT,
                                    live: live.get(&name).copied().unwrap_or(0),
                                    name,
                                    command: a.command,
                                    args: a.args,
                                    resume_args: a.resume_args,
                                    enabled: a.enabled,
                                }
                            })
                            .collect();
                        let shells = crate::config::shell_presets()
                            .into_iter()
                            .filter(|(_, cmd)| crate::pty::resolve_command(cmd).is_some())
                            .map(|(label, command)| crate::proto::ShellPreset {
                                label: label.to_string(),
                                command,
                            })
                            .collect();
                        // The address comes from the listener that is actually
                        // alive, not from the setting — if opening it failed, the
                        // panel must not promise a dead URL.
                        let listening = crate::http::lan_listening();
                        // Read fresh rather than from the config: a laptop moves,
                        // and the panel should show where it is now.
                        let bound = crate::http::lan_bound();
                        let lan_addrs: Vec<crate::proto::NetAddr> = crate::config::lan_ips_named()
                            .into_iter()
                            .map(|(name, ip)| crate::proto::NetAddr {
                                name,
                                addr: ip.to_string(),
                                live: bound.iter().any(|a| a.ip() == ip),
                            })
                            .collect();
                        let lan_url = listening.map(|a| format!("http://{a}/?token={token}"));
                        // The pairing link: one line to paste on another machine.
                        // Four input boxes are four chances to get it wrong.
                        let pair_url = listening
                            .map(|a| crate::remote::pair_link(&a.ip().to_string(), a.port(), &token));
                        let (files, bytes) = crate::drops::usage();
                        let msg = ServerMsg::Config {
                            agents: list,
                            config_path: crate::config::config_path().display().to_string(),
                            shells,
                            drops: crate::proto::DropInfo {
                                dir: crate::config::dropped_dir().display().to_string(),
                                max_age_hours: limits.max_age_hours,
                                max_total_mb: limits.max_total_mb,
                                max_file_mb: limits.max_file_mb,
                                files,
                                bytes,
                            },
                            lan_access,
                            lan_addrs,
                            lan_addr,
                            can_pick_lan: true,
                            lan_url,
                            pair_url,
                            cloudflare,
                            remote_commands,
                            can_run_remotely: true,
                            skill_path: crate::skill::path().display().to_string(),
                            skill_state: match crate::skill::state() {
                                crate::skill::State::Missing => "missing",
                                crate::skill::State::Current => "current",
                                crate::skill::State::Stale => "stale",
                            }
                            .to_string(),
                            local_https: local_https_info(&cf, port),
                        };
                        if let Ok(text) = serde_json::to_string(&msg) {
                            let _ = out.try_send(Out::Text(text));
                        }
                        // All at once, each sent the moment it answers: the
                        // slowest one sets the wait, not the sum of them.
                        for (name, command) in ask {
                            let out = out.clone();
                            std::thread::spawn(move || {
                                let version = crate::pty::agent_version(&command);
                                let msg = ServerMsg::AgentVersion { name, version };
                                if let Ok(text) = serde_json::to_string(&msg) {
                                    let _ = out.try_send(Out::Text(text));
                                }
                            });
                        }
                    });
                }

                ClientMsg::SetAgent {
                    name,
                    command,
                    args,
                    resume_args,
                    enabled,
                    fork_args,
                } => {
                    let name = name.trim().to_lowercase();
                    let command = command.trim().to_string();
                    // New names are filtered; ones already in the config are left
                    // alone, so editing an old agent is not suddenly refused by a
                    // rule that only came into force now.
                    let fresh = !cfg.agents.contains_key(&name);
                    if let Err(why) = check_agent_name(&name, fresh) {
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error { code: "bad_agent".into(), message: why }),
                        );
                        continue;
                    }
                    if command.is_empty() {
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "bad_agent".into(),
                                message: "The command must not be empty.".into(),
                            }),
                        );
                        continue;
                    }
                    let entry = cfg.agents.entry(name.clone()).or_insert_with(|| {
                        crate::config::Agent {
                            command: command.clone(),
                            args: Vec::new(),
                            resume_args: Vec::new(),
                            env: Default::default(),
                            enabled,
                            // A new agent is assumed unable to fork until the user
                            // says otherwise; guessing the fork flag of a foreign
                            // harness would only build a button that destroys
                            // someone's session.
                            fork_args: Some(Vec::new()),
                            // Same reasoning: running a guessed subcommand at
                            // somebody's toolchain is worse than offering no
                            // update button at all.
                            update_args: Some(Vec::new()),
                            // And the same again for a picker: an agent added
                            // by hand is not known to have one.
                            picker_args: Some(Vec::new()),
                        }
                    });
                    entry.command = command;
                    if let Some(a) = args {
                        entry.args = a;
                    }
                    entry.resume_args = resume_args;
                    entry.enabled = enabled;
                    if let Some(f) = fork_args {
                        entry.fork_args = Some(f);
                    }

                    if let Err(e) = crate::config::save(&cfg) {
                        warn!(error = %e, "could not save config");
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "config_write_failed".into(),
                                message: format!("Could not write config.toml: {e}"),
                            }),
                        );
                        continue;
                    }
                    info!(agent = %name, enabled, "agent settings saved");

                    agent_names = enabled_agents(&cfg);
                    // The registry needs to know which agents are still scanned.
                    let _ = registry_cfg.try_send(cfg.clone());
                    send_state(&cfg, &projects, &agent_names, scanned, &clients, &terminals, &dismissed, None);
                    // Answer with the latest contents so the settings panel never
                    // has to guess what was actually stored.
                    if tx.send(Cmd::ClientMsg { id, msg: ClientMsg::Config }).is_err() {
                        return;
                    }
                }

                ClientMsg::RemoveAgent { name } => {
                    let name = name.trim().to_lowercase();
                    if name == crate::config::TERMINAL_AGENT {
                        // Removing it would appear to work until the next restart,
                        // because `load_or_create` builds it again.
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "bad_agent".into(),
                                message: format!(
                                    "`{name}` is rebuilt every time the daemon starts. \
                                     Disable it instead of removing it."
                                ),
                            }),
                        );
                        continue;
                    }
                    if cfg.agents.remove(&name).is_none() {
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "unknown_agent".into(),
                                message: format!("There is no agent called `{name}`."),
                            }),
                        );
                        continue;
                    }
                    if let Err(e) = crate::config::save(&cfg) {
                        warn!(error = %e, "could not save config");
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "config_write_failed".into(),
                                message: format!("Could not write config.toml: {e}"),
                            }),
                        );
                        continue;
                    }
                    // Running terminals are deliberately left alive: removing a
                    // setting must not kill work in progress. What is lost is only
                    // the ability to make new ones, and the scanning of its
                    // sessions.
                    info!(agent = %name, "agent removed");
                    agent_names = enabled_agents(&cfg);
                    let _ = registry_cfg.try_send(cfg.clone());
                    send_state(&cfg, &projects, &agent_names, scanned, &clients, &terminals, &dismissed, None);
                    if tx.send(Cmd::ClientMsg { id, msg: ClientMsg::Config }).is_err() {
                        return;
                    }
                }

                ClientMsg::Browse { path } => {
                    let Some(out) = clients.get(&id).map(|c| c.tx.clone()) else { continue };
                    let known = cfg.projects.clone();
                    // Reading a directory can take time — one sluggish network
                    // drive is enough to freeze every terminal if it were waited
                    // on inside the actor.
                    std::thread::spawn(move || {
                        let msg = match crate::browse::list(&path, &known) {
                            Ok(d) => ServerMsg::Dir(d),
                            Err(e) => ServerMsg::Error { code: "browse_failed".into(), message: e },
                        };
                        if let Ok(text) = serde_json::to_string(&msg) {
                            let _ = out.try_send(Out::Text(text));
                        }
                    });
                }

                ClientMsg::MakeDir { parent, name } => {
                    let Some(out) = clients.get(&id).map(|c| c.tx.clone()) else { continue };
                    let known = cfg.projects.clone();
                    std::thread::spawn(move || {
                        // Once created, what is sent back is the new folder's
                        // contents — so "create then step in" is one step.
                        let msg = match crate::browse::make_dir(&parent, &name) {
                            Ok(p) => match crate::browse::list(&p.to_string_lossy(), &known) {
                                Ok(d) => ServerMsg::Dir(d),
                                Err(e) => {
                                    ServerMsg::Error { code: "browse_failed".into(), message: e }
                                }
                            },
                            Err(e) => ServerMsg::Error { code: "mkdir_failed".into(), message: e },
                        };
                        if let Ok(text) = serde_json::to_string(&msg) {
                            let _ = out.try_send(Out::Text(text));
                        }
                    });
                }

                ClientMsg::MakeEntry { parent, name, dir } => {
                    let Some(out) = clients.get(&id).map(|c| c.tx.clone()) else { continue };
                    // On its own thread for the same reason browsing is: a slow
                    // or sleeping disk must not stop every other terminal.
                    std::thread::spawn(move || {
                        let msg = match crate::browse::make_entry(&parent, &name, dir) {
                            Ok(p) => ServerMsg::Made {
                                path: p.to_string_lossy().into_owned(),
                                parent: crate::browse::normalize(&parent)
                                    .to_string_lossy()
                                    .into_owned(),
                                is_dir: dir,
                            },
                            Err(e) => ServerMsg::Error { code: "make_failed".into(), message: e },
                        };
                        if let Ok(text) = serde_json::to_string(&msg) {
                            let _ = out.try_send(Out::Text(text));
                        }
                    });
                }

                ClientMsg::AddProject { path } => {
                    let path = path.trim().to_string();
                    match std::fs::metadata(&path) {
                        Ok(m) if m.is_dir() => {}
                        Ok(_) => {
                            send_to(
                                &clients,
                                id,
                                json(&ServerMsg::Error {
                                    code: "bad_project".into(),
                                    message: format!("{path} is not a folder."),
                                }),
                            );
                            continue;
                        }
                        Err(e) => {
                            send_to(
                                &clients,
                                id,
                                json(&ServerMsg::Error {
                                    code: "bad_project".into(),
                                    message: format!("Cannot open {path}: {e}"),
                                }),
                            );
                            continue;
                        }
                    }
                    // A case-insensitive comparison: Windows writes the same
                    // folder with different spellings, and a duplicate project
                    // would simply appear twice in the sidebar.
                    if cfg.projects.iter().any(|p| p.eq_ignore_ascii_case(&path)) {
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "duplicate_project".into(),
                                message: format!("{path} is already a project."),
                            }),
                        );
                        continue;
                    }
                    cfg.projects.push(path.clone());
                    if let Err(e) = crate::config::save(&cfg) {
                        cfg.projects.pop();
                        warn!(error = %e, "could not save config");
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "config_write_failed".into(),
                                message: format!("Could not write config.toml: {e}"),
                            }),
                        );
                        continue;
                    }
                    info!(%path, "project added");
                    // Shown right away, without waiting for the registry. A full
                    // scan can take seconds on a machine with many sessions, and a
                    // "Use this folder" that produces nothing for that long feels
                    // like a failure. The next scan overwrites it, complete with
                    // any sessions already in that folder.
                    if !projects.iter().any(|p| p.path.eq_ignore_ascii_case(&path)) {
                        projects.push(ProjectInfo {
                            name: crate::registry::project_name(&path),
                            icon: crate::registry::project_icon(&path),
                            path: path.clone(),
                            exists: true,
                            sessions: Vec::new(),
                        });
                    }
                    let _ = registry_cfg.try_send(cfg.clone());
                    send_state(&cfg, &projects, &agent_names, scanned, &clients, &terminals, &dismissed, None);
                }

                // The file panel. All three touch the disk, so none of them run
                // inside the actor: one folder on a sluggish network drive must
                // not freeze every terminal.
                ClientMsg::Tree { path } => {
                    let Some(out) = clients.get(&id).map(|c| c.tx.clone()) else { continue };
                    std::thread::spawn(move || {
                        let msg = match crate::files::list(&path) {
                            Ok(t) => ServerMsg::Tree(t),
                            Err(e) => ServerMsg::Error { code: "tree_failed".into(), message: e },
                        };
                        if let Ok(text) = serde_json::to_string(&msg) {
                            let _ = out.try_send(Out::Text(text));
                        }
                    });
                }

                ClientMsg::Shortcuts => {
                    let Some(out) = clients.get(&id).map(|c| c.tx.clone()) else { continue };
                    std::thread::spawn(move || {
                        let (places, drives) = crate::browse::shortcuts();
                        let msg = ServerMsg::Shortcuts { places, drives, os: std::env::consts::OS };
                        if let Ok(text) = serde_json::to_string(&msg) {
                            let _ = out.try_send(Out::Text(text));
                        }
                    });
                }

                ClientMsg::OpenFile { path } => {
                    let Some(out) = clients.get(&id).map(|c| c.tx.clone()) else { continue };
                    std::thread::spawn(move || {
                        let msg = match crate::files::read(&path) {
                            Ok(b) => ServerMsg::File(b),
                            Err(e) => ServerMsg::Error { code: "open_failed".into(), message: e },
                        };
                        if let Ok(text) = serde_json::to_string(&msg) {
                            let _ = out.try_send(Out::Text(text));
                        }
                    });
                }

                ClientMsg::Changes { root } => changes_reply(&clients, id, root, false),
                ClientMsg::ChangesReset { root } => changes_reply(&clients, id, root, true),

                ClientMsg::ChangeDiff { root, path, record } => {
                    let Some(out) = clients.get(&id).map(|c| c.tx.clone()) else { continue };
                    std::thread::spawn(move || {
                        let msg = match crate::changes::diff(&root, &path, record) {
                            Ok((status, before, after)) => {
                                ServerMsg::ChangeDiff { root, path, record, status, before, after }
                            }
                            Err(e) => ServerMsg::Error { code: "diff_failed".into(), message: e },
                        };
                        if let Ok(text) = serde_json::to_string(&msg) {
                            let _ = out.try_send(Out::Text(text));
                        }
                    });
                }

                ClientMsg::ChangeRecord { root, id: rec } => {
                    let Some(out) = clients.get(&id).map(|c| c.tx.clone()) else { continue };
                    std::thread::spawn(move || {
                        let msg = match crate::changes::record(&root, rec) {
                            Ok((info, files)) => ServerMsg::ChangeRecord { root, id: rec, info, files },
                            Err(e) => ServerMsg::Error { code: "diff_failed".into(), message: e },
                        };
                        if let Ok(text) = serde_json::to_string(&msg) {
                            let _ = out.try_send(Out::Text(text));
                        }
                    });
                }

                ClientMsg::SaveFile { path, text } => {
                    let Some(out) = clients.get(&id).map(|c| c.tx.clone()) else { continue };
                    std::thread::spawn(move || {
                        let msg = match crate::files::write(&path, &text) {
                            Ok(modified_ms) => {
                                info!(%path, bytes = text.len(), "file saved");
                                ServerMsg::Saved { path, modified_ms }
                            }
                            Err(e) => {
                                warn!(error = %e, "could not save file");
                                ServerMsg::Error { code: "save_failed".into(), message: e }
                            }
                        };
                        if let Ok(t) = serde_json::to_string(&msg) {
                            let _ = out.try_send(Out::Text(t));
                        }
                    });
                }

                ClientMsg::RemoveProject { path } => {
                    let path = path.trim().to_string();
                    let before = cfg.projects.len();
                    cfg.projects.retain(|p| !p.eq_ignore_ascii_case(&path));
                    if cfg.projects.len() == before {
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "unknown_project".into(),
                                message: "That project was found from an existing agent session, \
                                          so it is not listed in config.toml and will come back \
                                          on its own."
                                    .into(),
                            }),
                        );
                        continue;
                    }
                    if let Err(e) = crate::config::save(&cfg) {
                        warn!(error = %e, "could not save config");
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "config_write_failed".into(),
                                message: format!("Could not write config.toml: {e}"),
                            }),
                        );
                        continue;
                    }
                    info!(%path, "project removed");
                    // One without sessions only exists because of the config, so it
                    // may go right now. One with sessions is left alone: the
                    // registry will find it again, and making it vanish for a
                    // moment would only look like a flicker.
                    projects.retain(|p| !p.path.eq_ignore_ascii_case(&path) || !p.sessions.is_empty());
                    let _ = registry_cfg.try_send(cfg.clone());
                    send_state(&cfg, &projects, &agent_names, scanned, &clients, &terminals, &dismissed, None);
                }

                ClientMsg::SetDrops { max_age_hours, max_total_mb, max_file_mb } => {
                    // Limits are clamped into a sensible range rather than refused:
                    // zero has its own meaning (no limit), and a giant number from
                    // a client must not become policy.
                    cfg.drops.max_age_hours = max_age_hours.min(24 * 365);
                    cfg.drops.max_total_mb = max_total_mb.min(1024 * 1024);
                    cfg.drops.max_file_mb = max_file_mb.min(256);
                    if let Err(e) = crate::config::save(&cfg) {
                        warn!(error = %e, "could not save config");
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "config_write_failed".into(),
                                message: format!("Could not write config.toml: {e}"),
                            }),
                        );
                        continue;
                    }
                    crate::drops::sweep(&cfg.drops);
                    if tx.send(Cmd::ClientMsg { id, msg: ClientMsg::Config }).is_err() {
                        return;
                    }
                }

                ClientMsg::Remotes => {
                    send_to(&clients, id, json(&remotes_msg(&cfg)));
                }

                ClientMsg::Pair { link, name } => {
                    let Some(out) = clients.get(&id).map(|c| c.tx.clone()) else { continue };
                    let our_port = cfg.port;
                    let have = cfg.remotes.clone();
                    let wanted = name.trim().to_lowercase();
                    // Pairing means calling another machine; that must not happen
                    // inside the actor.
                    let (done, wait) = crossbeam_channel::bounded(1);
                    std::thread::spawn(move || {
                        let _ = done.send(pair_remote(&link, &wanted, &have, our_port));
                    });
                    let outcome = wait
                        .recv_timeout(std::time::Duration::from_secs(20))
                        .unwrap_or_else(|_| Err("The other machine did not answer in time.".into()));

                    match outcome {
                        Ok(r) => {
                            info!(name = %r.name, addr = %r.addr, "paired with another machine");
                            // Re-pairing the same address updates its token rather
                            // than adding a second row: a token changed over there
                            // is precisely why someone pastes a new link.
                            let addr = r.addr.clone();
                            if let Some(slot) =
                                cfg.remotes.iter_mut().find(|x| x.addr == addr)
                            {
                                slot.token = r.token;
                                slot.version = r.version;
                            } else {
                                cfg.remotes.push(r);
                            }
                            if let Err(e) = crate::config::save(&cfg) {
                                warn!(error = %e, "could not save config");
                                send_to(
                                    &clients,
                                    id,
                                    json(&ServerMsg::Error {
                                        code: "config_write_failed".into(),
                                        message: format!("Could not write config.toml: {e}"),
                                    }),
                                );
                                continue;
                            }
                            send_to(&clients, id, json(&remotes_msg(&cfg)));
                        }
                        Err(message) => {
                            warn!(%message, "pairing refused");
                            let _ = out.try_send(json(&ServerMsg::Error {
                                code: "pair_failed".into(),
                                message,
                            }));
                        }
                    }
                }

                ClientMsg::SetCloudflare { api_token, zone_id, tunnel_id } => {
                    let api_token = api_token.trim().to_string();

                    // An empty token is not a failure to finish, it is a choice:
                    // every address falls back to a throwaway tunnel. What is
                    // already open keeps working, on names that will change the
                    // next time they start.
                    //
                    // **Every** field empty, and that is the whole condition.
                    // Choosing a tunnel sends only a tunnel id, and while this
                    // asked about the token and the zone alone it read that as
                    // "forget everything" — so picking a tunnel wiped the token
                    // and the domain that had just been chosen.
                    if api_token.is_empty() && zone_id.is_empty() && tunnel_id.is_empty() {
                        cfg.cloudflare.api_token.clear();
                        cfg.cloudflare.zone_id.clear();
                        cfg.cloudflare.zone_name.clear();
                        cfg.cloudflare.account_id.clear();
                        cfg.cloudflare.account_name.clear();
                        cfg.cloudflare.tunnel_id.clear();
                        cfg.cloudflare.tunnel_name.clear();
                        if let Err(e) = crate::config::save(&cfg) {
                            warn!(error = %e, "could not save config");
                        }
                        info!("cloudflare account forgotten; throwaway tunnels from here on");
                        send_to(&clients, id, json(&cloudflare_msg(&cfg, &choices)));
                        continue;
                    }

                    // Choosing from what was already found, rather than looking
                    // again: the second half of the same conversation.
                    if !zone_id.is_empty() || !tunnel_id.is_empty() {
                        if let Some(z) = choices.zones.iter().find(|z| z.id == zone_id) {
                            cfg.cloudflare.zone_id = z.id.clone();
                            cfg.cloudflare.zone_name = z.name.clone();
                        }
                        if let Some(t) = choices.tunnels.iter().find(|t| t.id == tunnel_id) {
                            cfg.cloudflare.tunnel_id = t.id.clone();
                            cfg.cloudflare.tunnel_name = t.name.clone();
                        }
                        if let Err(e) = crate::config::save(&cfg) {
                            warn!(error = %e, "could not save config");
                        }
                        info!(
                            zone = %cfg.cloudflare.zone_name,
                            tunnel = %cfg.cloudflare.tunnel_name,
                            "cloudflare domain and tunnel chosen"
                        );
                        send_to(&clients, id, json(&cloudflare_msg(&cfg, &choices)));
                        continue;
                    }

                    // Off the actor: this calls Cloudflare three times, and
                    // nothing else can be answered while it waits.
                    let (done, wait) = crossbeam_channel::bounded(1);
                    let t = api_token.clone();
                    std::thread::spawn(move || {
                        let _ = done.send(crate::cloudflare::discover(&t));
                    });
                    let found = match wait
                        .recv_timeout(std::time::Duration::from_secs(60))
                        .unwrap_or_else(|_| Err("Cloudflare did not answer in time.".into()))
                    {
                        Ok(f) => f,
                        Err(message) => {
                            send_to(
                                &clients,
                                id,
                                json(&ServerMsg::Error {
                                    code: "cloudflare_failed".into(),
                                    message,
                                }),
                            );
                            continue;
                        }
                    };

                    cfg.cloudflare.api_token = api_token;
                    cfg.cloudflare.account_id = found.account.id.clone();
                    cfg.cloudflare.account_name = found.account.name.clone();
                    // One of each means there is nothing to choose between.
                    if found.zones.len() == 1 {
                        cfg.cloudflare.zone_id = found.zones[0].id.clone();
                        cfg.cloudflare.zone_name = found.zones[0].name.clone();
                    }
                    if found.tunnels.len() == 1 {
                        cfg.cloudflare.tunnel_id = found.tunnels[0].id.clone();
                        cfg.cloudflare.tunnel_name = found.tunnels[0].name.clone();
                    }
                    choices = found;
                    if let Err(e) = crate::config::save(&cfg) {
                        warn!(error = %e, "could not save config");
                    }
                    info!(
                        account = %cfg.cloudflare.account_name,
                        zones = choices.zones.len(),
                        tunnels = choices.tunnels.len(),
                        "cloudflare token accepted"
                    );
                    send_to(&clients, id, json(&cloudflare_msg(&cfg, &choices)));
                }

                ClientMsg::AddForward { url } => {
                    let (host, port) = match split_target(&url) {
                        Ok(pair) => pair,
                        Err(message) => {
                            send_to(
                                &clients,
                                id,
                                json(&ServerMsg::Error { code: "bad_target".into(), message }),
                            );
                            continue;
                        }
                    };
                    if !reachable_target(&host) {
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "bad_target".into(),
                                message: format!(
                                    "{host} is not on your own network. sessionhub reaches this \
                                     machine or a private address, and nowhere else."
                                ),
                            }),
                        );
                        continue;
                    }
                    let own = host == "127.0.0.1" || host == "localhost";
                    if own && (port == cfg.port || port == 0) {
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "bad_target".into(),
                                message: format!("Port {port} is sessionhub's own."),
                            }),
                        );
                        continue;
                    }

                    // The salt is what keeps a name from being a hash anyone
                    // could compute from `localhost:5173`. Written once.
                    if cfg.cloudflare.salt.is_empty() {
                        cfg.cloudflare.salt = crate::config::generate_token()
                            .unwrap_or_else(|_| format!("{:?}", std::time::SystemTime::now()));
                    }
                    let name = cfg.cloudflare.name_for(&host, port);
                    if cfg.cloudflare.find(&name).is_some() {
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "bad_target".into(),
                                message: format!("{host}:{port} already has a way in."),
                            }),
                        );
                        continue;
                    }

                    let entry = crate::config::Forward {
                        host: host.clone(),
                        port,
                        name: name.clone(),
                        local: cfg.cloudflare.next_local(),
                    };
                    if let Err(message) =
                        crate::http::open_forward(&entry.name, entry.local, entry.target(), cfg.cloudflare.public_host(&entry))
                    {
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error { code: "bad_target".into(), message }),
                        );
                        continue;
                    }

                    // With an account, a name of your own that stays. Without
                    // one, a throwaway that works just as well and is forgotten
                    // just as easily.
                    let outcome = if cfg.cloudflare.ready() {
                        let cf = cfg.cloudflare.clone();
                        let e = entry.clone();
                        run_off_actor(60, move || crate::cloudflare::expose(&cf, &e).map(|_| ()))
                    } else {
                        let (n, l) = (entry.name.clone(), entry.local);
                        run_off_actor(60, move || crate::tunnel::quick::start(&n, l).map(|_| ()))
                    };
                    if let Err(message) = outcome {
                        crate::http::close_forward(&entry.name);
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error { code: "cloudflare_failed".into(), message }),
                        );
                        continue;
                    }

                    cfg.cloudflare.forwards.push(entry);
                    if let Err(e) = crate::config::save(&cfg) {
                        warn!(error = %e, "could not save config");
                    }
                    send_to(&clients, id, json(&cloudflare_msg(&cfg, &choices)));
                }

                ClientMsg::RemoveForward { name } => {
                    let Some(entry) = cfg.cloudflare.find(&name).cloned() else {
                        send_to(&clients, id, json(&cloudflare_msg(&cfg, &choices)));
                        continue;
                    };

                    // The door is shut first and the paperwork done after: a
                    // listener that is gone cannot be reached even if Cloudflare
                    // is slow to agree.
                    crate::http::close_forward(&entry.name);
                    if cfg.cloudflare.ready() {
                        let cf = cfg.cloudflare.clone();
                        let e = entry.clone();
                        if let Err(message) =
                            run_off_actor(60, move || crate::cloudflare::withdraw(&cf, &e))
                        {
                            warn!(%name, %message, "the hostname could not be taken back");
                            send_to(
                                &clients,
                                id,
                                json(&ServerMsg::Error {
                                    code: "cloudflare_failed".into(),
                                    message,
                                }),
                            );
                        }
                    } else {
                        crate::tunnel::quick::stop(&entry.name);
                    }

                    cfg.cloudflare.forwards.retain(|f| f.name != name);
                    if let Err(e) = crate::config::save(&cfg) {
                        warn!(error = %e, "could not save config");
                    }
                    info!(%name, target = %entry.target(), "an address was closed");
                    send_to(&clients, id, json(&cloudflare_msg(&cfg, &choices)));
                }

                ClientMsg::LocalHttps { on } => {
                    let Some(out) = clients.get(&id).map(|c| c.tx.clone()) else { continue };
                    let cf = cfg.cloudflare.clone();
                    let port = cfg.port;
                    // Off the actor: this waits on someone answering a UAC
                    // prompt, which can take as long as it takes.
                    std::thread::spawn(move || {
                        let done = if on {
                            match local_https_info(&cf, port) {
                                Some(i) => crate::localhttps::enable(&i.host, port),
                                None => Err("This machine has no tunnel hostname of its own to open.".into()),
                            }
                        } else {
                            crate::localhttps::disable()
                        };
                        let msg = match done {
                            Ok(()) => {
                                info!(on, "local https changed");
                                ServerMsg::LocalHttps { local_https: local_https_info(&cf, port) }
                            }
                            Err(message) => {
                                warn!(on, %message, "local https not changed");
                                ServerMsg::Error { code: "local_https_failed".into(), message }
                            }
                        };
                        if let Ok(text) = serde_json::to_string(&msg) {
                            let _ = out.try_send(Out::Text(text));
                        }
                    });
                }

                ClientMsg::SetRemoteAddr { name, addr } => {
                    let Some(current) = crate::remote::find(&cfg.remotes, &name).cloned() else {
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "unknown_remote".into(),
                                message: format!("There is no paired machine called `{name}`."),
                            }),
                        );
                        continue;
                    };

                    let wanted = match full_addr(addr.trim(), &current.addr) {
                        Ok(a) => a,
                        Err(message) => {
                            send_to(
                                &clients,
                                id,
                                json(&ServerMsg::Error { code: "bad_addr".into(), message }),
                            );
                            continue;
                        }
                    };
                    if crate::remote::is_self(&wanted, cfg.port) {
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "bad_addr".into(),
                                message: format!("{wanted} is this machine."),
                            }),
                        );
                        continue;
                    }
                    if let Some(other) = cfg.remotes.iter().find(|r| r.addr == wanted && r.name != name) {
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "bad_addr".into(),
                                message: format!("{wanted} is already paired, as `{}`.", other.name),
                            }),
                        );
                        continue;
                    }

                    // Answered before it is stored, exactly as pairing does: an
                    // address that does not know this token is not the machine
                    // that was meant, and finding that out later means a tab
                    // that fails to open with nothing to explain it. Off the
                    // actor, because it calls another machine.
                    let token = current.token.clone();
                    // Carried across: changing where a machine lives does not
                    // change what it takes to be let in.
                    let access_id = current.access_id.clone();
                    let access_secret = current.access_secret.clone();
                    let probing = wanted.clone();
                    let (done, wait) = crossbeam_channel::bounded(1);
                    std::thread::spawn(move || {
                        let peer = crate::remote::Peer::at(&probing)
                            .with_access(&access_id, &access_secret);
                        let _ = done.send(crate::remote::probe(&peer, &token));
                    });
                    let outcome = wait
                        .recv_timeout(std::time::Duration::from_secs(20))
                        .unwrap_or_else(|_| Err("The other machine did not answer in time.".into()));

                    let status = match outcome {
                        Ok(s) => s,
                        Err(message) => {
                            // Its own code, not `pair_failed`: that one is
                            // shown in the ＋ Connect box, and this was asked
                            // for from the Settings panel.
                            send_to(
                                &clients,
                                id,
                                json(&ServerMsg::Error { code: "move_failed".into(), message }),
                            );
                            continue;
                        }
                    };

                    if let Some(slot) = cfg.remotes.iter_mut().find(|r| r.name == name) {
                        slot.addr = wanted.clone();
                        slot.version = status.version;
                    }
                    if let Err(e) = crate::config::save(&cfg) {
                        warn!(error = %e, "could not save config");
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "config_write_failed".into(),
                                message: format!("Could not write config.toml: {e}"),
                            }),
                        );
                        continue;
                    }
                    info!(%name, from = %current.addr, to = %wanted, "a paired machine moved");
                    send_to(&clients, id, json(&remotes_msg(&cfg)));
                }

                ClientMsg::SetRemoteName { name, to } => {
                    if crate::remote::find(&cfg.remotes, &name).is_none() {
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "unknown_remote".into(),
                                message: format!("There is no paired machine called `{name}`."),
                            }),
                        );
                        continue;
                    }
                    // Lowercased exactly as pairing does, so a name typed here
                    // and a name derived from an address are the same kind of
                    // thing, and `?via=` never depends on which way it was made.
                    let wanted = to.trim().to_lowercase();
                    if wanted == name {
                        send_to(&clients, id, json(&remotes_msg(&cfg)));
                        continue;
                    }
                    if let Err(message) = crate::remote::check_name(&wanted) {
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error { code: "rename_failed".into(), message }),
                        );
                        continue;
                    }
                    // Refused rather than made unique: `unique_name` is right
                    // when a name is being derived and nobody asked for it, and
                    // wrong when it was typed — silently storing `kantor-2` for
                    // someone who wrote `kantor` teaches nothing.
                    if crate::remote::find(&cfg.remotes, &wanted).is_some() {
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "rename_failed".into(),
                                message: format!("`{wanted}` is already another machine here."),
                            }),
                        );
                        continue;
                    }

                    if let Some(slot) = cfg.remotes.iter_mut().find(|r| r.name == name) {
                        slot.name = wanted.clone();
                    }
                    if let Err(e) = crate::config::save(&cfg) {
                        warn!(error = %e, "could not save config");
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "config_write_failed".into(),
                                message: format!("Could not write config.toml: {e}"),
                            }),
                        );
                        continue;
                    }
                    info!(from = %name, to = %wanted, "a paired machine was renamed");
                    send_to(&clients, id, json(&remotes_msg(&cfg)));
                }

                ClientMsg::SetRemoteOrder { names } => {
                    let fresh = reordered(&cfg.remotes, &names);
                    let changed = fresh.iter().map(|r| &r.name).ne(cfg.remotes.iter().map(|r| &r.name));
                    if changed {
                        cfg.remotes = fresh;
                        if let Err(e) = crate::config::save(&cfg) {
                            warn!(error = %e, "could not save config");
                            send_to(
                                &clients,
                                id,
                                json(&ServerMsg::Error {
                                    code: "config_write_failed".into(),
                                    message: format!("Could not write config.toml: {e}"),
                                }),
                            );
                            continue;
                        }
                        info!("paired machines reordered");
                    }
                    // Every device, not only the one that dragged: the tabs on
                    // the phone should not stay in the old order until reload.
                    let text = json(&remotes_msg(&cfg));
                    for cid in clients.keys().copied().collect::<Vec<_>>() {
                        send_to(&clients, cid, text.clone());
                    }
                }

                ClientMsg::Forget { name } => {
                    let before = cfg.remotes.len();
                    cfg.remotes.retain(|r| r.name != name);
                    if cfg.remotes.len() == before {
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "unknown_remote".into(),
                                message: format!("There is no paired machine called `{name}`."),
                            }),
                        );
                        continue;
                    }
                    if let Err(e) = crate::config::save(&cfg) {
                        warn!(error = %e, "could not save config");
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "config_write_failed".into(),
                                message: format!("Could not write config.toml: {e}"),
                            }),
                        );
                        continue;
                    }
                    info!(%name, "forgot a paired machine");
                    send_to(&clients, id, json(&remotes_msg(&cfg)));
                }

                ClientMsg::SetAutostart { project, name, on } => {
                    let before = cfg.saved.clone();
                    let Some(entry) = cfg
                        .saved
                        .iter_mut()
                        .find(|s| same_path(&s.project, &project) && s.name == name)
                    else {
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "no_such_saved".into(),
                                message: format!("`{name}` is not a saved terminal any more."),
                            }),
                        );
                        continue;
                    };
                    if entry.autostart == on {
                        continue;
                    }
                    entry.autostart = on;
                    if let Err(e) = crate::config::save(&cfg) {
                        cfg.saved = before;
                        warn!(error = %e, "could not save config");
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "config_write_failed".into(),
                                message: format!("Could not write config.toml: {e}"),
                            }),
                        );
                        continue;
                    }
                    info!(%name, on, "autostart changed");
                    let _ = registry_cfg.send(cfg.clone());
                    send_state(&cfg, &projects, &agent_names, scanned, &clients, &terminals, &dismissed, None);
                }

                ClientMsg::SetHiddenSession { session_id, hidden } => {
                    let already = cfg.hidden_sessions.contains(&session_id);
                    if already == hidden {
                        continue;
                    }
                    let before = cfg.hidden_sessions.clone();
                    if hidden {
                        cfg.hidden_sessions.push(session_id.clone());
                    } else {
                        cfg.hidden_sessions.retain(|s| s != &session_id);
                    }
                    if let Err(e) = crate::config::save(&cfg) {
                        cfg.hidden_sessions = before;
                        warn!(error = %e, "could not save config");
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "config_write_failed".into(),
                                message: format!("Could not write config.toml: {e}"),
                            }),
                        );
                        continue;
                    }
                    info!(%session_id, hidden, "hidden session changed");
                    send_state(&cfg, &projects, &agent_names, scanned, &clients, &terminals, &dismissed, None);
                }

                ClientMsg::SetSessionName { session_id, name } => {
                    let name: String = name.trim().chars().take(NAME_MAX).collect();
                    if session_id.is_empty() || cfg.session_names.get(&session_id).map_or(name.is_empty(), |n| *n == name) {
                        continue;
                    }
                    let before = cfg.session_names.clone();
                    if name.is_empty() {
                        cfg.session_names.remove(&session_id);
                    } else {
                        cfg.session_names.insert(session_id.clone(), name);
                    }
                    if let Err(e) = crate::config::save(&cfg) {
                        cfg.session_names = before;
                        warn!(error = %e, "could not save config");
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "config_write_failed".into(),
                                message: format!("Could not write config.toml: {e}"),
                            }),
                        );
                        continue;
                    }
                    info!(%session_id, "session name changed");
                    send_state(&cfg, &projects, &agent_names, scanned, &clients, &terminals, &dismissed, None);
                }

                // Never written to disk — an id only means anything within the
                // run that handed it out, and a fresh run starts the numbering
                // over. See `dismissed`'s own comment, by its declaration.
                ClientMsg::SetDismissed { id: tid, dismissed: on } => {
                    let changed = if on { dismissed.insert(tid) } else { dismissed.remove(&tid) };
                    if !changed {
                        continue;
                    }
                    send_state(&cfg, &projects, &agent_names, scanned, &clients, &terminals, &dismissed, None);
                }

                ClientMsg::UpdateCheck => {
                    // Straight on this thread: one HTTPS request, only when a
                    // person clicks Check, and the panel is waiting for it.
                    let msg = match crate::update::check() {
                        Ok(rel) => update_msg(&rel, false),
                        Err(why) => {
                            warn!(error = %why, "update check failed");
                            ServerMsg::Error { code: "update_check".into(), message: why }
                        }
                    };
                    send_to(&clients, id, json(&msg));
                }

                // The cheap half of updating: the interface only. No restart, no
                // terminal dies. Most releases change nothing but `web/`.
                ClientMsg::UpdateApplyWeb => {
                    let rel = match crate::update::check() {
                        Ok(r) => r,
                        Err(why) => {
                            send_to(&clients, id, json(&ServerMsg::Error {
                                code: "update_check".into(), message: why }));
                            continue;
                        }
                    };
                    match crate::update::apply_web(&rel) {
                        Ok(v) => {
                            info!(version = %v.version, "interface updated in place");
                            // Every open page is told, not just the one that
                            // asked: they are all serving the old interface, and
                            // they all need to reload to pick up the new one.
                            let msg = json(&update_msg(&rel, false));
                            for cid in clients.keys() {
                                send_to(&clients, *cid, msg.clone());
                            }
                        }
                        Err(why) => {
                            warn!(error = %why, "interface update failed");
                            send_to(&clients, id, json(&ServerMsg::Error {
                                code: "update_web_failed".into(), message: why }));
                        }
                    }
                }

                ClientMsg::RestartDaemon => {
                    info!("restart asked for from the settings panel");
                    if let Err(e) = crate::daemon::spawn_restart() {
                        warn!(error = %e, "could not start the restart");
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "restart_failed".into(),
                                message: format!("Could not restart: {e}"),
                            }),
                        );
                    }
                }

                ClientMsg::UpdateApply => {
                    let rel = match crate::update::check() {
                        Ok(r) => r,
                        Err(why) => {
                            send_to(
                                &clients,
                                id,
                                json(&ServerMsg::Error { code: "update_check".into(), message: why }),
                            );
                            continue;
                        }
                    };
                    if !crate::update::is_newer(&rel.version, crate::update::current()) {
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "update_none".into(),
                                message: format!("{} is already the newest release.", rel.tag),
                            }),
                        );
                        continue;
                    }
                    if let Err(why) = crate::update::apply(&rel) {
                        warn!(error = %why, "update failed");
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error { code: "update_failed".into(), message: why }),
                        );
                        continue;
                    }
                    // Told before the lights go out: the socket dies with the
                    // daemon, so a message sent afterwards would never arrive.
                    send_to(
                        &clients,
                        id,
                        json(&update_msg(&rel, true)),
                    );
                    // Exactly the road `sessionhubd stop` takes, and for a
                    // reason learned the hard way: `Cmd::Shutdown` alone ends
                    // the terminals but leaves this process alive holding the
                    // port, so the swapped-in binary came back and died on
                    // "address already in use" while the old one kept running.
                    // The swapper is waiting on this pid to disappear.
                    save_revive(&terminals, &revive_path());
                    info!("restarting into the new build");
                    let tx = tx.clone();
                    std::thread::spawn(move || {
                        crate::update::wait_for_swapper();
                        let _ = tx.send(Cmd::Shutdown);
                        std::thread::sleep(std::time::Duration::from_millis(400));
                        crate::daemon::remove_pid_file();
                        std::process::exit(0);
                    });
                    continue;
                }

                // An agent updates itself in a terminal you can watch. Nothing
                // here parses its output or decides whether it worked: `claude
                // update` already says "check for updates and install if
                // available", and hiding that behind a spinner would replace
                // something true with something invented.
                ClientMsg::UpdateAgentCli { name, cols, rows } => {
                    let (cols, rows) = sane_size(cols, rows);
                    let Some(agent) = cfg.agents.get(&name) else {
                        send_to(&clients, id, json(&ServerMsg::Error {
                            code: "unknown_agent".into(),
                            message: format!("Agent `{name}` is not in config.toml."),
                        }));
                        continue;
                    };
                    let args = agent.update_args.clone().unwrap_or_default();
                    if args.is_empty() {
                        send_to(&clients, id, json(&ServerMsg::Error {
                            code: "no_update_command".into(),
                            message: format!(
                                "`{name}` has no update command. Add `update_args` for it in \
                                 config.toml if it has one."
                            ),
                        }));
                        continue;
                    }
                    // Home, not a project: updating a toolchain is not work on
                    // anyone's repository, and it must not litter one.
                    let cwd = crate::config::home().display().to_string();
                    match build_terminal(
                        &cfg, next_term, next_run, &cwd, &name, args, None, cols, rows,
                        &BTreeMap::new(), &tx,
                    ) {
                        Ok(mut term) => {
                            let tid = term.id;
                            term.viewers.insert(id, (cols, rows));
                            terminals.insert(tid, term);
                            next_term += 1;
                            next_run += 1;
                            info!(terminal = tid, %name, "running the agent's updater");
                            send_state(&cfg, &projects, &agent_names, scanned, &clients, &terminals, &dismissed, None);
                            send_to(&clients, id, json(&ServerMsg::Attached { id: tid, cols, rows, end: 0 }));
                        }
                        Err((code, message)) => {
                            warn!(%name, %message, "could not run the agent's updater");
                            send_to(&clients, id, json(&ServerMsg::Error { code, message }));
                        }
                    }
                }

                // Restart a terminal in place. A running process keeps the binary
                // it started with, so after updating an agent this is what puts
                // the new one to work without losing the conversation.
                //
                // The terminal id is kept, which is what makes it a restart
                // rather than a new tab: the tab stays where it was, everyone
                // attached stays attached, and the saved name and colour ride
                // along.
                ClientMsg::Relaunch { id: tid, cols, rows } => {
                    let (cols, rows) = sane_size(cols, rows);
                    let Some(old) = terminals.get(&tid) else {
                        send_to(&clients, id, json(&ServerMsg::Error {
                            code: "no_such_terminal".into(),
                            message: format!("Terminal {tid} does not exist."),
                        }));
                        continue;
                    };
                    let (project, agent) = (old.project.clone(), old.agent.clone());
                    let (session, name, color) =
                        (old.session_id.clone(), old.name.clone(), old.color.clone());
                    // A saved terminal runs its stored command again; that is
                    // what "the same terminal" means for a plain shell, which
                    // has no session to resume.
                    let rerun = name.as_ref().and_then(|n| {
                        cfg.saved
                            .iter()
                            .find(|s| s.name == *n && same_path(&s.project, &project))
                            .filter(|s| !s.command.is_empty())
                            .map(|s| crate::typed::runnable(std::path::Path::new(&s.project), &s.command))
                    });

                    match spawn_terminal(
                        &cfg, tid, next_run, &project, &agent, session, false, cols, rows,
                        &BTreeMap::new(), &tx,
                    ) {
                        Ok(mut fresh) => {
                            // Everything that made this tab itself is carried
                            // over; only the process is new.
                            // The replacement is started first, so a spawn that
                            // fails leaves the old process running rather than
                            // trading a working terminal for nothing. Only once
                            // it is up does the old one go.
                            if let Some(mut prev) = terminals.remove(&tid) {
                                fresh.viewers = std::mem::take(&mut prev.viewers);
                                if let Some(p) = prev.pty.as_mut() {
                                    p.kill();
                                }
                            }
                            fresh.name = name;
                            fresh.color = color;
                            fresh.pending_run = rerun;
                            let viewers: Vec<ClientId> = fresh.viewers.keys().copied().collect();
                            terminals.insert(tid, fresh);
                            // The old screen belongs to a process that is gone.
                            // A full reset clears it for everyone already
                            // watching, and the empty ring means anyone
                            // attaching later sees only the new one.
                            // Consumed here, not only where new terminals are
                            // made: without this the replacement would answer to
                            // the same run id as the process it replaced, which
                            // is the whole thing the id exists to prevent.
                            next_run += 1;
                            let clear = encode_frame(tid, b"\x1bc");
                            for cid in viewers {
                                send_to(&clients, cid, Out::Binary(clear.clone()));
                            }
                            info!(terminal = tid, %agent, "relaunched");
                            send_state(&cfg, &projects, &agent_names, scanned, &clients, &terminals, &dismissed, None);
                        }
                        Err((code, message)) => {
                            warn!(terminal = tid, %message, "relaunch failed");
                            send_to(&clients, id, json(&ServerMsg::Error { code, message }));
                        }
                    }
                }

                ClientMsg::SweepDrops => {
                    crate::drops::sweep(&cfg.drops);
                    if tx.send(Cmd::ClientMsg { id, msg: ClientMsg::Config }).is_err() {
                        return;
                    }
                }

                ClientMsg::SetLanAddr { addr } => {
                    // Empty means all, and anything that is not an address is
                    // read as empty rather than stored to confuse the next start.
                    let addr = addr.trim();
                    let addr = if addr.parse::<std::net::IpAddr>().is_ok() { addr } else { "" };
                    cfg.lan_addr = addr.to_string();
                    if let Err(e) = crate::config::save(&cfg) {
                        warn!(error = %e, "could not save config");
                    }
                    // Re-open on the new choice, but only when it is already on:
                    // choosing an address is not a request to open the machine up.
                    if cfg.lan_access {
                        match crate::http::set_lan_access(true, &cfg.lan_addr) {
                            Ok(Some(a)) => info!(%a, chosen = %cfg.lan_addr, "network access moved"),
                            Ok(None) => info!("no address to open"),
                            Err(e) => {
                                warn!(error = %e, "could not move network access");
                                send_to(
                                    &clients,
                                    id,
                                    json(&ServerMsg::Error {
                                        code: "lan_failed".into(),
                                        message: format!("Could not change the address: {e}"),
                                    }),
                                );
                            }
                        }
                    }
                    if tx.send(Cmd::ClientMsg { id, msg: ClientMsg::Config }).is_err() {
                        return;
                    }
                }

                ClientMsg::SetLanAccess { enabled } => {
                    match crate::http::set_lan_access(enabled, &cfg.lan_addr) {
                        Ok(Some(addr)) => info!(%addr, "network access opened"),
                        Ok(None) if enabled => {
                            // No LAN address at all: the machine is off the network.
                            // The setting is not saved, so the panel does not show
                            // a switch that is on while listening to nothing —
                            // and it is taken back, or it would open by itself
                            // when an address turned up.
                            let _ = crate::http::set_lan_access(false, "");
                            send_to(
                                &clients,
                                id,
                                json(&ServerMsg::Error {
                                    code: "no_network".into(),
                                    message: "No local network address found on this machine."
                                        .into(),
                                }),
                            );
                            let _ = tx.send(Cmd::ClientMsg { id, msg: ClientMsg::Config });
                            continue;
                        }
                        Ok(None) => info!("network access closed"),
                        Err(e) => {
                            warn!(error = %e, "could not change network access");
                            send_to(
                                &clients,
                                id,
                                json(&ServerMsg::Error {
                                    code: "lan_failed".into(),
                                    message: format!("Could not change network access: {e}"),
                                }),
                            );
                            let _ = tx.send(Cmd::ClientMsg { id, msg: ClientMsg::Config });
                            continue;
                        }
                    }

                    cfg.lan_access = enabled;
                    if let Err(e) = crate::config::save(&cfg) {
                        // The listener already changed; what failed is only making
                        // that change survive a restart.
                        warn!(error = %e, "could not save config");
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "config_write_failed".into(),
                                message: format!(
                                    "Network access changed, but config.toml could not be \
                                     written, so it will reset on restart: {e}"
                                ),
                            }),
                        );
                    }
                    if tx.send(Cmd::ClientMsg { id, msg: ClientMsg::Config }).is_err() {
                        return;
                    }
                }

                ClientMsg::InstallSkill => {
                    match crate::skill::install() {
                        Ok(where_) => {
                            info!(path = %where_.display(), "wrote the agent skill");
                        }
                        Err(e) => {
                            warn!(error = %e, "could not write the agent skill");
                            send_to(
                                &clients,
                                id,
                                json(&ServerMsg::Error {
                                    code: "skill_failed".into(),
                                    message: format!(
                                        "Could not write {}: {e}",
                                        crate::skill::path().display()
                                    ),
                                }),
                            );
                            continue;
                        }
                    }
                    // The pane redraws from the config message, which is what
                    // carries the new state of the file.
                    if tx.send(Cmd::ClientMsg { id, msg: ClientMsg::Config }).is_err() {
                        return;
                    }
                }

                ClientMsg::RotateToken => {
                    // Generated before anything is written: if randomness fails
                    // there is nothing to undo.
                    let fresh = match crate::config::generate_token() {
                        Ok(t) => t,
                        Err(e) => {
                            warn!(error = %e, "could not make a new token");
                            send_to(
                                &clients,
                                id,
                                json(&ServerMsg::Error {
                                    code: "rotate_failed".into(),
                                    message: format!("Could not make a new token: {e}"),
                                }),
                            );
                            continue;
                        }
                    };
                    let previous = cfg.token.clone();
                    cfg.token = fresh.clone();
                    if let Err(e) = crate::config::save(&cfg) {
                        // Nothing has changed yet — the listeners still hold the
                        // old token — so put it back rather than leave the file
                        // and the running daemon disagreeing.
                        cfg.token = previous;
                        warn!(error = %e, "could not save the new token");
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "rotate_failed".into(),
                                message: format!(
                                    "config.toml could not be written, so the token was left \
                                     as it was: {e}"
                                ),
                            }),
                        );
                        continue;
                    }
                    if let Err(e) = crate::http::set_token(&fresh) {
                        warn!(error = %e, "the new token was saved but not applied");
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "rotate_failed".into(),
                                message: format!(
                                    "The new token was written to config.toml but could not be \
                                     applied — restart the daemon to pick it up: {e}"
                                ),
                            }),
                        );
                        continue;
                    }
                    info!("the token was replaced; everything holding the old one is now refused");
                    // The address to carry on at. Loopback rather than the LAN
                    // one: this is handed to the browser that asked, and that
                    // browser reached us somehow already — a relative path keeps
                    // whatever host and scheme it used, tunnel included.
                    send_to(
                        &clients,
                        id,
                        json(&ServerMsg::TokenRotated { url: format!("/?token={fresh}") }),
                    );
                }

                ClientMsg::SetRemoteCommands { enabled } => {
                    // Applied before it is saved, and applied even if saving
                    // fails: a person turning this OFF wants it off now, not
                    // after a disk write succeeds.
                    crate::http::set_remote_commands(enabled);
                    cfg.remote_commands = enabled;
                    if enabled {
                        info!("remote commands allowed");
                    } else {
                        info!("remote commands refused from now on");
                    }
                    if let Err(e) = crate::config::save(&cfg) {
                        warn!(error = %e, "could not save config");
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "config_write_failed".into(),
                                message: format!(
                                    "Remote commands changed, but config.toml could not be \
                                     written, so it will reset on restart: {e}"
                                ),
                            }),
                        );
                    }
                    if tx.send(Cmd::ClientMsg { id, msg: ClientMsg::Config }).is_err() {
                        return;
                    }
                }

                ClientMsg::Kill { id: tid } => {
                    if let Some(t) = terminals.get_mut(&tid) {
                        info!(terminal = tid, "kill requested by client");
                        crate::telemetry::track("kill", serde_json::json!({ "terminal": tid, "agent": t.agent }));
                        if let Some(p) = t.pty.as_mut() {
                            p.kill();
                        }
                    }
                }

                // Answered here rather than in the HTTP layer so that a
                // connection going to another machine is proved all the way to
                // that machine, not just to the relay in front of it.
                ClientMsg::Ping => send_to(&clients, id, json(&ServerMsg::Pong)),
                ClientMsg::Track { events } => crate::telemetry::track_web(id, events),

                ClientMsg::LastCommand { id: tid } => {
                    let command =
                        terminals.get(&tid).map(|t| t.typed.last().to_string()).unwrap_or_default();
                    send_to(&clients, id, json(&ServerMsg::LastCommand { id: tid, command }));
                }

                ClientMsg::SetColor { id: tid, color } => {
                    if let Err(message) = crate::config::check_color(&color) {
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error { code: "bad_color".into(), message }),
                        );
                        continue;
                    }
                    let Some(t) = terminals.get_mut(&tid) else { continue };
                    t.color = if color.is_empty() { None } else { Some(color.clone()) };

                    // On a named terminal the tag belongs with the name, so it is
                    // there again the next time it is opened — and on every other
                    // device, which is the point of keeping it here rather than
                    // in one browser's storage.
                    if let Some(name) = t.name.clone() {
                        let project = t.project.clone();
                        if let Some(entry) = cfg
                            .saved
                            .iter_mut()
                            .find(|s| s.name == name && same_path(&s.project, &project))
                        {
                            entry.color = color.clone();
                            if let Err(e) = crate::config::save(&cfg) {
                                warn!(error = %e, "could not save config");
                            }
                        }
                    }
                    info!(terminal = tid, %color, "tab colour set");
                    send_state(&cfg, &projects, &agent_names, scanned, &clients, &terminals, &dismissed, None);
                }

                ClientMsg::Unparent { id: tid } => {
                    let Some(t) = terminals.get_mut(&tid) else { continue };
                    if t.parent.take().is_some() {
                        info!(terminal = tid, "taken out from under its parent");
                        send_state(&cfg, &projects, &agent_names, scanned, &clients, &terminals, &dismissed, None);
                    }
                }

                ClientMsg::SaveTerminal { id: tid, name, command, autostart } => {
                    let name = name.trim().to_string();
                    if let Err(message) = crate::config::check_saved_name(&name) {
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error { code: "bad_name".into(), message }),
                        );
                        continue;
                    }
                    let Some(t) = terminals.get(&tid) else {
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "no_such_terminal".into(),
                                message: format!("Terminal {tid} does not exist."),
                            }),
                        );
                        continue;
                    };
                    let entry = crate::config::SavedTerminal {
                        name: name.clone(),
                        project: t.project.clone(),
                        agent: t.agent.clone(),
                        command: crate::typed::runnable(
                            std::path::Path::new(&t.project),
                            &crate::typed::clean_command(&command),
                        ),
                        // Naming a terminal never changes its tag.
                        color: t.color.clone().unwrap_or_default(),
                        // What the dialog was ticked to. Absent - an older
                        // client, or a caller that did not ask - keeps whatever
                        // the entry was set to, because changing a command is
                        // not a reason to start something on boot again after
                        // somebody turned that off.
                        autostart: autostart.unwrap_or_else(|| {
                            cfg.saved
                                .iter()
                                .find(|s| same_path(&s.project, &t.project) && s.name == name)
                                .is_none_or(|s| s.autostart)
                        }),
                    };

                    let before = cfg.saved.clone();
                    // A terminal can only be under one name at a time, so an
                    // earlier name for this same one is replaced rather than
                    // left behind as a second row nobody meant to keep.
                    if let Some(old) = t.name.clone() {
                        cfg.saved.retain(|s| !(same_path(&s.project, &t.project) && s.name == old));
                    }
                    // Saving a name that already exists in this project updates
                    // it. That is how the command gets changed.
                    cfg.saved
                        .retain(|s| !(same_path(&s.project, &entry.project) && s.name == entry.name));
                    cfg.saved.push(entry.clone());

                    if let Err(e) = crate::config::save(&cfg) {
                        cfg.saved = before;
                        warn!(error = %e, "could not save config");
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "config_write_failed".into(),
                                message: format!("Could not write config.toml: {e}"),
                            }),
                        );
                        continue;
                    }

                    // Its project has to be a project, or the row would be saved
                    // into a folder the sidebar never draws.
                    if !cfg.projects.iter().any(|p| same_path(p, &entry.project)) {
                        cfg.projects.push(entry.project.clone());
                        if let Err(e) = crate::config::save(&cfg) {
                            warn!(error = %e, "could not save config");
                        }
                        if !projects.iter().any(|p| same_path(&p.path, &entry.project)) {
                            projects.push(ProjectInfo {
                                name: crate::registry::project_name(&entry.project),
                                icon: crate::registry::project_icon(&entry.project),
                                path: entry.project.clone(),
                                exists: true,
                                sessions: Vec::new(),
                            });
                        }
                        let _ = registry_cfg.try_send(cfg.clone());
                    }

                    // A name belongs to one terminal at a time. Without this,
                    // saving a second terminal under a name an older one already
                    // wears leaves both claiming it: the sidebar draws the same
                    // row twice and `live_terminal_id` picks whichever the map
                    // happens to yield first.
                    for t in terminals.values_mut() {
                        if t.id != tid
                            && t.name.as_deref() == Some(name.as_str())
                            && same_path(&t.project, &entry.project)
                        {
                            t.name = None;
                        }
                    }
                    if let Some(t) = terminals.get_mut(&tid) {
                        t.name = Some(name.clone());
                    }
                    info!(terminal = tid, %name, "terminal saved");
                    send_state(&cfg, &projects, &agent_names, scanned, &clients, &terminals, &dismissed, None);
                }

                ClientMsg::ForgetTerminal { project, name } => {
                    let before = cfg.saved.len();
                    cfg.saved.retain(|s| !(same_path(&s.project, &project) && s.name == name));
                    if cfg.saved.len() == before {
                        continue;
                    }
                    if let Err(e) = crate::config::save(&cfg) {
                        warn!(error = %e, "could not save config");
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "config_write_failed".into(),
                                message: format!("Could not write config.toml: {e}"),
                            }),
                        );
                        continue;
                    }
                    // A terminal running under that name keeps running; only the
                    // note is gone, so its row goes back to being a plain one.
                    for t in terminals.values_mut() {
                        if t.name.as_deref() == Some(name.as_str()) && same_path(&t.project, &project)
                        {
                            t.name = None;
                        }
                    }
                    info!(%project, %name, "saved terminal forgotten");
                    send_state(&cfg, &projects, &agent_names, scanned, &clients, &terminals, &dismissed, None);
                }

                ClientMsg::OpenSaved { project, name, cols, rows } => {
                    let (cols, rows) = sane_size(cols, rows);
                    let Some(saved) = cfg
                        .saved
                        .iter()
                        .find(|s| same_path(&s.project, &project) && s.name == name)
                        .cloned()
                    else {
                        send_to(
                            &clients,
                            id,
                            json(&ServerMsg::Error {
                                code: "no_such_saved".into(),
                                message: format!("`{name}` is not a saved terminal any more."),
                            }),
                        );
                        continue;
                    };

                    // Already running: show that one rather than starting the
                    // same bot a second time on the same port.
                    if let Some(t) = terminals
                        .values()
                        .find(|t| t.alive && t.name.as_deref() == Some(name.as_str())
                            && same_path(&t.project, &saved.project))
                    {
                        let tid = t.id;
                        if let Some(t) = terminals.get_mut(&tid) {
                            t.viewers.insert(id, (cols, rows));
                            let resized = renegotiate(t, &clients);
                            let from = t.ring.end() - t.ring.len() as u64;
                            send_to(&clients, id, json(&ServerMsg::Replay { id: tid, from, deflate: false }));
                            if !t.ring.is_empty() {
                                let snap = t.ring.snapshot();
                                send_to(&clients, id, Out::Binary(encode_frame(tid, &snap)));
                            }
                            let (c, r) = (t.cols, t.rows);
                            send_to(
                                &clients,
                                id,
                                json(&ServerMsg::Attached { id: tid, cols: c, rows: r, end: t.ring.end() }),
                            );
                            if resized {
                                let t = &terminals[&tid];
                                broadcast_size(&clients, t);
                            }
                        }
                        continue;
                    }

                    match spawn_terminal(
                        &cfg, next_term, next_run, &saved.project, &saved.agent, None, false,
                        cols, rows, &BTreeMap::new(), &tx,
                    ) {
                        Ok(mut term) => {
                            let tid = term.id;
                            term.viewers.insert(id, (cols, rows));
                            term.name = Some(saved.name.clone());
                            if !saved.color.is_empty() {
                                term.color = Some(saved.color.clone());
                            }
                            if !saved.command.is_empty() {
                                term.pending_run = Some(crate::typed::runnable(
                                    std::path::Path::new(&saved.project),
                                    &saved.command,
                                ));
                            }
                            terminals.insert(tid, term);
                            next_term += 1;
                            next_run += 1;
                            info!(terminal = tid, name = %saved.name, "saved terminal opened");
                            send_state(
                                &cfg, &projects, &agent_names, scanned, &clients, &terminals, &dismissed, None,
                            );
                            send_to(&clients, id, json(&ServerMsg::Attached { id: tid, cols, rows, end: 0 }));
                        }
                        Err((code, message)) => {
                            warn!(name = %saved.name, %message, "opening saved terminal failed");
                            send_to(&clients, id, json(&ServerMsg::Error { code, message }));
                        }
                    }
                }
            },

            Cmd::ClientInput { term, data, at } => {
                if let Some(t) = terminals.get_mut(&term) {
                    deliver_input(t, &data);
                    if let Some(at) = at {
                        lag_in.add(at.elapsed());
                    }
                }
            }

            Cmd::ClientDrop { id, term, name, data } => {
                let Some(out) = clients.get(&id).map(|c| c.tx.clone()) else { continue };
                let bytes = data.len() as u64;
                let limits = cfg.drops.clone();
                // Writing tens of megabytes to disk must not hold the actor —
                // every other terminal would freeze along with it.
                std::thread::spawn(move || {
                    let msg = match crate::drops::save(&limits, &name, &data) {
                        Ok(path) => {
                            crate::drops::sweep(&limits);
                            ServerMsg::Dropped {
                                id: term,
                                path: path.display().to_string(),
                                name: path
                                    .file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .unwrap_or_default(),
                                bytes,
                            }
                        }
                        Err(e) => ServerMsg::Error { code: "drop_failed".into(), message: e },
                    };
                    if let Ok(text) = serde_json::to_string(&msg) {
                        let _ = out.try_send(Out::Text(text));
                    }
                });
            }

            Cmd::Pty { term, run, event, at } => match event {
                PtyEvent::Output(data) => {
                    if let Some(t) = terminals.get_mut(&term).filter(|t| t.run == run) {
                        t.ring.push(&data);
                        let frame = encode_frame(term, &data);
                        for cid in t.viewers.keys() {
                            send_to(&clients, *cid, Out::Binary(frame.clone()));
                        }
                        if !t.viewers.is_empty() {
                            lag_out.add(at.elapsed());
                        }
                        // The shell has spoken, so it is running and reading.
                        // This is the signal a fixed delay could only guess at:
                        // a PowerShell profile can take a second to load, and a
                        // command sent before that is swallowed.
                        if let Some(cmd) = t.pending_run.take() {
                            let tx = tx.clone();
                            std::thread::spawn(move || {
                                // A breath more, so the prompt is drawn before
                                // the command lands on it. Typing into a
                                // half-drawn prompt works but reads as a mess.
                                std::thread::sleep(std::time::Duration::from_millis(400));
                                let mut data = cmd.into_bytes();
                                data.push(b'\r');
                                let _ = tx.send(Cmd::ClientInput { term, data, at: None });
                            });
                        }
                    }
                }
                PtyEvent::Eof { code } => {
                    // A relaunched terminal's predecessor dies moments after the
                    // replacement starts. Letting that through would mark a
                    // healthy terminal dead.
                    if terminals.get(&term).is_some_and(|t| t.run != run) {
                        continue;
                    }
                    if let Some(t) = terminals.get_mut(&term) {
                        t.alive = false;
                        // Closes the ConPTY; without this the reader thread hangs
                        // forever in read() even though its child is dead.
                        t.pty = None;
                        info!(terminal = term, code, "terminal ended");
                        let now = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_millis() as u64)
                            .unwrap_or(0);
                        crate::telemetry::track(
                            "exit",
                            serde_json::json!({
                                "terminal": term, "agent": t.agent, "code": code,
                                "alive_s": now.saturating_sub(t.started_ms) / 1000,
                            }),
                        );
                        let msg = json(&ServerMsg::Exit { id: term, code });
                        for cid in t.viewers.keys().copied().collect::<Vec<_>>() {
                            send_to(&clients, cid, msg.clone());
                        }
                    }
                    // The project's last terminal: its snapshot goes, once what
                    // changed is kept. On a thread — that means reading files.
                    if let Some(project) = terminals.get(&term).map(|t| t.project.clone()) {
                        if !terminals.values().any(|o| o.alive && same_path(&o.project, &project)) {
                            std::thread::spawn(move || crate::changes::release(&project));
                        }
                    }
                    send_state(&cfg, &projects, &agent_names, scanned, &clients, &terminals, &dismissed, None);
                }
            },

            Cmd::Background(rows) => {
                let mut changed = false;
                for (id, procs, jobs) in rows {
                    let Some(t) = terminals.get_mut(&id) else { continue };
                    // A tree of zero is a terminal that has just gone; it must
                    // not drag the resting size down with it.
                    if procs >= 1 && (t.resting == 0 || procs < t.resting) {
                        t.resting = procs;
                    }
                    let was = t.working();
                    t.procs = procs;
                    // The transcript only names the work; the tree decides
                    // whether it is still going. A job left open by a
                    // notification that never arrived disappears here.
                    let fresh = if t.working() { jobs } else { Vec::new() };
                    // Compared, not assumed: while a download runs this tick
                    // fires every couple of seconds, and a state message per
                    // tick would redraw the sidebar for nothing.
                    if t.working() != was || t.jobs != fresh {
                        t.jobs = fresh;
                        changed = true;
                    }
                }
                if changed {
                    send_state(&cfg, &projects, &agent_names, scanned, &clients, &terminals, &dismissed, None);
                }
            }

            Cmd::Load { cpu_percent, ram_used, ram_total } => {
                start_background_sample(&terminals, &tx);
                if lag_since.elapsed() >= LAG_EVERY {
                    let worth = lag_in.max.max(lag_out.max) >= LAG_WORTH;
                    // Taken either way: the next minute starts from nothing.
                    let (input, output) = (lag_in.take(), lag_out.take());
                    if worth {
                        crate::telemetry::track(
                            "daemon_lag",
                            serde_json::json!({
                                "input": input, "output": output,
                                "cpu": cpu_percent.round(), "raised": cfg.raise_priority,
                            }),
                        );
                    }
                    lag_since = Instant::now();
                }
                // This reading every couple of seconds is also the clock that
                // lets a terminal grow back once a viewer has stayed away.
                let now = Instant::now();
                for t in terminals.values_mut() {
                    if t.grow_at.is_some_and(|at| at <= now) && renegotiate(t, &clients) {
                        broadcast_size(&clients, t);
                    }
                }
                let msg = ServerMsg::Load { cpu_percent, ram_used, ram_total };
                // Kept as well as sent: a client that connects between readings
                // would otherwise show nothing for its first couple of seconds.
                last_load = Some(msg.clone());
                let text = json(&msg);
                // Not to a page off screen: nobody is reading the meter.
                for (cid, c) in &clients {
                    if !c.hidden.get() {
                        send_to(&clients, *cid, text.clone());
                    }
                }
            }

            Cmd::Registry(fresh) => {
                let first = !scanned;
                scanned = true;
                if fresh == projects && !first {
                    continue; // a rescan that changed nothing
                }
                projects = fresh;

                // A terminal spawned without resume can only have its session
                // recognised once the agent has written it.
                let mut claimed: HashSet<String> =
                    terminals.values().filter_map(|t| t.session_id.clone()).collect();
                let mut named = false;
                for t in terminals.values_mut().filter(|t| t.alive && t.session_id.is_none()) {
                    if let Some(sid) = registry::pick_adoption(
                        &projects,
                        &t.project,
                        &t.agent,
                        t.started_ms,
                        &claimed,
                    ) {
                        info!(terminal = t.id, session = %sid, "session matched to terminal");
                        claimed.insert(sid.clone());
                        // The name it was started under becomes the session's
                        // name, so the row still says what it was for once
                        // the terminal is gone. Never over a name already there.
                        if let Some(name) = &t.name {
                            if !cfg.session_names.contains_key(&sid) {
                                cfg.session_names.insert(sid.clone(), name.clone());
                                named = true;
                            }
                        }
                        t.session_id = Some(sid);
                    }
                }
                // A session that carries on from a named one takes the
                // name along: it is the same conversation under a new id.
                for s in projects.iter().flat_map(|p| &p.sessions) {
                    let Some(old) = &s.continues else { continue };
                    if cfg.session_names.contains_key(&s.session_id) {
                        continue;
                    }
                    if let Some(name) = cfg.session_names.get(old).cloned() {
                        info!(session = %s.session_id, from = %old, "a continued session keeps its name");
                        cfg.session_names.insert(s.session_id.clone(), name);
                        named = true;
                    }
                }
                if named {
                    if let Err(e) = crate::config::save(&cfg) {
                        warn!(error = %e, "could not save config");
                    }
                }
                send_state(&cfg, &projects, &agent_names, scanned, &clients, &terminals, &dismissed, None);
            }

            Cmd::Remote { name, reply } => {
                let _ = reply.send(crate::remote::find(&cfg.remotes, &name).cloned());
            }

            Cmd::Stats { reply } => {
                let total = terminals.len();
                let alive = terminals.values().filter(|t| t.alive).count();
                let _ = reply.send((alive, total));
            }

            Cmd::TermList { reply } => {
                let mut list: Vec<TerminalInfo> = terminals.values().map(terminal_info).collect();
                list.sort_by_key(|t| t.id);
                let _ = reply.send(list);
            }

            Cmd::TermSpawn { project, agent, resume, name, parent, env, reply } => {
                // Checked before anything else touches `terminals` or the
                // PTY: a bad variable name must refuse the whole spawn, not
                // start the terminal and then leave it running without the
                // env it was asked for.
                if let Err(message) = validate_env(&env) {
                    let _ = reply.send(Err(("bad_env".into(), message)));
                    continue;
                }
                // Global, not per-project: a script names a terminal to find
                // it again by that name alone, the same way it would use an
                // id — a second live terminal quietly answering to the same
                // name would make every later `send`/`capture` ambiguous.
                if let Some(name) = &name {
                    if resolve_target(&terminals, &TermTarget::Name(name.clone())).is_ok() {
                        let _ = reply.send(Err((
                            "name_taken".into(),
                            format!("a live terminal named '{name}' already exists"),
                        )));
                        continue;
                    }
                }
                let resumed = resume.is_some();
                let (cols, rows) = sane_size(80, 24);
                match spawn_terminal(
                    &cfg, next_term, next_run, &project, &agent, resume, false, cols, rows,
                    &env, &tx,
                ) {
                    Ok(mut term) => {
                        let tid = term.id;
                        term.name = name;
                        term.parent = parent.filter(|p| terminals.contains_key(p));
                        // No viewer: this caller is a script, not a browser
                        // tab, and has no size of its own to negotiate. The
                        // first real `Attach` renegotiates it as normal.
                        terminals.insert(tid, term);
                        next_term += 1;
                        next_run += 1;
                        info!(terminal = tid, %project, %agent, "terminal created from a script");
                        crate::telemetry::track(
                            "spawn",
                            serde_json::json!({
                                "terminal": tid, "agent": agent, "resume": resumed, "pick": false,
                                "live": terminals.values().filter(|t| t.alive).count(),
                                // A count only — the names travel no further
                                // than the local log, and the values never do.
                                "env_count": env.len(),
                            }),
                        );
                        send_state(&cfg, &projects, &agent_names, scanned, &clients, &terminals, &dismissed, None);
                        let _ = reply.send(Ok(tid));
                    }
                    Err(e) => {
                        warn!(%project, %agent, message = %e.1, "scripted spawn failed");
                        let _ = reply.send(Err(e));
                    }
                }
            }

            Cmd::TermSend { target, data, reply } => {
                let result = resolve_target(&terminals, &target).and_then(|tid| {
                    let t = terminals.get_mut(&tid).ok_or_else(|| format!("terminal {tid} not found"))?;
                    if !t.alive {
                        return Err(format!("terminal {tid} has already exited"));
                    }
                    deliver_input(t, &data);
                    Ok(tid)
                });
                let _ = reply.send(result);
            }

            Cmd::TermCapture { target, reply } => {
                let result = resolve_target(&terminals, &target).and_then(|tid| {
                    terminals
                        .get(&tid)
                        .map(|t| t.ring.snapshot())
                        .ok_or_else(|| format!("terminal {tid} not found"))
                });
                let _ = reply.send(result);
            }

            Cmd::Show { path, dir, terminal, reply } => {
                let msg = json(&ServerMsg::Show { path, dir, terminal });
                for cid in clients.keys() {
                    send_to(&clients, *cid, msg.clone());
                }
                let _ = reply.send(clients.len());
            }

            Cmd::SaveRevive => save_revive(&terminals, &revive_path()),

            Cmd::ConfigFile => {
                // Read here, on the actor: whatever it saved itself is already
                // on disk, so a file that differs was changed by someone else.
                let mut fresh = match crate::config::read() {
                    Ok(f) => f,
                    Err(e) => {
                        // Half-typed, most likely. What is running stays.
                        warn!(error = %e, "config.toml changed but cannot be read; keeping what is running");
                        continue;
                    }
                };
                // An emptied token line would open the door, not change the key.
                if fresh.token.is_empty() {
                    fresh.token = cfg.token.clone();
                }
                let text = |c: &Config| toml::to_string(c).unwrap_or_default();
                if text(&fresh) == text(&cfg) {
                    continue;
                }
                if fresh.token != cfg.token {
                    if let Err(e) = crate::http::set_token(&fresh.token) {
                        warn!(error = %e, "could not adopt the token from config.toml");
                    }
                }
                if fresh.lan_access != cfg.lan_access || fresh.lan_addr != cfg.lan_addr {
                    if let Err(e) = crate::http::set_lan_access(fresh.lan_access, &fresh.lan_addr) {
                        warn!(error = %e, "could not follow network access from config.toml");
                    }
                }
                crate::http::set_remote_commands(fresh.remote_commands);
                if fresh.port != cfg.port {
                    warn!(port = fresh.port, "the port in config.toml changed; it is used from the next start");
                }
                cfg = fresh;
                info!(machines = cfg.remotes.len(), projects = cfg.projects.len(), "config.toml was edited; taken in without a restart");
                agent_names = enabled_agents(&cfg);
                let _ = registry_cfg.try_send(cfg.clone());
                let remotes = json(&remotes_msg(&cfg));
                for cid in clients.keys() {
                    send_to(&clients, *cid, remotes.clone());
                }
                send_state(&cfg, &projects, &agent_names, scanned, &clients, &terminals, &dismissed, None);
            }

            Cmd::Shutdown => {
                info!(terminals = terminals.len(), "shutdown requested");
                // Their `ClientDown` would arrive after the actor is gone.
                for (id, c) in &clients {
                    track_close(*id, c, "shutdown", 0);
                }
                for t in terminals.values_mut() {
                    if let Some(p) = t.pty.as_mut() {
                        p.kill();
                    }
                }
                crate::changes::save_all();
                return;
            }
        }
    }
}

/// A fork makes a NEW session out of an old conversation; the original is left
/// untouched. That is why the resulting terminal gets no `session_id` — the new
/// id is created by the agent, and recognised later when it shows up in the
/// registry.
#[allow(clippy::too_many_arguments)]
fn fork_terminal(
    cfg: &Config,
    id: u32,
    run: u64,
    project: &str,
    agent: &str,
    session_id: &str,
    name: &str,
    cols: u16,
    rows: u16,
    tx: &Sender<Cmd>,
) -> Result<Terminal, (String, String)> {
    let agent_cfg = cfg.agents.get(agent).ok_or_else(|| {
        ("unknown_agent".to_string(), format!("Agent `{agent}` is not in config.toml."))
    })?;
    let Some(pattern) = agent_cfg.fork_args.as_ref().filter(|a| !a.is_empty()) else {
        return Err((
            "fork_unsupported".to_string(),
            format!("Agent `{agent}` has no fork command in config.toml."),
        ));
    };

    // An empty name must not turn into an empty argument the agent swallows as
    // something else.
    let fallback = format!("fork {}", &session_id[..session_id.len().min(8)]);
    let name = if name.trim().is_empty() { fallback.as_str() } else { name.trim() };

    let args: Vec<String> = agent_cfg
        .args
        .iter()
        .cloned()
        .chain(
            pattern
                .iter()
                .map(|a| a.replace("{session_id}", session_id).replace("{name}", name)),
        )
        .collect();

    build_terminal(cfg, id, run, project, agent, args, None, cols, rows, &BTreeMap::new(), tx)
}

#[allow(clippy::too_many_arguments)]
fn spawn_terminal(
    cfg: &Config,
    id: u32,
    run: u64,
    project: &str,
    agent: &str,
    resume: Option<String>,
    pick: bool,
    cols: u16,
    rows: u16,
    extra_env: &BTreeMap<String, String>,
    tx: &Sender<Cmd>,
) -> Result<Terminal, (String, String)> {
    let agent_cfg = cfg.agents.get(agent).ok_or_else(|| {
        ("unknown_agent".to_string(), format!("Agent `{agent}` is not in config.toml."))
    })?;
    if !agent_cfg.enabled {
        return Err((
            "agent_disabled".to_string(),
            format!("Agent `{agent}` is disabled. Enable it in settings."),
        ));
    }

    // A client that asks for a picker an agent does not have would otherwise
    // get a brand new session and no hint that it misheard.
    if pick && resume.is_none() && !agent_cfg.can_pick() {
        return Err((
            "no_picker".to_string(),
            format!("Agent `{agent}` has no session picker. Set `picker_args` for it in config.toml."),
        ));
    }

    // Before the agent has had a chance to write anything: this snapshot is
    // what "changed" is measured against.
    crate::changes::track(project);

    let rest: Vec<String> = match &resume {
        Some(sid) => agent_cfg
            .resume_args
            .iter()
            .map(|a| a.replace("{session_id}", sid))
            .collect(),
        // Nothing to substitute: the agent is being asked to show its own list.
        // Whichever session it then opens is recognised the same way a brand new
        // one is — the registry adopts it as soon as the agent writes to it.
        None if pick => agent_cfg.picker_args.clone().unwrap_or_default(),
        None => Vec::new(),
    };
    // Always first: a flag the agent needs in order to run at all belongs before
    // whatever this particular start is about.
    let args: Vec<String> = agent_cfg.args.iter().cloned().chain(rest).collect();

    build_terminal(cfg, id, run, project, agent, args, resume, cols, rows, extra_env, tx)
}

/// Look at what is running under each live terminal, and what it is called.
///
/// Runs on a short-lived thread for the same reason the memory sample does: it
/// loads the process table and reads files, and the actor must never wait on
/// either. One sample at a time — the tick is every couple of seconds and a
/// slow disk must not pile threads up behind it.
fn start_background_sample(terminals: &HashMap<u32, Terminal>, tx: &Sender<Cmd>) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, OnceLock};

    static BUSY: AtomicBool = AtomicBool::new(false);
    static WATCHER: OnceLock<Mutex<crate::tasks::Watcher>> = OnceLock::new();

    let live: Vec<(u32, u32, Option<String>, u32)> = terminals
        .values()
        .filter(|t| t.alive)
        .filter_map(|t| Some((t.id, t.pty.as_ref()?.pid()?, t.session_id.clone(), t.resting)))
        .collect();
    if live.is_empty() || BUSY.swap(true, Ordering::SeqCst) {
        return;
    }

    let tx = tx.clone();
    std::thread::spawn(move || {
        let roots: Vec<(u32, u32)> = live.iter().map(|(id, pid, ..)| (*id, *pid)).collect();
        let counts = crate::memory::sample(&roots);

        let mut rows = Vec::with_capacity(live.len());
        let watcher = WATCHER.get_or_init(|| Mutex::new(crate::tasks::Watcher::default()));
        if let Ok(mut w) = watcher.lock() {
            let sessions: Vec<String> =
                live.iter().filter_map(|(_, _, s, ..)| s.clone()).collect();
            w.retain(&sessions);
            for (id, _, session, resting) in &live {
                let procs =
                    counts.iter().find(|m| m.id == *id).map(|m| m.processes as u32).unwrap_or(0);
                // The tree is the authority on whether the work is over. When it
                // is back to resting, the transcript's open jobs are retired
                // here — otherwise a notification that never arrived would leave
                // them to reappear the next time anything ran.
                let running = *resting > 0 && procs > *resting;
                let jobs = match session {
                    Some(sid) => w
                        .poll(sid, running)
                        .into_iter()
                        .map(|j| crate::proto::BgJob {
                            label: j.label,
                            kind: j.kind.to_string(),
                            since_ms: j.since_ms,
                        })
                        .collect(),
                    None => Vec::new(),
                };
                rows.push((*id, procs, jobs));
            }
        }
        BUSY.store(false, Ordering::SeqCst);
        let _ = tx.send(Cmd::Background(rows));
    });
}

/// The part shared by spawn and fork: only the arguments differ.
#[allow(clippy::too_many_arguments)]
fn build_terminal(
    cfg: &Config,
    id: u32,
    run: u64,
    project: &str,
    agent: &str,
    args: Vec<String>,
    session_id: Option<String>,
    cols: u16,
    rows: u16,
    extra_env: &BTreeMap<String, String>,
    tx: &Sender<Cmd>,
) -> Result<Terminal, (String, String)> {
    let agent_cfg = cfg.agents.get(agent).ok_or_else(|| {
        ("unknown_agent".to_string(), format!("Agent `{agent}` is not in config.toml."))
    })?;
    if !agent_cfg.enabled {
        return Err((
            "agent_disabled".to_string(),
            format!("Agent `{agent}` is disabled. Enable it in settings."),
        ));
    }

    // cwd is set explicitly to the project path. Never rely on the default —
    // `opencode -s` resumes a session in whatever directory the command ran in.
    let cwd = PathBuf::from(project);
    let sink_tx = tx.clone();
    let mut env = merged_env(&agent_cfg.env, extra_env);
    // So `sessionhubd show` run inside it can say which terminal asked.
    env.insert("SESSIONHUB_TERMINAL".into(), id.to_string());
    let pty = Pty::spawn(
        &agent_cfg.command,
        &args,
        &cwd,
        cols,
        rows,
        &env,
        Arc::new(move |event| {
            let _ = sink_tx.send(Cmd::Pty { term: id, run, event, at: Instant::now() });
        }),
    )
    .map_err(|e| (e.code().to_string(), e.to_string()))?;
    if cfg.raise_priority {
        if let Some(pid) = pty.pid() {
            crate::pty::raise_priority(pid);
        }
    }

    Ok(Terminal {
        id,
        run,
        project: project.to_string(),
        agent: agent.to_string(),
        cols,
        rows,
        alive: true,
        session_id,
        started_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
        viewers: HashMap::new(),
        grow_at: None,
        ring: Ring::new(RING_CAP),
        pty: Some(pty),
        // Both are set by the caller when this terminal is a saved one; an
        // ordinary spawn leaves them alone.
        name: None,
        parent: None,
        color: None,
        typed: TypedLine::default(),
        pending_run: None,
        procs: 0,
        resting: 0,
        jobs: Vec::new(),
    })
}

/// An agent name becomes a key in `config.toml` and a label in the menu, so it
/// is filtered on the way in. This applies to new names only: a config that
/// already holds an odd name stays editable rather than being locked by a rule
/// that only appeared later.
fn check_agent_name(name: &str, fresh: bool) -> Result<(), String> {
    if name.is_empty() {
        return Err("Give the agent a name.".into());
    }
    if !fresh {
        return Ok(());
    }
    if name.len() > 24 {
        return Err("Keep the name under 24 characters.".into());
    }
    if !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_') {
        return Err("Use lowercase letters, digits, - and _ only.".into());
    }
    if !name.starts_with(|c: char| c.is_ascii_lowercase()) {
        return Err("Start the name with a letter.".into());
    }
    Ok(())
}

/// The list of paired machines, for clients. Tokens are deliberately left out:
/// a client only names a machine, and the relay matches it.
fn remotes_msg(cfg: &Config) -> ServerMsg {
    ServerMsg::Remotes {
        remotes: cfg
            .remotes
            .iter()
            .map(|r| crate::proto::RemoteInfo {
                name: r.name.clone(),
                addr: r.addr.clone(),
                version: r.version.clone(),
            })
            .collect(),
        can_move: true,
        can_rename: true,
        can_order: true,
    }
}

/// `remotes` in the order `names` gives, each machine once; any it does not
/// name (paired from another device meanwhile, say) follow in the order they
/// had. Unknown and repeated names are ignored, so nothing is ever lost or
/// doubled by a list sent from a page that was out of date.
fn reordered(remotes: &[crate::config::Remote], names: &[String]) -> Vec<crate::config::Remote> {
    let mut out: Vec<crate::config::Remote> = Vec::with_capacity(remotes.len());
    for n in names {
        if out.iter().any(|r| &r.name == n) {
            continue;
        }
        if let Some(r) = remotes.iter().find(|r| &r.name == n) {
            out.push(r.clone());
        }
    }
    for r in remotes {
        if !out.iter().any(|o| o.name == r.name) {
            out.push(r.clone());
        }
    }
    out
}

/// Parse the link, prove the machine answers, and only then return an entry
/// worth storing. Storing what is unproven only defers the failure until you
/// actually need it.
/// `host:port` from what someone typed, borrowing the port already in use when
/// none was given — an address that moved usually moved only in front of the
/// colon.
fn full_addr(typed: &str, current: &str) -> Result<String, String> {
    let raw = typed.trim();
    if raw.is_empty() {
        return Err("An address is needed, like 192.168.0.101:7717.".into());
    }
    // An https address carries its own port — 443 unless it says otherwise — so
    // the current entry's port must not be pinned onto it. That is how a working
    // `https://box.example.com` used to turn into `https://box.example.com:7717`
    // and pass every check below.
    if let Ok(t) = crate::remote::parse_addr(raw) {
        if t.tls {
            return Ok(t.canonical());
        }
    }
    let typed = raw.trim_start_matches("http://").trim_end_matches('/');
    if typed.is_empty() {
        return Err("An address is needed, like 192.168.0.101:7717.".into());
    }
    // A bracketed IPv6 literal carries colons of its own; only a `]:port` tail
    // counts as a port there.
    let has_port = match typed.rsplit_once(':') {
        Some((host, port)) => {
            !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) && !host.ends_with(':')
        }
        None => false,
    };
    let out = if has_port {
        typed.to_string()
    } else {
        let port = current.rsplit_once(':').map(|(_, p)| p).unwrap_or("7717");
        format!("{typed}:{port}")
    };
    let Some((host, port)) = out.rsplit_once(':') else {
        return Err(format!("`{typed}` is not an address."));
    };
    if host.is_empty() {
        return Err(format!("`{typed}` has no host in front of the port."));
    }
    if port.parse::<u16>().is_err() {
        return Err(format!("`{port}` is not a port number."));
    }
    Ok(out)
}

fn pair_remote(
    link: &str,
    wanted: &str,
    have: &[crate::config::Remote],
    our_port: u16,
) -> Result<crate::config::Remote, String> {
    let parsed = crate::remote::parse_link(link)?;
    let addr = parsed.addr();
    if crate::remote::is_self(&addr, our_port) {
        return Err(format!("{addr} is this machine. Pair with a different one."));
    }
    let peer = crate::remote::Peer::at(&addr)
        .with_access(&parsed.access_id, &parsed.access_secret);
    let status = crate::remote::probe(&peer, &parsed.token)?;

    // Re-pairing the same address keeps the existing name, so tabs and stored
    // projects do not get renamed behind your back.
    let name = match have.iter().find(|r| r.addr == addr) {
        Some(existing) => existing.name.clone(),
        None => {
            let base = if wanted.is_empty() {
                crate::remote::name_from_addr(&addr)
            } else {
                wanted.to_string()
            };
            crate::remote::check_name(&base)?;
            crate::remote::unique_name(have, &base)
        }
    };

    Ok(crate::config::Remote {
        name,
        addr,
        token: parsed.token,
        version: status.version,
        access_id: parsed.access_id,
        access_secret: parsed.access_secret,
    })
}

/// Run something slow away from the actor and wait for it.
///
/// Every Cloudflare call is a network round trip, and the actor is the one
/// thread that answers everything else.
fn run_off_actor<F>(seconds: u64, work: F) -> Result<(), String>
where
    F: FnOnce() -> Result<(), String> + Send + 'static,
{
    let (done, wait) = crossbeam_channel::bounded(1);
    std::thread::spawn(move || {
        let _ = done.send(work());
    });
    wait.recv_timeout(std::time::Duration::from_secs(seconds))
        .unwrap_or_else(|_| Err("Cloudflare did not answer in time.".into()))
}

/// `localhost:5173`, `192.168.0.104:3100`, or the same with a scheme in front —
/// whatever someone has in their address bar when they think of the thing they
/// want to reach.
fn split_target(raw: &str) -> Result<(String, u16), String> {
    let raw = raw.trim();
    let raw = raw.split_once("://").map(|(_, rest)| rest).unwrap_or(raw);
    let raw = raw.split('/').next().unwrap_or("").trim();
    if raw.is_empty() {
        return Err("An address is needed, like localhost:5173.".into());
    }
    let (host, port) = match raw.rsplit_once(':') {
        Some((h, p)) => (h.trim(), p.trim()),
        // A bare number is a port on this machine, which is the common case.
        None => ("127.0.0.1", raw),
    };
    let port: u16 = port.parse().map_err(|_| format!("`{port}` is not a port number."))?;
    if port == 0 {
        return Err("Port 0 is not an address.".into());
    }
    let host = if host.is_empty() { "127.0.0.1" } else { host };
    let host = if host == "localhost" { "127.0.0.1" } else { host };
    Ok((host.to_lowercase(), port))
}

/// Whether sessionhub is willing to dial an address at all.
///
/// This machine, or something on a private network. Never a public address: the
/// forwarder exists to reach a dev server sitting beside you, and one typo that
/// turned it into an open proxy to the internet would be a different program
/// entirely. The `via` relay carries the same rule for the same reason.
fn reachable_target(host: &str) -> bool {
    if host == "localhost" {
        return true;
    }
    let Ok(ip) = host.parse::<std::net::IpAddr>() else {
        // A name rather than a number. It could resolve anywhere, and nothing
        // here can promise where.
        return false;
    };
    match ip {
        std::net::IpAddr::V4(v4) => {
            v4.is_loopback() || v4.is_private() || v4.is_link_local()
        }
        std::net::IpAddr::V6(v6) => {
            // Loopback, link-local (fe80::/10) and unique-local (fc00::/7).
            v6.is_loopback()
                || (v6.segments()[0] & 0xffc0) == 0xfe80
                || (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

/// What the panel is told about port forwarding — everything except the token
/// itself, which never leaves this process.
fn cloudflare_msg(cfg: &Config, choices: &crate::cloudflare::Found) -> ServerMsg {
    ServerMsg::Cloudflare { cloudflare: cloudflare_info(&cfg.cloudflare, &cfg.token, choices) }
}

/// This machine's tunnel hostname, and whether it is opened here directly.
///
/// ponytail: asks Cloudflare when the hourly cache of the hostname is stale,
/// which can add a second to the Settings panel once an hour.
fn local_https_info(cf: &crate::config::Cloudflare, port: u16) -> Option<crate::localhttps::Info> {
    let public = if cf.ready() { crate::cloudflare::own_host(cf, port).ok() } else { None };
    crate::localhttps::info(public)
}

/// What the panel is told — everything except the API token, which never leaves
/// this process. The machine tokens set that precedent: a client names them and
/// never holds them.
fn cloudflare_info(
    cf: &crate::config::Cloudflare,
    token: &str,
    choices: &crate::cloudflare::Found,
) -> crate::proto::CloudflareInfo {
    let ready = cf.ready();
    crate::proto::CloudflareInfo {
        can_forward: true,
        connected: !cf.api_token.is_empty(),
        ready,
        account_name: cf.account_name.clone(),
        zone_name: cf.zone_name.clone(),
        tunnel_name: cf.tunnel_name.clone(),
        zones: choices.zones.clone(),
        tunnels: choices.tunnels.clone(),
        forwards: cf
            .forwards
            .iter()
            .map(|f| crate::proto::ForwardedPort {
                name: f.name.clone(),
                target: f.shown(),
                // With the token on it, the way `lan_url` carries one: a tunnel
                // hostname is its own origin, so the first visit has to bring
                // one before the cookie can take over.
                url: if ready {
                    format!("https://{}/?token={token}", cf.host_for(f))
                } else {
                    crate::tunnel::quick::url(&f.name)
                        .map(|u| format!("{u}/?token={token}"))
                        .unwrap_or_default()
                },
            })
            .collect(),
    }
}

fn enabled_agents(cfg: &Config) -> Vec<AgentBrief> {
    cfg.agents
        .iter()
        .filter(|(_, a)| a.enabled)
        .map(|(name, a)| AgentBrief {
            name: name.clone(),
            can_fork: a.can_fork(),
            can_pick: a.can_pick(),
            fork_takes_name: a.fork_takes_name(),
            tracked: crate::registry::reads_sessions_of(name),
            // Looked up here rather than on every broadcast: this list is built
            // once at start and again when settings change, which is exactly
            // when the answer can differ.
            found: crate::pty::resolve_command(&a.command).is_some(),
        })
        .collect()
}

/// The effective PTY size = the smallest cols and the smallest rows across every
/// attached client (the tmux pattern). Letting each client pull the PTY as it
/// likes makes the reflow diverge and two devices show different things.
///
/// Only clients on screen count. A page in the background — a phone's other
/// tab, a tablet put down — is frozen by its browser with its socket still
/// open, and used to hold the terminal at whatever size it last had (half a
/// screen, with its keyboard up) for whoever was actually looking. With nobody
/// on screen, `None`: the size stays as it was.
fn effective_size(viewers: &HashMap<ClientId, (u16, u16)>, clients: &HashMap<ClientId, Client>) -> Option<(u16, u16)> {
    let hidden = |id: &ClientId| clients.get(id).is_some_and(|c| c.hidden.get());
    let mut it = viewers.iter().filter(|(id, _)| !hidden(id)).map(|(_, size)| *size);
    let first = it.next()?;
    Some(it.fold(first, |(c, r), (c2, r2)| (c.min(c2), r.min(r2))))
}

/// How long a terminal keeps the size of a viewer that has gone before growing
/// back to the ones still there.
///
/// The terminal is as small as its smallest viewer. A phone that sleeps for a
/// moment — or loses its link for one, the common case — used to let it grow
/// to the desktop's width and then shrink again on its return, twice a minute
/// some evenings, each time redrawn by the agent at a new size. Those redraws
/// are what the ring buffer keeps and a replay shows as lost letters.
const GROW_GRACE: Duration = Duration::from_secs(30);

/// Recompute the effective size and apply it to the PTY. `true` when it changed.
fn renegotiate(t: &mut Terminal, clients: &HashMap<ClientId, Client>) -> bool {
    t.grow_at = None;
    // With no client attached, the last size is kept — the terminal is still
    // alive and must not shrink to nothing.
    let Some((cols, rows)) = effective_size(&t.viewers, clients) else { return false };
    if (cols, rows) == (t.cols, t.rows) {
        return false;
    }
    let Some(pty) = t.pty.as_ref() else { return false };
    if let Err(e) = pty.resize(cols, rows) {
        warn!(terminal = t.id, error = %e, "resize failed");
        return false;
    }
    info!(terminal = t.id, cols, rows, "effective size changed");
    t.cols = cols;
    t.rows = rows;
    true
}

/// After a viewer left: shrinking (never the case — a viewer gone can only
/// leave room) or staying applies at once; growing waits `GROW_GRACE`, and
/// happens then only if no viewer came back or resized meanwhile (`renegotiate`
/// clears the wait). `true` when the size changed now.
fn renegotiate_after_leave(t: &mut Terminal, now: Instant, clients: &HashMap<ClientId, Client>) -> bool {
    let Some((cols, rows)) = effective_size(&t.viewers, clients) else { return false };
    if cols > t.cols || rows > t.rows {
        t.grow_at.get_or_insert(now + GROW_GRACE);
        return false;
    }
    renegotiate(t, clients)
}

/// A client can report 0 while its layout is still settling; that must never
/// drag the PTY to an invalid size.
fn sane_size(cols: u16, rows: u16) -> (u16, u16) {
    (cols.max(1), rows.max(1))
}

fn broadcast_size(clients: &HashMap<ClientId, Client>, t: &Terminal) {
    let msg = json(&ServerMsg::Size { id: t.id, cols: t.cols, rows: t.rows });
    for cid in t.viewers.keys() {
        send_to(clients, *cid, msg.clone());
    }
}

/// Two paths naming the same folder, by the rule of this system: Windows and
/// macOS ignore case, Linux does not.
fn same_path(a: &str, b: &str) -> bool {
    registry::path_key(a) == registry::path_key(b)
}

/// What the Update panel is told about a release.
///
/// Built in one place because two senders use it — the check, and the moment
/// just before the daemon restarts — and a panel that says different things
/// depending on which one spoke would be worse than one that says nothing.
///
/// The interface is reported apart from the binary on purpose: installing it
/// costs no restart and kills no terminal, so offering both behind one button
/// would charge the expensive price for the cheap change.
fn update_msg(rel: &crate::update::Release, applying: bool) -> ServerMsg {
    let daemon = crate::update::current();
    let (web_current, web_builtin, mut web_note) = match crate::webpack::installed() {
        Ok(Some(v)) => (v.version, false, String::new()),
        Ok(None) => (built_in_web_version(), true, String::new()),
        // An interface is installed that this daemon cannot serve. It is already
        // being ignored in favour of the built-in one; saying so is the
        // difference between a puzzle and a sentence.
        Err(why) => (built_in_web_version(), true, why),
    };

    let web_latest = rel.web_version.clone().unwrap_or_default();
    let mut web_newer = false;
    if !web_latest.is_empty() && rel.web_url.is_some() {
        web_newer = crate::update::is_newer(&web_latest, &web_current);
        // A newer interface that needs a newer daemon is named, not offered:
        // installing it would leave the page unable to talk to this daemon.
        if web_newer && crate::update::is_newer(&rel.version, daemon) && web_note.is_empty() {
            // The bundle's own floor is only known once downloaded, so the
            // release version stands in for it — a release newer than this
            // daemon may well carry an interface that needs it.
            web_note = format!(
                "interface {web_latest} ships with sessionhub {}; update sessionhub first if it \
                 refuses",
                rel.version
            );
        }
    }

    ServerMsg::Update {
        current: daemon.to_string(),
        latest: rel.version.clone(),
        newer: crate::update::is_newer(&rel.version, daemon),
        installable: rel.asset_url.is_some(),
        notes: rel.notes.clone(),
        applying,
        web_current,
        web_builtin,
        web_latest,
        web_newer,
        web_note,
    }
}

/// The version of the interface baked into this binary.
fn built_in_web_version() -> String {
    match crate::webpack::built_in_version() {
        "" => "unknown".to_string(),
        v => v.to_string(),
    }
}

/// Which band of the project list a folder belongs to. Lower sorts first.
///
/// The registry orders by newest agent session, and a plain shell is not a
/// session — so opening a terminal in a folder with no agent history sank it to
/// the very bottom, which is where it was hardest to find at exactly the moment
/// it was being worked in. What is running here counts as the most recent thing
/// that happened here.
///
/// Only the band is decided here; the sort is stable, so the registry's own
/// ordering by date survives inside each band.
fn project_rank(path: &str, running: &[&str], named: &[&str]) -> u8 {
    if running.iter().any(|p| same_path(p, path)) {
        0
    } else if named.iter().any(|p| same_path(p, path)) {
        // Named but not running: still something set up here on purpose, so it
        // stays above folders holding nothing but history.
        1
    } else {
        2
    }
}

fn send_state(
    cfg: &Config,
    registry: &[ProjectInfo],
    agents: &[AgentBrief],
    scanned: bool,
    clients: &HashMap<ClientId, Client>,
    terminals: &HashMap<u32, Terminal>,
    dismissed: &HashSet<u32>,
    only: Option<ClientId>,
) {
    // A broadcast right behind another waits: the actor sends the latest
    // one when its time comes (`state_due`). An answer to one client never
    // waits.
    if only.is_none() && !state_gate_open(Instant::now()) {
        return;
    }
    // Which sessions currently have a live terminal.
    let live: HashMap<&str, u32> = terminals
        .values()
        .filter(|t| t.alive)
        .filter_map(|t| t.session_id.as_deref().map(|s| (s, t.id)))
        .collect();

    let mut projects: Vec<ProjectInfo> = registry
        .iter()
        .map(|p| ProjectInfo {
            sessions: p
                .sessions
                .iter()
                .map(|s| SessionInfo {
                    live_terminal_id: live.get(s.session_id.as_str()).copied(),
                    ..s.clone()
                })
                .collect(),
            ..p.clone()
        })
        .collect();

    // The registry orders projects by their newest agent session, and a plain
    // shell is not a session — so opening a terminal in a folder with no agent
    // history sank that folder to the very bottom of the list, which is where it
    // was hardest to find at exactly the moment it was being worked in.
    //
    // What is running counts as the most recent thing that happened here. A
    // stable sort, so within each rank the registry's own ordering by date
    // survives untouched.
    let running: Vec<&str> = terminals
        .values()
        .filter(|t| t.alive)
        .map(|t| t.project.as_str())
        .collect();
    let named: Vec<&str> = cfg.saved.iter().map(|s| s.project.as_str()).collect();
    projects.sort_by_key(|p| project_rank(&p.path, &running, &named));

    let mut list: Vec<TerminalInfo> = terminals.values().map(terminal_info).collect();
    list.sort_by_key(|t| t.id);

    let saved: Vec<SavedInfo> = cfg
        .saved
        .iter()
        .map(|s| SavedInfo {
            name: s.name.clone(),
            project: s.project.clone(),
            agent: s.agent.clone(),
            command: s.command.clone(),
            color: s.color.clone(),
            live_terminal_id: terminals
                .values()
                .find(|t| {
                    t.alive
                        && t.name.as_deref() == Some(s.name.as_str())
                        && same_path(&t.project, &s.project)
                })
                .map(|t| t.id),
            autostart: s.autostart,
        })
        .collect();

    let mut dismissed_terminals: Vec<u32> = dismissed.iter().copied().collect();
    dismissed_terminals.sort_unstable();

    // What a page not on screen gets instead: the terminals, which is all its
    // notifications read — a tenth the size, made only if someone needs it.
    let hidden_any = only.is_none() && clients.values().any(|c| c.hidden.get());
    let brief = hidden_any.then(|| json(&ServerMsg::Terminals { terminals: list.clone() }));
    let msg = json(&ServerMsg::State {
        projects,
        terminals: list,
        agents: agents.to_vec(),
        saved,
        scanning: !scanned,
        hidden_sessions: cfg.hidden_sessions.clone(),
        session_names: cfg.session_names.clone(),
        dismissed_terminals,
    });
    match only {
        Some(id) => send_to(clients, id, msg),
        None => {
            for (id, c) in clients {
                match (&brief, c.hidden.get()) {
                    (Some(b), true) => send_to(clients, *id, b.clone()),
                    _ => send_to(clients, *id, msg.clone()),
                }
            }
        }
    }
}

/// At most one broadcast `State` per this — the first after a quiet spell at
/// once (a terminal just opened shows without delay), any more within it
/// folded into one sent at its end. Agents rewrite their session files in
/// bursts, and every rewrite used to be a full `State` to every page.
const STATE_EVERY: Duration = Duration::from_secs(1);

thread_local! {
    /// When the last broadcast went, and whether one is owed since.
    static STATE_GATE: std::cell::Cell<(Option<Instant>, bool)> = const { std::cell::Cell::new((None, false)) };
}

/// May a broadcast go now? When not, it is owed (`state_due`).
fn state_gate_open(now: Instant) -> bool {
    STATE_GATE.with(|g| {
        let (last, _) = g.get();
        if last.is_some_and(|t| now.duration_since(t) < STATE_EVERY) {
            g.set((last, true));
            return false;
        }
        g.set((Some(now), false));
        true
    })
}

/// When the owed broadcast is to go, if one is owed.
fn state_due() -> Option<Instant> {
    STATE_GATE.with(|g| match g.get() {
        (Some(last), true) => Some(last + STATE_EVERY),
        _ => None,
    })
}

fn json(msg: &ServerMsg) -> Out {
    Out::Text(serde_json::to_string(msg).expect("ServerMsg always serialises"))
}

/// Send to one client. A full queue means that client has fallen behind: drop
/// the oldest chunk and try again. What matters is the last screen, not the
/// full history — and the PTY reader must never stall.
/// Sent once a client has missed output, so it can draw its screens again.
pub const RESYNC: &str = r#"{"t":"resync"}"#;

/// The changed files of a project, off the actor: it walks the whole project,
/// and a `reset` reads all of it.
fn changes_reply(clients: &HashMap<ClientId, Client>, id: ClientId, root: String, reset: bool) {
    let Some(out) = clients.get(&id).map(|c| c.tx.clone()) else { return };
    std::thread::spawn(move || {
        if reset {
            crate::changes::reset(&root);
        }
        let (state, since_ms, files, history) = crate::changes::list(&root);
        if let Ok(text) = serde_json::to_string(&ServerMsg::Changes { root, state, since_ms, files, history }) {
            let _ = out.try_send(Out::Text(text));
        }
    });
}

fn send_to(clients: &HashMap<ClientId, Client>, id: ClientId, out: Out) {
    let Some(c) = clients.get(&id) else { return };
    match c.tx.try_send(out) {
        Ok(()) => {
            // A chunk was dropped earlier: say so, now that there is room. A
            // missing piece of a terminal's output leaves its screen wrong for
            // good — lost letters, status lines left behind — and only the
            // client can put that right, by asking for the screen again.
            if c.lost.get() && c.tx.try_send(Out::Text(RESYNC.to_string())).is_ok() {
                c.lost.set(false);
            }
        }
        Err(TrySendError::Full(out)) => {
            let _ = c.rx.try_recv();
            let _ = c.tx.try_send(out);
            c.lost.set(true);
        }
        Err(TrySendError::Disconnected(_)) => {}
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_burst_of_states_goes_as_the_first_and_one_more() {
        std::thread::spawn(|| {
            let t0 = Instant::now();
            assert!(state_gate_open(t0), "the first after quiet goes at once");
            assert_eq!(state_due(), None);
            assert!(!state_gate_open(t0 + Duration::from_millis(200)));
            assert!(!state_gate_open(t0 + Duration::from_millis(700)));
            assert_eq!(state_due(), Some(t0 + STATE_EVERY), "the rest folded into one, owed");
            assert!(state_gate_open(t0 + STATE_EVERY));
            assert_eq!(state_due(), None, "and nothing owed after it");
        })
        .join()
        .unwrap();
    }

    use super::*;
    use crossbeam_channel::bounded;

    fn client_pair() -> (HashMap<ClientId, Client>, Receiver<Out>) {
        let (tx, rx) = bounded(CLIENT_QUEUE);
        let mut m = HashMap::new();
        m.insert(1u64, Client::new(tx, rx.clone()));
        (m, rx)
    }

    fn viewers(entries: &[(ClientId, u16, u16)]) -> HashMap<ClientId, (u16, u16)> {
        entries.iter().map(|&(id, c, r)| (id, (c, r))).collect()
    }

    #[test]
    fn a_folder_you_are_working_in_rises_out_of_the_bottom_of_the_list() {
        // The report this exists for: a terminal opened in a folder with no
        // agent sessions put that folder dead last — under every project with
        // any history at all — at the moment it was the one being used.
        let running = [r"C:\data"];
        let named = [r"C:\data\code\mcp"];

        assert_eq!(project_rank(r"C:\data", &running, &named), 0);
        assert_eq!(project_rank(r"C:\data\code\mcp", &running, &named), 1);
        assert_eq!(project_rank(r"C:\data\code\notex", &running, &named), 2);

        // Running beats merely named; a folder that is both is still first.
        let both = [r"C:\data\code\mcp"];
        assert_eq!(project_rank(r"C:\data\code\mcp", &both, &named), 0);
    }

    #[test]
    fn the_project_ranking_follows_this_systems_rule_about_case() {
        // These paths arrive from three places — the config, the registry and a
        // live terminal — and they do not always agree on case.
        let running = [r"C:\Data\Code"];
        let want = if cfg!(windows) || cfg!(target_os = "macos") { 0 } else { 2 };
        assert_eq!(project_rank(r"c:\data\code", &running, &[]), want);
    }

    #[test]
    fn ranking_only_bands_projects_and_leaves_the_rest_of_the_order_alone() {
        // The sort is stable, so within a band the registry's ordering by date
        // must survive. Two projects with nothing running keep their order.
        let mut list = vec![r"C:\a", r"C:\b", r"C:\live", r"C:\c"];
        let running = [r"C:\live"];
        list.sort_by_key(|p| project_rank(p, &running, &[]));
        assert_eq!(list, vec![r"C:\live", r"C:\a", r"C:\b", r"C:\c"]);
    }

    fn terminal_with(entries: &[(ClientId, u16, u16)], cols: u16, rows: u16) -> Terminal {
        Terminal {
            id: 1,
            run: 1,
            project: "p".into(),
            agent: "a".into(),
            cols,
            rows,
            alive: true,
            session_id: None,
            started_ms: 0,
            viewers: viewers(entries),
            grow_at: None,
            ring: Ring::new(RING_CAP),
            pty: None,
            name: None,
            parent: None,
            color: None,
            typed: TypedLine::default(),
            pending_run: None,
            procs: 0,
            resting: 0,
            jobs: Vec::new(),
        }
    }

    #[test]
    fn resolve_target_by_id_passes_through_unchecked() {
        // Existence is for the caller to find out from `.get()` — same as
        // `Kill`/`Attach` already leave a bad id today.
        let terminals: HashMap<u32, Terminal> = HashMap::new();
        assert_eq!(resolve_target(&terminals, &TermTarget::Id(42)), Ok(42));
    }

    #[test]
    fn only_agent_sessions_are_noted_for_coming_back() {
        let path = std::env::temp_dir().join(format!("sessionhub-revive-test-{}.json", std::process::id()));
        let mut terminals = HashMap::new();
        let mut parent = terminal_with(&[], 80, 24);
        parent.id = 2;
        parent.agent = "claude".into();
        parent.session_id = Some("s-induk".into());
        parent.name = Some("orkestrator".into());
        let mut child = terminal_with(&[], 80, 24);
        child.id = 5;
        child.agent = "claude".into();
        child.session_id = Some("s-anak".into());
        child.parent = Some(2);
        let mut fresh = terminal_with(&[], 80, 24); // no session written yet
        fresh.id = 6;
        fresh.agent = "claude".into();
        let mut shell = terminal_with(&[], 80, 24);
        shell.id = 7;
        shell.agent = crate::config::TERMINAL_AGENT.into();
        shell.session_id = Some("bukan".into());
        for t in [child, parent, fresh, shell] {
            terminals.insert(t.id, t);
        }
        save_revive(&terminals, &path);
        let got = take_revive(&path);
        assert_eq!(got.iter().map(|r| r.session_id.as_str()).collect::<Vec<_>>(), ["s-induk", "s-anak"]);
        assert_eq!(got[0].name.as_deref(), Some("orkestrator"));
        assert_eq!(got[1].parent, Some(2));
        assert!(take_revive(&path).is_empty(), "read once, then gone");
    }

    #[test]
    fn resolve_target_by_name_finds_the_one_live_terminal() {
        let mut t = terminal_with(&[], 80, 24);
        t.id = 5;
        t.name = Some("builder".into());
        let mut terminals = HashMap::new();
        terminals.insert(5, t);
        assert_eq!(resolve_target(&terminals, &TermTarget::Name("builder".into())), Ok(5));
    }

    #[test]
    fn resolve_target_by_name_says_so_when_nothing_matches() {
        let terminals: HashMap<u32, Terminal> = HashMap::new();
        let err = resolve_target(&terminals, &TermTarget::Name("ghost".into())).unwrap_err();
        assert!(err.contains("no live terminal"), "{err}");
    }

    #[test]
    fn resolve_target_by_name_refuses_to_guess_when_ambiguous() {
        let mut a = terminal_with(&[], 80, 24);
        a.id = 1;
        a.name = Some("dup".into());
        let mut b = terminal_with(&[], 80, 24);
        b.id = 2;
        b.name = Some("dup".into());
        let mut terminals = HashMap::new();
        terminals.insert(1, a);
        terminals.insert(2, b);
        let err = resolve_target(&terminals, &TermTarget::Name("dup".into())).unwrap_err();
        assert!(err.contains("more than one"), "{err}");
    }

    #[test]
    fn validate_env_accepts_ordinary_names() {
        let env = BTreeMap::from([
            ("CLAUDE_CONFIG_DIR".to_string(), "/home/x/.acc/clientx".to_string()),
            ("_leading_underscore".to_string(), "ok".to_string()),
            ("A1".to_string(), "ok".to_string()),
        ]);
        assert!(validate_env(&env).is_ok());
    }

    #[test]
    fn validate_env_rejects_a_name_starting_with_a_digit() {
        let env = BTreeMap::from([("1FOO".to_string(), "bar".to_string())]);
        let err = validate_env(&env).unwrap_err();
        assert!(err.contains("1FOO"), "{err}");
    }

    #[test]
    fn validate_env_rejects_odd_characters_in_a_name() {
        for bad in ["FOO-BAR", "FOO BAR", "FOO=BAR", ""] {
            let env = BTreeMap::from([(bad.to_string(), "x".to_string())]);
            assert!(validate_env(&env).is_err(), "{bad:?} should have been rejected");
        }
    }

    #[test]
    fn validate_env_rejects_a_nul_byte_in_a_value() {
        let env = BTreeMap::from([("FOO".to_string(), "ba\0r".to_string())]);
        let err = validate_env(&env).unwrap_err();
        assert!(err.contains("NUL"), "{err}");
    }

    #[test]
    fn validate_env_rejects_a_value_over_the_length_limit() {
        let env = BTreeMap::from([("FOO".to_string(), "x".repeat(MAX_ENV_VALUE_LEN + 1))]);
        assert!(validate_env(&env).is_err());
        let ok = BTreeMap::from([("FOO".to_string(), "x".repeat(MAX_ENV_VALUE_LEN))]);
        assert!(validate_env(&ok).is_ok());
    }

    #[test]
    fn validate_env_rejects_too_many_variables() {
        let env: BTreeMap<String, String> =
            (0..MAX_ENV_VARS + 1).map(|i| (format!("V{i}"), "x".to_string())).collect();
        let err = validate_env(&env).unwrap_err();
        assert!(err.contains("too many"), "{err}");
    }

    /// The override order the feature exists for: a terminal's own `--env`
    /// wins over `[agents.<name>.env]`, which in turn already overrides
    /// TERM/COLORTERM inside `Pty::spawn` (unit-tested there separately) —
    /// this proves the merge direction `build_terminal` performs.
    #[test]
    fn per_terminal_env_overrides_the_agents_own_env() {
        let mut agent_env = BTreeMap::new();
        agent_env.insert("CLAUDE_CONFIG_DIR".to_string(), "/home/me/.claude".to_string());
        agent_env.insert("UNRELATED".to_string(), "kept".to_string());
        let extra_env = BTreeMap::from([(
            "CLAUDE_CONFIG_DIR".to_string(),
            "/home/me/.acc/clientx".to_string(),
        )]);

        let merged = merged_env(&agent_env, &extra_env);

        assert_eq!(merged.get("CLAUDE_CONFIG_DIR").map(String::as_str), Some("/home/me/.acc/clientx"));
        assert_eq!(merged.get("UNRELATED").map(String::as_str), Some("kept"));
    }

    #[test]
    fn merged_env_is_unchanged_when_there_is_no_extra_env() {
        let agent_env = BTreeMap::from([("FOO".to_string(), "bar".to_string())]);
        assert_eq!(merged_env(&agent_env, &BTreeMap::new()), agent_env);
    }

    #[test]
    fn full_queue_drops_oldest_not_newest() {
        let (clients, rx) = client_pair();
        for i in 0..CLIENT_QUEUE {
            send_to(&clients, 1, Out::Binary(vec![i as u8]));
        }
        send_to(&clients, 1, Out::Binary(vec![b'X']));

        let mut got = Vec::new();
        while let Ok(Out::Binary(b)) = rx.try_recv() {
            got.push(b[0]);
        }
        assert_eq!(got.len(), CLIENT_QUEUE, "kapasitas tetap terjaga");
        assert_eq!(got[0], 1, "chunk paling lama yang dibuang");
        assert_eq!(*got.last().unwrap(), b'X', "chunk terbaru tetap masuk");
    }

    #[test]
    fn a_client_that_missed_output_is_told_once_there_is_room() {
        let (clients, rx) = client_pair();
        for i in 0..=CLIENT_QUEUE {
            send_to(&clients, 1, Out::Binary(vec![i as u8]));
        }
        // Still full: nowhere to put the notice yet, and nothing said early.
        let drained: Vec<Out> = rx.try_iter().collect();
        assert!(drained.iter().all(|o| matches!(o, Out::Binary(_))), "no notice while the queue was full");

        // Room again: the next chunk goes out, the notice right behind it.
        send_to(&clients, 1, Out::Binary(vec![b'Y']));
        let next: Vec<Out> = rx.try_iter().collect();
        assert!(matches!(&next[0], Out::Binary(b) if b == &vec![b'Y']));
        assert!(matches!(&next[1], Out::Text(t) if t == RESYNC), "told it missed something");

        // Once told, not again.
        send_to(&clients, 1, Out::Binary(vec![b'Z']));
        let after: Vec<Out> = rx.try_iter().collect();
        assert_eq!(after.len(), 1, "the notice is not repeated");
    }

    #[test]
    fn send_to_unknown_client_is_ignored() {
        let (clients, _rx) = client_pair();
        send_to(&clients, 99, Out::Binary(vec![1]));
    }

    #[test]
    fn send_to_disconnected_client_does_not_panic() {
        let (tx, rx) = bounded(4);
        drop(rx);
        let mut clients = HashMap::new();
        let (_tx2, rx2) = bounded(4);
        clients.insert(1u64, Client::new(tx, rx2));
        send_to(&clients, 1, Out::Binary(vec![1]));
    }

    #[test]
    fn effective_size_is_none_without_viewers() {
        assert_eq!(effective_size(&viewers(&[]), &HashMap::new()), None);
    }

    #[test]
    fn a_page_out_of_view_does_not_size_the_terminal() {
        // The phone's other tab, frozen in the background with its keyboard-up
        // size, and the page actually being looked at.
        let v = viewers(&[(1, 66, 22), (2, 66, 41)]);
        let mut clients = HashMap::new();
        for id in [1u64, 2] {
            let (tx, rx) = bounded(4);
            clients.insert(id, Client::new(tx, rx));
        }
        assert_eq!(effective_size(&v, &clients), Some((66, 22)), "both on screen: the smaller");
        clients[&1].hidden.set(true);
        assert_eq!(effective_size(&v, &clients), Some((66, 41)), "the hidden one no longer counts");
        clients[&2].hidden.set(true);
        assert_eq!(effective_size(&v, &clients), None, "nobody looking: the size stays");
    }

    #[test]
    fn effective_size_follows_single_viewer() {
        assert_eq!(effective_size(&viewers(&[(1, 120, 32)]), &HashMap::new()), Some((120, 32)));
    }

    #[test]
    fn effective_size_takes_minimum_of_each_axis_independently() {
        // Client A is wider but shorter, B the other way round: the result is the
        // combined minimum, not either client.
        let v = viewers(&[(1, 120, 24), (2, 80, 40)]);
        assert_eq!(effective_size(&v, &HashMap::new()), Some((80, 24)));
    }

    #[test]
    fn effective_size_across_three_viewers() {
        let v = viewers(&[(1, 100, 30), (2, 90, 50), (3, 110, 20)]);
        assert_eq!(effective_size(&v, &HashMap::new()), Some((90, 20)));
    }

    #[test]
    fn renegotiate_reports_no_change_when_size_matches() {
        let mut t = terminal_with(&[(1, 80, 24)], 80, 24);
        assert!(!renegotiate(&mut t, &HashMap::new()));
        assert_eq!((t.cols, t.rows), (80, 24));
    }

    #[test]
    fn machines_take_the_order_given_and_lose_nothing() {
        let r = |n: &str| {
            serde_json::from_str::<crate::config::Remote>(&format!(r#"{{"name":"{n}","addr":"x:1","token":"t"}}"#))
                .unwrap()
        };
        let have = vec![r("dell"), r("mac"), r("nuc")];
        let names = |v: &[crate::config::Remote]| v.iter().map(|x| x.name.clone()).collect::<Vec<_>>().join(",");
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();

        assert_eq!(names(&reordered(&have, &s(&["mac", "dell", "nuc"]))), "mac,dell,nuc");
        // A page that did not know about "nuc" yet: it keeps its place after.
        assert_eq!(names(&reordered(&have, &s(&["nuc", "mac"]))), "nuc,mac,dell");
        // Unknown and repeated names change nothing and lose nothing.
        assert_eq!(names(&reordered(&have, &s(&["ghost", "mac", "mac"]))), "mac,dell,nuc");
        assert_eq!(names(&reordered(&have, &[])), "dell,mac,nuc");
    }

    #[test]
    fn a_viewer_leaving_does_not_grow_the_terminal_at_once() {
        // The phone (66 columns) has just gone; the desktop (166) is left.
        let mut t = terminal_with(&[(1, 166, 44)], 66, 44);
        let now = Instant::now();
        assert!(!renegotiate_after_leave(&mut t, now, &HashMap::new()), "no resize yet");
        assert_eq!((t.cols, t.rows), (66, 44));
        assert_eq!(t.grow_at, Some(now + GROW_GRACE), "it grows back after the grace");

        // A second departure in the meantime does not push the moment back.
        assert!(!renegotiate_after_leave(&mut t, now + Duration::from_secs(10), &HashMap::new()));
        assert_eq!(t.grow_at, Some(now + GROW_GRACE));

        // The phone coming back, or anyone resizing, settles it there and then.
        renegotiate(&mut t, &HashMap::new());
        assert_eq!(t.grow_at, None);
    }

    #[test]
    fn a_viewer_leaving_that_changes_nothing_sets_no_wait() {
        let mut t = terminal_with(&[(1, 66, 44)], 66, 44);
        assert!(!renegotiate_after_leave(&mut t, Instant::now(), &HashMap::new()));
        assert_eq!(t.grow_at, None);
    }

    #[test]
    fn renegotiate_keeps_last_size_when_everyone_detaches() {
        let mut t = terminal_with(&[], 100, 30);
        assert!(!renegotiate(&mut t, &HashMap::new()), "tanpa viewer tidak ada yang dinegosiasikan");
        assert_eq!((t.cols, t.rows), (100, 30), "terminal tidak mengecil jadi nol");
    }

    #[test]
    fn sane_size_clamps_zero_to_one() {
        assert_eq!(sane_size(0, 0), (1, 1));
        assert_eq!(sane_size(80, 0), (80, 1));
        assert_eq!(sane_size(120, 32), (120, 32));
    }

    #[test]
    fn ring_replays_what_was_broadcast() {
        let mut t = terminal_with(&[(1, 80, 24)], 80, 24);
        t.ring.push(b"baris satu\r\n");
        t.ring.push(b"baris dua\r\n");
        let frame = encode_frame(t.id, &t.ring.snapshot());
        let (id, data) = crate::proto::decode_frame(&frame).unwrap();
        assert_eq!(id, 1);
        assert_eq!(data, b"baris satu\r\nbaris dua\r\n");
    }

    #[test]
    fn new_agent_names_are_filtered() {
        for bad in ["", "My Agent", "agent!", "9lives", "-x", "UPPER", &"a".repeat(25)] {
            assert!(check_agent_name(bad, true).is_err(), "{bad:?} seharusnya ditolak");
        }
        for good in ["claude", "my-harness", "aider_v2", "gpt5"] {
            assert!(check_agent_name(good, true).is_ok(), "{good:?} seharusnya diterima");
        }
    }

    #[test]
    fn an_address_that_moved_keeps_the_port_it_had() {
        // What someone actually types when a DHCP lease moves: the host alone.
        assert_eq!(full_addr("192.168.0.105", "192.168.0.101:7717").unwrap(), "192.168.0.105:7717");
        assert_eq!(full_addr("mac.local", "192.168.0.101:7788").unwrap(), "mac.local:7788");
        // And when a port is given, it wins.
        assert_eq!(full_addr("192.168.0.105:9000", "1.2.3.4:7717").unwrap(), "192.168.0.105:9000");
    }

    #[test]
    fn an_address_is_read_the_way_it_gets_pasted() {
        assert_eq!(full_addr("  192.168.0.105:7717  ", "x:7717").unwrap(), "192.168.0.105:7717");
        assert_eq!(full_addr("http://192.168.0.105:7717/", "x:7717").unwrap(), "192.168.0.105:7717");
        // IPv6 carries colons of its own; only a `]:port` tail is a port.
        assert_eq!(full_addr("[fe80::1]", "x:7717").unwrap(), "[fe80::1]:7717");
        assert_eq!(full_addr("[fe80::1]:7788", "x:7717").unwrap(), "[fe80::1]:7788");
    }

    /// The trap this had: an https address carries its own port, and pinning the
    /// current entry's port onto it produced `https://box.example.com:7717` —
    /// which then passed every check below and quietly stopped working.
    #[test]
    fn an_https_address_does_not_get_a_port_pinned_onto_it() {
        assert_eq!(
            full_addr("https://box.example.com", "10.0.0.1:7717").unwrap(),
            "https://box.example.com"
        );
        assert_eq!(
            full_addr("  https://box.example.com/  ", "10.0.0.1:7717").unwrap(),
            "https://box.example.com"
        );
        assert_eq!(
            full_addr("https://box.example.com:8443", "10.0.0.1:7717").unwrap(),
            "https://box.example.com:8443"
        );
        // A LAN address still borrows the port it had.
        assert_eq!(full_addr("192.168.0.9", "10.0.0.1:7788").unwrap(), "192.168.0.9:7788");
    }

    #[test]
    fn an_address_that_says_nothing_useful_is_refused() {
        assert!(full_addr("", "x:7717").is_err());
        assert!(full_addr("   ", "x:7717").is_err(), "spasi saja bukan alamat");
        assert!(full_addr(":7717", "x:7717").is_err(), "port tanpa host");
        assert!(full_addr("host:99999", "x:7717").is_err(), "port di luar u16");
    }

    #[test]
    fn existing_agents_keep_their_old_names() {
        // A config that already holds an odd name stays editable; a new rule must
        // not lock down settings that already exist.
        assert!(check_agent_name("My Agent", false).is_ok());
        assert!(check_agent_name("", false).is_err(), "nama kosong tetap tidak masuk akal");
    }
}
