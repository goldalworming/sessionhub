//! The HTTP front: static files + the WebSocket upgrade, one port for all of it.
//!
//! Built on a plain `TcpListener` rather than `tiny_http`, because the topology
//! the spec asks for (1 reader + 1 writer thread per client) needs a socket that
//! can be `try_clone`d. `tiny_http::Request::upgrade` fuses the read and write
//! halves into one `Box<dyn ReadWrite>` that cannot be split, and two
//! `tungstenite` instances over the same socket are not safe — `read()` also
//! writes (auto-pong), so their frames can interleave.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{bounded, Sender};
use tracing::{debug, info, warn};
use tungstenite::handshake::derive_accept_key;
use tungstenite::protocol::{Role, WebSocket};
use tungstenite::Message;

use crate::config::Config;
use crate::proto::{decode_drop, decode_frame, ClientMsg};
use crate::state::{Cmd, Out, TermTarget, CLIENT_QUEUE};

const MAX_HEAD: usize = 16 * 1024;

/// The token is kept apart from `Config` because it is the only value that can
/// change while the daemon is alive — `sessionhubd token rotate` swaps it
/// without killing running terminals.
pub type SharedToken = Arc<RwLock<String>>;

/// Everything an accept loop needs. Kept around so the LAN listener can be
/// switched on later without rebuilding anything.
#[derive(Clone)]
struct ServeCtx {
    cfg: Arc<Config>,
    token: SharedToken,
    tx: Sender<Cmd>,
    started: Instant,
    next_id: Arc<AtomicU64>,
}

static CTX: OnceLock<ServeCtx> = OnceLock::new();
/// Whether a paired machine may run commands here.
///
/// Kept here rather than read from `cfg`, for the reason `LAN` is: the `Config`
/// this module was handed is a snapshot taken at start, and this is a switch a
/// person flips at runtime. The actor calls `set_remote_commands` when it
/// changes, exactly as it calls `set_lan_access`.
static REMOTE_COMMANDS: AtomicBool = AtomicBool::new(true);

static LAN: Mutex<Option<LanListener>> = Mutex::new(None);
/// The paired machines that did not answer the last time they were dialled.
/// A page keeps trying a machine that is switched off, and each try used to
/// be a line in the log: 200 an hour. Now it is said once, and once more when
/// the machine is back.
static UNREACHABLE: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// While network access is on: the address chosen for it, and the addresses
/// that were there to open the last time it was opened. `follow_the_network`
/// compares the second with what the machine has now.
static LAN_WANT: Mutex<Option<(String, Vec<std::net::IpAddr>)>> = Mutex::new(None);
/// How often the machine's addresses are looked at again.
const LAN_CHECK: Duration = Duration::from_secs(15);
static FORWARDS: Mutex<Option<HashMap<String, ForwardListener>>> = Mutex::new(None);

/// One address made reachable: its own loopback socket, and the target it hands
/// everything to.
///
/// One listener per address rather than one shared socket keyed by `Host:`. A
/// throwaway tunnel answers on a name nobody chose, so there is nothing in the
/// header to recognise — and this way the two kinds of tunnel take exactly the
/// same path through here.
struct ForwardListener {
    local: u16,
    stop: Arc<AtomicBool>,
    host: Option<String>,
}

struct LanListener {
    /// Every address a socket was actually opened on — a machine on Wi-Fi and a
    /// VPN at once has more than one, and the other side may try any of them.
    addrs: Vec<SocketAddr>,
    /// The one worth putting in a pairing link: see `config::reach_rank`.
    shown: SocketAddr,
    stop: Arc<AtomicBool>,
}

pub fn serve(
    cfg: Config,
    token: SharedToken,
    tx: Sender<Cmd>,
    started: Instant,
) -> io::Result<()> {
    // Loopback is always bound. Network access is added as a second listener, so
    // turning it on or off never has to rebind the main socket — which means no
    // daemon restart, and no live terminal dies with it.
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, cfg.port))?;
    info!(port = cfg.port, "listening on 127.0.0.1");

    REMOTE_COMMANDS.store(cfg.remote_commands, Ordering::Relaxed);

    let lan_wanted = cfg.lan_access;
    let lan_addr = cfg.lan_addr.clone();
    // Addresses that were open before the daemon stopped: the tunnel still
    // points at them, so their listeners have to come back with it.
    let reopen: Vec<(String, u16, String, Option<String>)> = cfg
        .cloudflare
        .forwards
        .iter()
        .map(|f| (f.name.clone(), f.local, f.target(), cfg.cloudflare.public_host(f)))
        .collect();
    let quick_again = !cfg.cloudflare.ready();
    let ctx = ServeCtx {
        cfg: Arc::new(cfg),
        token,
        tx,
        started,
        next_id: Arc::new(AtomicU64::new(1)),
    };
    let _ = CTX.set(ctx.clone());
    crate::localhttps::resume(ctx.cfg.port);

    for (name, local, target, host) in reopen {
        if let Err(e) = open_forward(&name, local, target, host) {
            warn!(%name, error = %e, "could not reopen a forwarded address");
            continue;
        }
        // A throwaway tunnel does not survive the process that ran it, so it is
        // started again — under a new name, which is what throwaway means.
        if quick_again {
            let name = name.clone();
            thread::spawn(move || {
                if let Err(e) = crate::tunnel::quick::start(&name, local) {
                    warn!(%name, error = %e, "could not start a throwaway tunnel again");
                }
            });
        }
    }

    if lan_wanted {
        match set_lan_access(true, &lan_addr) {
            Ok(Some(addr)) => info!(%addr, "also listening on the local network"),
            Ok(None) => warn!("lan access is on but no local network address was found"),
            Err(e) => warn!(error = %e, "could not open the local network listener"),
        }
    }

    thread::spawn(follow_the_network);
    accept_loop(listener, ctx, None);
    Ok(())
}

/// Keep network access on the addresses the machine has now.
///
/// The sockets are bound to the addresses found when access was opened. A
/// daemon that starts with the computer is up before DHCP has answered, and a
/// lease can move later: either way it went on listening to an address that
/// was gone, until someone flipped the setting by hand. Nothing is reopened
/// while the addresses stay as they were, so an address that cannot be bound
/// is not tried again every round.
fn follow_the_network() {
    loop {
        thread::sleep(LAN_CHECK);
        let Some((only, opened)) = LAN_WANT.lock().ok().and_then(|w| w.clone()) else {
            continue;
        };
        if !same_addrs(&chosen_addrs(crate::config::lan_ips(), &only), &opened) {
            match set_lan_access(true, &only) {
                Ok(addr) => info!(?addr, "the machine's addresses changed; network access followed"),
                Err(e) => warn!(error = %e, "the machine's addresses changed, and none could be opened"),
            }
        }
    }
}

fn same_addrs(a: &[std::net::IpAddr], b: &[std::net::IpAddr]) -> bool {
    a.len() == b.len() && a.iter().all(|ip| b.contains(ip))
}

/// Open the socket that stands in front of one address.
///
/// Loopback only, always: what reaches it comes from cloudflared running on this
/// machine, and a forwarder listening on the network would be a second way in
/// that nobody asked for.
/// `host`: its public hostname, when it has a lasting one — the page may be
/// framed from there (`frame_ancestors`).
pub fn open_forward(name: &str, local: u16, target: String, host: Option<String>) -> Result<(), String> {
    let Some(ctx) = CTX.get() else {
        return Err("server is not running yet".into());
    };
    close_forward(name);

    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, local));
    let listener = TcpListener::bind(addr).map_err(|e| format!("could not open {addr}: {e}"))?;
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let ctx = ctx.clone();
    let to = target.clone();
    thread::spawn(move || forward_loop(listener, ctx, flag, to));

    let mut slot = FORWARDS.lock().map_err(|_| "forwarder state is poisoned".to_string())?;
    slot.get_or_insert_with(HashMap::new)
        .insert(name.to_string(), ForwardListener { local, stop, host });
    info!(%name, %addr, %target, "forwarding");
    Ok(())
}

pub fn close_forward(name: &str) {
    let Ok(mut slot) = FORWARDS.lock() else { return };
    let Some(map) = slot.as_mut() else { return };
    let Some(gone) = map.remove(name) else { return };
    gone.stop.store(true, Ordering::Relaxed);
    // Accept blocks; one brief connection wakes it so it sees the flag.
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, gone.local));
    let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(500));
    info!(%name, "stopped forwarding");
}

fn forward_loop(listener: TcpListener, ctx: ServeCtx, stop: Arc<AtomicBool>, target: String) {
    for conn in listener.incoming() {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let Ok(sock) = conn else { continue };
        let ctx = ctx.clone();
        let target = target.clone();
        thread::spawn(move || {
            if let Err(e) = forward(sock, ctx, target) {
                debug!(error = %e, "forwarded connection finished");
            }
        });
    }
}

/// Every address worth trying for one target, in order.
///
/// Both loopbacks, always, and that is not tidiness. A dev server told to
/// listen on `localhost` may bind `::1` and nothing else — Vite on Windows
/// does — while `localhost` in a browser resolves to `::1` first and works
/// perfectly. Dialling the `127.0.0.1` written in the config then fails against
/// a server that is plainly running, and the answer says nothing is listening
/// when something is.
fn dial_candidates(target: &str) -> Vec<SocketAddr> {
    let mut out: Vec<SocketAddr> = target.to_socket_addrs().map(|a| a.collect()).unwrap_or_default();

    let loopback = out.iter().any(|a| a.ip().is_loopback())
        || target.starts_with("localhost:")
        || target.starts_with("127.0.0.1:");
    if loopback {
        if let Some(port) = target.rsplit(':').next().and_then(|p| p.parse::<u16>().ok()) {
            for ip in [
                std::net::IpAddr::V4(Ipv4Addr::LOCALHOST),
                std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
            ] {
                let addr = SocketAddr::new(ip, port);
                if !out.contains(&addr) {
                    out.push(addr);
                }
            }
        }
    }
    out
}

/// The request head as the forwarded server should see it: addressed to
/// itself (`Host: <target>`), with the tunnel's hostname moved to
/// `X-Forwarded-Host`. A local server commonly refuses any Host but its own —
/// a guard against DNS rebinding (abwork, Vite's `allowedHosts`) — and a
/// tunnel hostname is new every time a forward is made, so no list of them
/// could keep up. The token in front of the forward is what guards it here.
fn with_target_host(head: &str, target: &str) -> String {
    let mut out = String::with_capacity(head.len() + 64);
    for line in head.split_inclusive("\r\n") {
        let name = line.split(':').next().unwrap_or("").trim();
        if name.eq_ignore_ascii_case("host") {
            let original = line[line.find(':').map_or(line.len(), |i| i + 1)..].trim();
            out.push_str(&format!("Host: {target}\r\n"));
            if !original.is_empty() {
                out.push_str(&format!("X-Forwarded-Host: {original}\r\n"));
            }
        } else if !name.eq_ignore_ascii_case("x-forwarded-host") {
            out.push_str(line);
        }
    }
    out
}

/// One connection to a forwarded address.
///
/// The head is read and judged, then written through untouched and the rest
/// pumped — so a WebSocket upgrade passes as readily as a GET, which is what a
/// dev server's hot reload needs.
fn forward(mut sock: TcpStream, ctx: ServeCtx, target: String) -> io::Result<()> {
    sock.set_nodelay(true)?;
    let head = read_head(&mut sock)?;
    let req = Request::parse(&head).ok_or_else(|| io::Error::other("malformed request head"))?;

    let secret = ctx.token.read().map(|t| t.clone()).unwrap_or_default();
    let from_query = req.query_param("token");
    if !token_ok(&secret, from_query.as_deref())
        && !token_ok(&secret, req.cookie("sh_token").as_deref())
    {
        return respond(&mut sock, 401, "text/plain; charset=utf-8", b"401 invalid token\n");
    }

    // The token arrived in the address bar. A tunnel hostname is its own origin,
    // so the cookie sessionhub already holds does not reach here — this is that
    // first visit. Answer it ourselves with the cookie and a redirect to the
    // same path without the token: from the next request on, what is behind this
    // sees nothing but its own URLs, and nothing has to be rewritten on the way
    // back.
    if from_query.is_some() {
        let clean = req.path_without_token();
        let head = format!(
            "HTTP/1.1 302 Found\r\nLocation: {clean}\r\n{}Content-Length: 0\r\nConnection: close\r\n\r\n",
            cookie_header(&secret)
        );
        sock.write_all(head.as_bytes())?;
        return sock.flush();
    }

    let candidates = dial_candidates(&target);
    if candidates.is_empty() {
        let msg = format!("502 {target} is not an address this machine can resolve\n");
        return respond(&mut sock, 502, "text/plain; charset=utf-8", msg.as_bytes());
    }
    let mut far = match candidates
        .iter()
        .find_map(|a| TcpStream::connect_timeout(a, Duration::from_secs(5)).ok())
    {
        Some(f) => f,
        None => {
            warn!(%target, tried = ?candidates, "nothing is listening behind a forwarded address");
            let msg = format!("502 nothing is listening on {target}\n");
            return respond(&mut sock, 502, "text/plain; charset=utf-8", msg.as_bytes());
        }
    };
    far.set_nodelay(true)?;
    far.write_all(with_target_host(&head, &target).as_bytes())?;
    far.flush()?;
    crate::remote::pump(sock, far);
    Ok(())
}

/// Turn the network listener on or off. Returns the address used.
/// Put a new token in front of every listener, at once.
///
/// The same slot `/api/reload` writes, reached directly instead of through a
/// loopback request to ourselves. Sockets already open are unaffected — a
/// WebSocket was authenticated when it was upgraded — which is what lets the
/// browser that asked for this be told the new address over the connection it
/// already has, instead of being dropped and left at a sign-in page.
pub fn set_token(fresh: &str) -> Result<(), String> {
    let ctx = CTX.get().ok_or("server is not running yet")?;
    let mut slot = ctx.token.write().map_err(|_| "the token slot is poisoned")?;
    *slot = fresh.to_string();
    Ok(())
}

/// Flip the remote-commands switch. Called by the actor when settings change.
pub fn set_remote_commands(on: bool) {
    REMOTE_COMMANDS.store(on, Ordering::Relaxed);
}

pub fn remote_commands_on() -> bool {
    REMOTE_COMMANDS.load(Ordering::Relaxed)
}

/// The answer when the switch is off. Names the switch: a refusal that does not
/// say how to lift it sends someone reading source code.
fn refuse_remote_commands(sock: &mut TcpStream) -> io::Result<()> {
    respond(
        sock,
        403,
        "text/plain; charset=utf-8",
        b"403 remote commands are turned off on that machine \
(turn them back on there: Settings -> Network access -> Remote commands)\n",
    )
}

pub fn set_lan_access(on: bool, only: &str) -> Result<Option<SocketAddr>, String> {
    let Some(ctx) = CTX.get() else {
        return Err("server is not running yet".into());
    };
    let mut slot = LAN.lock().map_err(|_| "lan listener state is poisoned".to_string())?;

    if let Some(existing) = slot.take() {
        existing.stop.store(true, Ordering::Relaxed);
        // Accept is blocking; one brief connection per socket wakes it so it
        // sees the stop flag and leaves on its own.
        for addr in &existing.addrs {
            let _ = TcpStream::connect_timeout(addr, Duration::from_millis(500));
        }
        info!(addrs = ?existing.addrs, "stopped listening on the local network");
    }
    if !on {
        if let Ok(mut want) = LAN_WANT.lock() {
            *want = None;
        }
        return Ok(None);
    }

    // Every interface, not the one the default route happens to use. A machine
    // with Wi-Fi and a VPN has several addresses and no way to know which one
    // the other side will try; binding a single guess is how "network access:
    // on" came to mean "refused" for everyone on the actual LAN.
    let all = crate::config::lan_ips();
    if let Ok(want) = only.trim().parse::<std::net::IpAddr>() {
        if !all.contains(&want) {
            warn!(%want, "the chosen address is not on this machine; opening all of them");
        }
    }
    let ips = chosen_addrs(all, only);
    // Noted even when there is nothing to open yet: that is the machine that
    // started before its network did.
    if let Ok(mut want) = LAN_WANT.lock() {
        *want = Some((only.to_string(), ips.clone()));
    }
    if ips.is_empty() {
        return Ok(None);
    }

    let stop = Arc::new(AtomicBool::new(false));
    let mut addrs = Vec::new();
    for ip in ips {
        let addr = SocketAddr::new(ip, ctx.cfg.port);
        match TcpListener::bind(addr) {
            Ok(listener) => {
                let ctx = ctx.clone();
                let flag = Arc::clone(&stop);
                thread::spawn(move || accept_loop(listener, ctx, Some(flag)));
                addrs.push(addr);
            }
            // One address refusing to bind is not fatal — an interface can
            // disappear between listing it and opening it.
            Err(e) => warn!(%addr, error = %e, "could not listen on this address"),
        }
    }
    if addrs.is_empty() {
        return Err("no local network address could be opened".into());
    }

    // `lan_ips` sorts the most reachable first, so the head is what the pairing
    // link and `status` should show.
    let shown = addrs[0];
    // Loud in the log: from this second on, the machine is reachable from the network.
    warn!(?addrs, "listening on the local network — reachable from other devices");
    *slot = Some(LanListener { addrs, shown, stop });
    Ok(Some(shown))
}

/// Narrow the addresses to the one that was chosen, if there is one.
///
/// A choice that is not on this machine any more is ignored rather than obeyed:
/// a laptop that moved to another network would otherwise come back listening
/// to nothing — including to the panel that is the only way to fix it. Anything
/// that is not an address at all, the empty string included, means all of them.
fn chosen_addrs(all: Vec<std::net::IpAddr>, only: &str) -> Vec<std::net::IpAddr> {
    match only.trim().parse::<std::net::IpAddr>() {
        Ok(want) if all.contains(&want) => vec![want],
        _ => all,
    }
}

pub fn lan_listening() -> Option<SocketAddr> {
    LAN.lock().ok().and_then(|s| s.as_ref().map(|l| l.shown))
}

/// Every address network access is actually bound to right now.
///
/// The setting says what was asked for; this says what happened. They differ
/// whenever an interface came or went, which is exactly when the panel has
/// something worth showing.
pub fn lan_bound() -> Vec<SocketAddr> {
    LAN.lock().ok().and_then(|s| s.as_ref().map(|l| l.addrs.clone())).unwrap_or_default()
}

fn accept_loop(listener: TcpListener, ctx: ServeCtx, stop: Option<Arc<AtomicBool>>) {
    for conn in listener.incoming() {
        if stop.as_ref().is_some_and(|s| s.load(Ordering::Relaxed)) {
            return;
        }
        let sock = match conn {
            Ok(s) => s,
            Err(e) => {
                warn!(error = %e, "accept failed");
                continue;
            }
        };
        let cfg = Arc::clone(&ctx.cfg);
        let token = Arc::clone(&ctx.token);
        let tx = ctx.tx.clone();
        let started = ctx.started;
        let id = ctx.next_id.fetch_add(1, Ordering::Relaxed);
        thread::spawn(move || {
            if let Err(e) = handle(sock, cfg, token, tx, id, started) {
                debug!(error = %e, "connection finished");
            }
        });
    }
}

fn handle(
    sock: TcpStream,
    cfg: Arc<Config>,
    token: SharedToken,
    tx: Sender<Cmd>,
    id: u64,
    started: Instant,
) -> io::Result<()> {
    sock.set_nodelay(true)?;
    let mut sock = sock;
    let head = read_head(&mut sock)?;
    let req = Request::parse(&head).ok_or_else(|| io::Error::other("malformed request head"))?;
    let secret = token.read().map(|t| t.clone()).unwrap_or_default();

    // The token is checked before anything else — never upgrade first and check
    // after. Static assets cannot carry a token from localStorage (a <script>
    // tag has no way to add one), so a cookie carries it after coming in once
    // through /?token=…
    let from_query = req.query_param("token");
    let authed = token_ok(&secret, from_query.as_deref())
        || token_ok(&secret, req.cookie("sh_token").as_deref());
    // The one exception: what installing the app needs. On Android the app is
    // built by Google's WebAPK server, which fetches the manifest's icons itself,
    // with no cookie — behind the token it got a 401, and Chrome fell back to a
    // plain shortcut that opens a new tab every time it is tapped. A name, a
    // colour and a picture; nothing in them is anyone's to keep.
    if !authed && is_public_asset(&req.path) {
        return serve_static(&mut sock, &req, false, &secret);
    }
    if !authed {
        // A browser that typed the address without a token gets an input box, not
        // one line of text. The status stays 401 — only the shape of the answer
        // changes, and only for page requests.
        if wants_html(&req) {
            return respond_with(
                &mut sock,
                401,
                "text/html; charset=utf-8",
                signin_page(&req.path).as_bytes(),
                &frame_ancestors(),
            );
        }
        return respond(&mut sock, 401, "text/plain; charset=utf-8", b"401 invalid token\n");
    }
    let set_cookie = from_query.is_some();

    // The one route that carries a body. It is read here, before routing,
    // because both the local handler and the relay need it — and because the
    // bytes are sitting on the socket either way: leaving them there would
    // desynchronise anything that read from it next.
    // `/api/term/spawn`'s body is optional — only `--env` ever sends one —
    // so a missing (or zero) Content-Length means "no env", not an error.
    // Every existing caller of this route sends neither header nor body, and
    // must keep working exactly as before.
    let spawn_body_len = req.header("content-length").and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(0);
    let put_body = if req.path == "/api/put"
        || req.path == "/api/transcribe"
        || req.path == "/api/term/send"
        || (req.path == "/api/term/spawn" && spawn_body_len > 0)
    {
        match read_body(&mut sock, &req) {
            Ok(b) => b,
            Err(message) => {
                return respond(&mut sock, 400, "text/plain; charset=utf-8", message.as_bytes());
            }
        }
    } else {
        Vec::new()
    };

    // `via` redirects this request to another paired machine. Only registered
    // names are served: if a free address were accepted, this daemon would turn
    // into an open proxy for anyone holding the token.
    if let Some(name) = req.query_param("via") {
        let Some(r) = ask_remote(&tx, &name) else {
            return respond(
                &mut sock,
                404,
                "text/plain; charset=utf-8",
                format!("404 no paired machine called `{name}`\n").as_bytes(),
            );
        };
        return match req.path.as_str() {
            "/ws" => relay_ws(sock, req, r),
            "/api/status" => relay_status(&mut sock, &r),
            "/api/file" => relay_file(&mut sock, &req, &r),
            "/api/exec" => relay_exec(&mut sock, &req, &r),
            "/api/put" => relay_put(&mut sock, &req, &r, put_body),
            "/api/term/ls" => relay_term_ls(&mut sock, &req, &r),
            "/api/term/spawn" => relay_term_spawn(&mut sock, &req, &r, put_body),
            "/api/term/send" => relay_term_send(&mut sock, &req, &r, put_body),
            "/api/term/capture" => relay_term_capture(&mut sock, &req, &r),
            other => respond(
                &mut sock,
                404,
                "text/plain; charset=utf-8",
                format!("404 {other} cannot be reached through another machine\n").as_bytes(),
            ),
        };
    }

    match req.path.as_str() {
        "/ws" => upgrade(sock, req, tx, id, drop_limit(&cfg)),
        "/api/status" => api_status(&mut sock, &cfg, &tx, started),
        "/api/stop" => api_stop(&mut sock, &req, &tx),
        "/api/reload" => api_reload(&mut sock, &token),
        "/api/file" => api_file(&mut sock, &req),
        "/api/exec" => api_exec(&mut sock, &req),
        "/api/put" => api_put(&mut sock, &req, put_body),
        "/api/term/ls" => api_term_ls(&mut sock, &tx),
        "/api/term/spawn" => api_term_spawn(&mut sock, &req, &tx, put_body),
        "/api/term/send" => api_term_send(&mut sock, &req, &tx, put_body),
        "/api/term/capture" => api_term_capture(&mut sock, &req, &tx),
        "/api/show" => api_show(&mut sock, &req, &tx),
        "/api/transcribe" => api_transcribe(&mut sock, put_body),
        "/api/signout" => api_signout(&mut sock),
        _ => serve_static(&mut sock, &req, set_cookie, &secret),
    }
}

/// Ask the actor for a remote entry — it holds the live config. The config at
/// this layer is only a snapshot from start-up, and is already stale the moment
/// a new machine is paired.
fn ask_remote(tx: &Sender<Cmd>, name: &str) -> Option<crate::config::Remote> {
    let (reply, wait) = bounded(1);
    tx.send(Cmd::Remote { name: name.to_string(), reply }).ok()?;
    wait.recv_timeout(Duration::from_secs(3)).ok().flatten()
}

/// Forward a WebSocket to another machine's daemon, byte by byte.
///
/// No frame is interpreted here: what passes through is the protocol that
/// already exists, and that is exactly why not one line of the actor had to
/// change. Backpressure comes free too — a relay that cannot keep writing makes
/// TCP hold back the far side by itself.
/// Which open page a socket comes from: `page=` on `/ws`, a random id the page
/// picks once per load (see `Cmd::ClientUp`). Anything that does not look like
/// one is ignored, and the socket is then simply not tied to a page.
fn page_id(req: &Request) -> Option<String> {
    req.query_param("page")
        .filter(|p| (8..=64).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphanumeric()))
}

fn relay_ws(sock: TcpStream, req: Request, r: crate::config::Remote) -> io::Result<()> {
    let Some(key) = req.header("sec-websocket-key") else {
        return respond(&mut { sock }, 400, "text/plain", b"400 not a websocket handshake\n");
    };

    // Connect to the far side first; if that fails, the client can still be told
    // over plain HTTP instead of getting a connection that dies suddenly.
    let far = match crate::remote::dial_ws(&r, page_id(&req).as_deref()) {
        Ok(f) => {
            if let Ok(mut down) = UNREACHABLE.lock() {
                if let Some(i) = down.iter().position(|n| *n == r.name) {
                    down.swap_remove(i);
                    info!(remote = %r.name, "the paired machine answers again");
                }
            }
            f
        }
        Err(e) => {
            if let Ok(mut down) = UNREACHABLE.lock() {
                if !down.contains(&r.name) {
                    down.push(r.name.clone());
                    warn!(remote = %r.name, error = %e, "could not reach the paired machine; not said again until it answers");
                }
            }
            let mut sock = sock;
            return respond(&mut sock, 502, "text/plain; charset=utf-8", e.as_bytes());
        }
    };

    let mut sock = sock;
    let accept = derive_accept_key(key.as_bytes());
    sock.write_all(
        format!(
            "HTTP/1.1 101 Switching Protocols\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Accept: {accept}\r\n\r\n"
        )
        .as_bytes(),
    )?;
    sock.flush()?;

    info!(remote = %r.name, addr = %r.addr, "relaying a session");
    crate::remote::pump(sock, far);
    info!(remote = %r.name, "relayed session ended");
    Ok(())
}

/// Forward `GET /api/file` to another machine. The file panel uses it for images,
/// so what comes back is raw bytes along with their type.
fn relay_file(sock: &mut TcpStream, req: &Request, r: &crate::config::Remote) -> io::Result<()> {
    let Some(path) = req.query_param("path") else {
        return respond(sock, 400, "text/plain; charset=utf-8", b"400 missing path\n");
    };
    let url = format!(
        "/api/file?token={}&path={}",
        r.token,
        crate::remote::percent_encode(&path),
    );
    match crate::remote::http_get(&crate::remote::Peer::of(r), &url) {
        Ok(body) => serve_file_bytes(sock, req, &path, &body, ""),
        Err(e) => respond(sock, 502, "text/plain; charset=utf-8", e.as_bytes()),
    }
}

/// Forward a command to another machine and hand its answer straight back.
///
/// The answer is passed through untouched, JSON and all — including the far
/// side's 403 when its own switch is off, which is the message that should
/// reach whoever asked, not one this machine invented.
///
/// The deadline given to the far side is the caller's, plus a margin: this hop
/// must not give up while the machine actually doing the work is still working.
fn relay_exec(sock: &mut TcpStream, req: &Request, r: &crate::config::Remote) -> io::Result<()> {
    let Some(command) = req.query_param("cmd") else {
        return respond(sock, 400, "text/plain; charset=utf-8", b"400 missing cmd\n");
    };
    let asked = req.query_param("timeout").and_then(|t| t.parse::<u64>().ok());
    let wait = crate::exec::clamp_timeout(asked) + Duration::from_secs(15);

    let mut url = format!(
        "/api/exec?token={}&cmd={}",
        r.token,
        crate::remote::percent_encode(&command),
    );
    if let Some(cwd) = req.query_param("cwd") {
        url.push_str(&format!("&cwd={}", crate::remote::percent_encode(&cwd)));
    }
    if let Some(t) = asked {
        url.push_str(&format!("&timeout={t}"));
    }
    match crate::remote::http_get_slow(&crate::remote::Peer::of(r), &url, wait) {
        Ok(body) => respond(sock, 200, "application/json", &body),
        Err(e) => respond(sock, 502, "text/plain; charset=utf-8", e.as_bytes()),
    }
}

/// Forward a file's bytes to another machine.
fn relay_put(
    sock: &mut TcpStream,
    req: &Request,
    r: &crate::config::Remote,
    body: Vec<u8>,
) -> io::Result<()> {
    let Some(path) = req.query_param("path") else {
        return respond(sock, 400, "text/plain; charset=utf-8", b"400 missing path\n");
    };
    let url = format!(
        "/api/put?token={}&path={}",
        r.token,
        crate::remote::percent_encode(&path),
    );
    match crate::remote::http_put(&crate::remote::Peer::of(r), &url, &body) {
        Ok(answer) => respond(sock, 200, "application/json", &answer),
        Err(e) => respond(sock, 502, "text/plain; charset=utf-8", e.as_bytes()),
    }
}

/// One file's bytes, with its type — and, for HTML, a leash.
///
/// `/api/file` serves whatever is on disk, and the file panel now offers HTML
/// rendered in a tab. A page served plain would run on the daemon's own
/// origin, where the `sh_token` cookie rides along on every request it makes —
/// including a WebSocket to `/ws`, which is a shell. An agent writes these
/// files, so that is a real path from "generated a report" to "drove the
/// terminal". `sandbox` without `allow-same-origin` puts the document in an
/// opaque origin instead: its scripts run, its cookies do not exist.
///
/// A `Range` header is answered with that part alone. Safari on a phone asks
/// for the first two bytes of a sound before anything else and plays nothing
/// unless a 206 comes back; every browser needs it to seek.
fn serve_file_bytes(sock: &mut TcpStream, req: &Request, path: &str, body: &[u8], cache: &str) -> io::Result<()> {
    // Markdown as a page to read (`render=md`, from the file panel's menu).
    // Done here, where a paired machine's file passes too, so the far side
    // needs no newer daemon. A tighter leash than an HTML file gets: markdown
    // may carry raw HTML, and a page that is only read needs no scripts.
    if req.query_param("render").as_deref() == Some("md") {
        let page = markdown_page(path, &String::from_utf8_lossy(body));
        return respond_with(
            sock,
            200,
            "text/html; charset=utf-8",
            page.as_bytes(),
            "Content-Security-Policy: sandbox allow-popups\r\n",
        );
    }
    let ctype = mime_of(path);
    let csp = if ctype.starts_with("text/html") {
        "Content-Security-Policy: sandbox allow-scripts allow-modals allow-popups
"
    } else {
        ""
    };
    let ranges = "Accept-Ranges: bytes\r\n";
    match req.header("range").map(|h| byte_range(h, body.len())) {
        None => respond_with(sock, 200, ctype, body, &format!("{csp}{cache}{ranges}")),
        Some(Some((from, to))) => respond_with(
            sock,
            206,
            ctype,
            &body[from..=to],
            &format!("{csp}{cache}{ranges}Content-Range: bytes {from}-{to}/{}\r\n", body.len()),
        ),
        Some(None) => respond_with(
            sock,
            416,
            "text/plain; charset=utf-8",
            b"416 range not satisfiable\n",
            &format!("Content-Range: bytes */{}\r\n", body.len()),
        ),
    }
}

/// A markdown file as an HTML page: tables, task lists, strikethrough and
/// footnotes as GitHub writes them, in the reader's light or dark.
fn markdown_page(path: &str, text: &str) -> String {
    use pulldown_cmark::{html, Options, Parser};
    let opts = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES;
    let mut body = String::with_capacity(text.len() * 3 / 2);
    html::push_html(&mut body, Parser::new_ext(text, opts));
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let title = name.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
<meta name=\"color-scheme\" content=\"light dark\"><title>{title}</title><style>{MARKDOWN_CSS}</style></head>\
<body>{body}</body></html>"
    )
}

const MARKDOWN_CSS: &str = "\
body{max-width:820px;margin:0 auto;padding:24px 18px 64px;font:16px/1.6 system-ui,-apple-system,Segoe UI,sans-serif;overflow-wrap:break-word}\
h1,h2{border-bottom:1px solid #8884;padding-bottom:.3em}h1,h2,h3,h4{line-height:1.25;margin:1.5em 0 .6em}\
a{color:#2f6feb}img{max-width:100%}hr{border:0;border-top:1px solid #8884}\
code,pre{font:13.5px/1.5 ui-monospace,Consolas,Menlo,monospace}code{background:#8882;padding:.15em .35em;border-radius:4px}\
pre{background:#8882;padding:12px 14px;border-radius:6px;overflow:auto}pre code{background:none;padding:0}\
blockquote{margin:0;padding:0 1em;border-left:4px solid #8886;opacity:.85}\
table{border-collapse:collapse;display:block;overflow:auto}th,td{border:1px solid #8886;padding:6px 12px}th{background:#8882}\
li>input{margin-right:.5em}";

/// The first and last byte a `Range` header asks for, of `len` bytes:
/// `bytes=a-b`, `bytes=a-` or `bytes=-n` (the last n). One range only.
fn byte_range(header: &str, len: usize) -> Option<(usize, usize)> {
    let (from, to) = header.trim().strip_prefix("bytes=")?.split_once('-')?;
    let last = len.checked_sub(1)?;
    let (from, to) = match (from.trim(), to.trim()) {
        ("", n) => (len.saturating_sub(n.parse().ok().filter(|n| *n > 0)?), last),
        (a, "") => (a.parse().ok()?, last),
        (a, b) => (a.parse().ok()?, b.parse::<usize>().ok()?.min(last)),
    };
    (from <= to).then_some((from, to))
}

/// Re-read the config from disk and adopt its token. Called by `token rotate`
/// with the old token, so rotating never forces the daemon to stop.
fn api_reload(sock: &mut TcpStream, token: &SharedToken) -> io::Result<()> {
    let fresh = match crate::config::load_or_create() {
        Ok(c) => c,
        Err(e) => {
            warn!(error = %e, "could not reload config");
            return respond(sock, 500, "text/plain; charset=utf-8", b"could not read config\n");
        }
    };
    if let Ok(mut t) = token.write() {
        *t = fresh.token;
    }
    info!("token reloaded from config");
    respond(sock, 200, "application/json", br#"{"reloaded":true}"#)
}

/// The raw bytes of a file, for `<img src>` in the file panel.
///
/// Deliberately over plain HTTP rather than the WebSocket: the browser can cache
/// it, and the bytes do not swell by a third as base64 inside JSON. The token
/// was already checked before routing, exactly like any other asset.
fn api_file(sock: &mut TcpStream, req: &Request) -> io::Result<()> {
    let Some(raw) = req.query_param("path") else {
        return respond(sock, 400, "text/plain; charset=utf-8", b"400 missing path\n");
    };
    let path = crate::browse::normalize(&raw);
    let meta = match std::fs::metadata(&path) {
        Ok(m) if m.is_file() => m,
        _ => return respond(sock, 404, "text/plain; charset=utf-8", b"404 not a file
"),
    };
    // A ceiling so one request cannot pull a 4 GB file into memory.
    if meta.len() > MAX_INLINE {
        return respond(sock, 413, "text/plain; charset=utf-8", b"413 file too large\n");
    }
    let body = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            warn!(path = %path.display(), error = %e, "could not read file for /api/file");
            return respond(sock, 500, "text/plain; charset=utf-8", b"500 cannot read\n");
        }
    };
    // `v` names one version of the file (its modified time, put there by the
    // page): that exact URL never changes content, so it is kept for good —
    // the sidebar's project icons are fetched once, not on every load.
    // `private`: it came with the login cookie.
    let cache = if req.query_param("v").is_some() {
        "Cache-Control: private, max-age=31536000, immutable\r\n"
    } else {
        ""
    };
    serve_file_bytes(sock, req, &path.to_string_lossy(), &body, cache)
}

/// Run a command here and answer with everything it said.
///
/// A GET with the command in the query rather than a POST with a body, because
/// `Request::parse` throws the verb away and nothing in this server has ever
/// read a request body — `percent_encode` already carries Windows paths and
/// tokens through query strings, and a command is no stranger. The head is
/// capped at 16 KB (`MAX_HEAD`), which is thousands of characters of command;
/// anything longer belongs in a script file pushed first.
fn api_exec(sock: &mut TcpStream, req: &Request) -> io::Result<()> {
    if !remote_commands_on() {
        return refuse_remote_commands(sock);
    }
    let Some(command) = req.query_param("cmd") else {
        return respond(sock, 400, "text/plain; charset=utf-8", b"400 missing cmd\n");
    };
    let cwd = req.query_param("cwd").unwrap_or_default();
    let timeout =
        crate::exec::clamp_timeout(req.query_param("timeout").and_then(|t| t.parse::<u64>().ok()));

    let started = Instant::now();
    let out = match crate::exec::run(&command, &cwd, timeout) {
        Ok(o) => o,
        Err(message) => {
            warn!(cmd = %command, error = %message, "a remote command could not start");
            let body = serde_json::json!({ "error": message }).to_string();
            return respond(sock, 400, "application/json", body.as_bytes());
        }
    };
    // The audit line. A command that ran here on somebody else's say-so is
    // exactly the thing that should be findable afterwards.
    info!(
        cmd = %command,
        cwd = %if cwd.is_empty() { "~".to_string() } else { cwd.clone() },
        code = out.code,
        ms = started.elapsed().as_millis() as u64,
        timed_out = out.timed_out,
        "ran a command asked for from elsewhere"
    );

    let body = serde_json::json!({
        "code": out.code,
        "stdout": out.stdout,
        "stderr": out.stderr,
        "truncated": out.truncated,
        "timed_out": out.timed_out,
    })
    .to_string();
    respond(sock, 200, "application/json", body.as_bytes())
}

/// Write a file here, from the bytes that came with the request.
///
/// `/api/file` reads; this is the other direction, and it is what makes "send
/// the source over and build it there" possible without a share or an ssh key.
/// Deliberately not `files::write`: that one refuses to create a file, which is
/// the editor's guard against saving into a typo. This contract is the reverse —
/// a build directory that does not exist yet is the normal case.
fn api_put(sock: &mut TcpStream, req: &Request, body: Vec<u8>) -> io::Result<()> {
    if !remote_commands_on() {
        return refuse_remote_commands(sock);
    }
    let Some(raw) = req.query_param("path") else {
        return respond(sock, 400, "text/plain; charset=utf-8", b"400 missing path\n");
    };
    let path = crate::browse::normalize(&raw);
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            warn!(path = %path.display(), error = %e, "could not make the folder for /api/put");
            return respond(
                sock,
                500,
                "text/plain; charset=utf-8",
                b"500 cannot make the folder\n",
            );
        }
    }
    let bytes = body.len();
    if let Err(e) = std::fs::write(&path, &body) {
        warn!(path = %path.display(), error = %e, "could not write a file for /api/put");
        return respond(sock, 500, "text/plain; charset=utf-8", b"500 cannot write\n");
    }
    info!(path = %path.display(), bytes, "wrote a file sent from elsewhere");
    let answer = serde_json::json!({ "path": path.to_string_lossy(), "bytes": bytes }).to_string();
    respond(sock, 200, "application/json", answer.as_bytes())
}

// ------------------------------------------------------- scripted control
//
// `sessionhubd ls/spawn/send/capture` (main.rs). Same shape as `api_exec`/
// `api_put` above — a oneshot reply channel into the actor, same
// `remote_commands_on()` gate on anything that changes state, same
// `relay_*` sibling per route so `--on` keeps working.

/// `id=` or `name=` from the query string, as the actor's own `TermTarget`.
fn term_target(req: &Request) -> Result<TermTarget, &'static str> {
    if let Some(id) = req.query_param("id") {
        return id.parse().map(TermTarget::Id).map_err(|_| "400 id must be a number\n");
    }
    if let Some(name) = req.query_param("name") {
        return Ok(TermTarget::Name(name));
    }
    Err("400 missing id or name\n")
}

/// Every live terminal, the same shape a WebSocket client already gets in
/// `State`. Read-only, so unlike `spawn`/`send` below it is never gated by
/// `remote_commands_on()` — the same tier as `/api/file`.
fn api_term_ls(sock: &mut TcpStream, tx: &Sender<Cmd>) -> io::Result<()> {
    let (reply, wait) = bounded(1);
    if tx.send(Cmd::TermList { reply }).is_err() {
        return respond(sock, 500, "text/plain; charset=utf-8", b"actor is gone\n");
    }
    let list = wait.recv_timeout(Duration::from_secs(3)).unwrap_or_default();
    let body = serde_json::to_string(&list).unwrap_or_else(|_| "[]".into());
    respond(sock, 200, "application/json", body.as_bytes())
}

/// Start a terminal the way the browser's own "New" button does, minus the
/// viewport a script does not have. Shows up in every open browser tab the
/// instant it exists, same as any other spawn — see `Cmd::TermSpawn`.
fn api_term_spawn(
    sock: &mut TcpStream,
    req: &Request,
    tx: &Sender<Cmd>,
    body: Vec<u8>,
) -> io::Result<()> {
    if !remote_commands_on() {
        return refuse_remote_commands(sock);
    }
    let Some(project) = req.query_param("project") else {
        return respond(sock, 400, "text/plain; charset=utf-8", b"400 missing project\n");
    };
    let Some(agent) = req.query_param("agent") else {
        return respond(sock, 400, "text/plain; charset=utf-8", b"400 missing agent\n");
    };
    let resume = req.query_param("resume");
    let name = req.query_param("name");
    let parent = req.query_param("parent").and_then(|p| p.parse::<u32>().ok());
    // The only field this body ever carries. Never in the query string —
    // env values are the whole reason this route accepts a body at all; a
    // secret in a URL can end up in a log line or a proxy's own access log.
    let env: BTreeMap<String, String> = if body.is_empty() {
        BTreeMap::new()
    } else {
        #[derive(serde::Deserialize)]
        struct SpawnBody {
            #[serde(default)]
            env: BTreeMap<String, String>,
        }
        match serde_json::from_slice::<SpawnBody>(&body) {
            Ok(b) => b.env,
            Err(e) => {
                return respond(
                    sock,
                    400,
                    "text/plain; charset=utf-8",
                    format!("400 bad request body: {e}\n").as_bytes(),
                );
            }
        }
    };
    let env_names = env.keys().cloned().collect::<Vec<_>>().join(",");
    let (reply, wait) = bounded(1);
    if tx
        .send(Cmd::TermSpawn {
            project: project.clone(),
            agent: agent.clone(),
            resume,
            name,
            parent,
            env,
            reply,
        })
        .is_err()
    {
        return respond(sock, 500, "text/plain; charset=utf-8", b"actor is gone\n");
    }
    match wait.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(tid)) => {
            // Names only, never values — see the module doc on why a secret
            // must never reach a log line.
            info!(
                terminal = tid, %project, %agent,
                %env_names,
                "spawned a terminal from a script"
            );
            let body = serde_json::json!({ "id": tid }).to_string();
            respond(sock, 200, "application/json", body.as_bytes())
        }
        Ok(Err((code, message))) => {
            warn!(%project, %agent, %message, "scripted spawn failed");
            let body = serde_json::json!({ "error": message, "code": code }).to_string();
            respond(sock, 400, "application/json", body.as_bytes())
        }
        Err(_) => {
            respond(sock, 504, "text/plain; charset=utf-8", b"504 the daemon did not answer in time\n")
        }
    }
}

/// Write bytes into a terminal's stdin — a keystroke, a paste, a script's
/// `send`, all the same write underneath. The body is the raw text; how it is
/// framed (bracketed paste, a trailing Enter, a key name) is `sessionhubd
/// send`'s job, not this endpoint's — it just delivers whatever bytes it was
/// handed.
fn api_term_send(
    sock: &mut TcpStream,
    req: &Request,
    tx: &Sender<Cmd>,
    body: Vec<u8>,
) -> io::Result<()> {
    if !remote_commands_on() {
        return refuse_remote_commands(sock);
    }
    let target = match term_target(req) {
        Ok(t) => t,
        Err(msg) => return respond(sock, 400, "text/plain; charset=utf-8", msg.as_bytes()),
    };
    let from = req.query_param("from");
    let bytes = body.len();
    // A capped preview, not the whole payload, in the audit line: this can be
    // a whole task.md, and logging megabytes on every send would be its own
    // problem. Enough to recognise what was sent, not to reproduce it.
    const PREVIEW_MAX: usize = 200;
    let preview = String::from_utf8_lossy(&body[..bytes.min(PREVIEW_MAX)]).replace('\n', "\\n");
    let (reply, wait) = bounded(1);
    if tx.send(Cmd::TermSend { target, data: body, reply }).is_err() {
        return respond(sock, 500, "text/plain; charset=utf-8", b"actor is gone\n");
    }
    match wait.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(tid)) => {
            info!(
                terminal = tid,
                from = from.as_deref().unwrap_or(""),
                bytes,
                preview = %preview,
                "sent input from a script"
            );
            let body = serde_json::json!({ "id": tid, "bytes": bytes }).to_string();
            respond(sock, 200, "application/json", body.as_bytes())
        }
        Ok(Err(message)) => {
            respond(sock, 404, "text/plain; charset=utf-8", format!("404 {message}\n").as_bytes())
        }
        Err(_) => {
            respond(sock, 504, "text/plain; charset=utf-8", b"504 the daemon did not answer in time\n")
        }
    }
}

/// A terminal's raw scrollback. Deliberately not built on `Attach` — that one
/// renegotiates the PTY to the smallest size among all its viewers, and a
/// script reading the screen must never be the thing that shrinks it out from
/// under someone actually looking at it in the browser. Read-only, so not
/// gated by `remote_commands_on()`, same tier as `/api/file`.
fn api_term_capture(sock: &mut TcpStream, req: &Request, tx: &Sender<Cmd>) -> io::Result<()> {
    let target = match term_target(req) {
        Ok(t) => t,
        Err(msg) => return respond(sock, 400, "text/plain; charset=utf-8", msg.as_bytes()),
    };
    let (reply, wait) = bounded(1);
    if tx.send(Cmd::TermCapture { target, reply }).is_err() {
        return respond(sock, 500, "text/plain; charset=utf-8", b"actor is gone\n");
    }
    match wait.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(bytes)) => respond(sock, 200, "application/octet-stream", &bytes),
        Ok(Err(message)) => {
            respond(sock, 404, "text/plain; charset=utf-8", format!("404 {message}\n").as_bytes())
        }
        Err(_) => {
            respond(sock, 504, "text/plain; charset=utf-8", b"504 the daemon did not answer in time\n")
        }
    }
}

/// `sessionhubd show`: point the browsers at a file or folder. Only moves what
/// is on screen — nothing on disk — so it is not gated by Remote commands.
fn api_show(sock: &mut TcpStream, req: &Request, tx: &Sender<Cmd>) -> io::Result<()> {
    let Some(path) = req.query_param("path").filter(|p| !p.is_empty()) else {
        return respond(sock, 400, "text/plain; charset=utf-8", b"400 missing path
");
    };
    let dir = req.query_param("dir").as_deref() == Some("1");
    let terminal = req.query_param("terminal").and_then(|t| t.parse().ok());
    let (reply, wait) = bounded(1);
    if tx.send(Cmd::Show { path, dir, terminal, reply }).is_err() {
        return respond(sock, 500, "text/plain; charset=utf-8", b"actor is gone
");
    }
    let n = wait.recv_timeout(Duration::from_secs(3)).unwrap_or(0);
    respond(sock, 200, "text/plain; charset=utf-8", format!("{n}
").as_bytes())
}

/// Forward a status check to another machine — used by `sessionhubd spawn
/// --env --on NAME` to ask the machine that will actually create the
/// terminal whether it understands `--env`, before sending it anything.
fn relay_status(sock: &mut TcpStream, r: &crate::config::Remote) -> io::Result<()> {
    let url = format!("/api/status?token={}", r.token);
    match crate::remote::http_get(&crate::remote::Peer::of(r), &url) {
        Ok(body) => respond(sock, 200, "application/json", &body),
        Err(e) => respond(sock, 502, "text/plain; charset=utf-8", e.as_bytes()),
    }
}

fn relay_term_ls(sock: &mut TcpStream, _req: &Request, r: &crate::config::Remote) -> io::Result<()> {
    let url = format!("/api/term/ls?token={}", r.token);
    match crate::remote::http_get(&crate::remote::Peer::of(r), &url) {
        Ok(body) => respond(sock, 200, "application/json", &body),
        Err(e) => respond(sock, 502, "text/plain; charset=utf-8", e.as_bytes()),
    }
}

/// Forward a spawn request to another machine. `body` (empty unless `--env`
/// was used) is forwarded exactly as received — the remote daemon is the one
/// that parses and validates it, since it is the one that will actually run
/// the process with it.
fn relay_term_spawn(
    sock: &mut TcpStream,
    req: &Request,
    r: &crate::config::Remote,
    body: Vec<u8>,
) -> io::Result<()> {
    let Some(project) = req.query_param("project") else {
        return respond(sock, 400, "text/plain; charset=utf-8", b"400 missing project\n");
    };
    let Some(agent) = req.query_param("agent") else {
        return respond(sock, 400, "text/plain; charset=utf-8", b"400 missing agent\n");
    };
    let mut url = format!(
        "/api/term/spawn?token={}&project={}&agent={}",
        r.token,
        crate::remote::percent_encode(&project),
        crate::remote::percent_encode(&agent),
    );
    if let Some(resume) = req.query_param("resume") {
        url.push_str(&format!("&resume={}", crate::remote::percent_encode(&resume)));
    }
    if let Some(name) = req.query_param("name") {
        url.push_str(&format!("&name={}", crate::remote::percent_encode(&name)));
    }
    match crate::remote::http_put(&crate::remote::Peer::of(r), &url, &body) {
        Ok(body) => respond(sock, 200, "application/json", &body),
        Err(e) => respond(sock, 502, "text/plain; charset=utf-8", e.as_bytes()),
    }
}

/// Forward input to a terminal on another machine.
fn relay_term_send(
    sock: &mut TcpStream,
    req: &Request,
    r: &crate::config::Remote,
    body: Vec<u8>,
) -> io::Result<()> {
    let mut url = format!("/api/term/send?token={}", r.token);
    if let Some(id) = req.query_param("id") {
        url.push_str(&format!("&id={}", crate::remote::percent_encode(&id)));
    }
    if let Some(name) = req.query_param("name") {
        url.push_str(&format!("&name={}", crate::remote::percent_encode(&name)));
    }
    if let Some(from) = req.query_param("from") {
        url.push_str(&format!("&from={}", crate::remote::percent_encode(&from)));
    }
    match crate::remote::http_put(&crate::remote::Peer::of(r), &url, &body) {
        Ok(answer) => respond(sock, 200, "application/json", &answer),
        Err(e) => respond(sock, 502, "text/plain; charset=utf-8", e.as_bytes()),
    }
}

/// Forward a capture request to another machine.
fn relay_term_capture(
    sock: &mut TcpStream,
    req: &Request,
    r: &crate::config::Remote,
) -> io::Result<()> {
    let mut url = format!("/api/term/capture?token={}", r.token);
    if let Some(id) = req.query_param("id") {
        url.push_str(&format!("&id={}", crate::remote::percent_encode(&id)));
    }
    if let Some(name) = req.query_param("name") {
        url.push_str(&format!("&name={}", crate::remote::percent_encode(&name)));
    }
    match crate::remote::http_get(&crate::remote::Peer::of(r), &url) {
        Ok(body) => respond(sock, 200, "application/octet-stream", &body),
        Err(e) => respond(sock, 502, "text/plain; charset=utf-8", e.as_bytes()),
    }
}

/// The model that turns speech into text, by its OpenRouter name.
const VOICE_MODEL: &str = "google/gemini-3.1-flash-lite";

/// Speech to text: the body is a WAV recording in base64, the answer is what
/// was said in it.
///
/// The recording goes to OpenRouter under the key pi uses
/// (`OPENROUTER_API_KEY`, read from this daemon's environment) — pi itself
/// cannot carry audio, it hands a sound file to the model as text. Nothing is
/// kept: the request lives in a file only for as long as curl reads it.
fn api_transcribe(sock: &mut TcpStream, body: Vec<u8>) -> io::Result<()> {
    let plain = "text/plain; charset=utf-8";
    let Ok(key) = std::env::var("OPENROUTER_API_KEY") else {
        return respond(sock, 503, plain, b"OPENROUTER_API_KEY is not set where sessionhub runs\n");
    };
    let Ok(wav) = String::from_utf8(body) else {
        return respond(sock, 400, plain, b"400 the recording must be base64\n");
    };
    let ask = serde_json::json!({
        "model": VOICE_MODEL,
        "max_tokens": 1000,
        "messages": [{ "role": "user", "content": [
            { "type": "text", "text": "Transcribe the speech in this recording, in the language \
                it is spoken in. Reply with the words only. If nobody speaks, reply with nothing." },
            { "type": "input_audio", "input_audio": { "data": wav.trim(), "format": "wav" } },
        ]}],
    });
    match ask_openrouter(&key, &ask.to_string()).and_then(|out| said(&out)) {
        Ok(text) => respond(sock, 200, plain, text.as_bytes()),
        Err(e) => {
            warn!(error = %e, "speech could not be turned into text");
            respond(sock, 502, plain, e.as_bytes())
        }
    }
}

/// One request to OpenRouter, through curl like every other outbound call
/// here. The key goes in on curl's stdin, not its arguments, where any
/// process on the machine could read it.
fn ask_openrouter(key: &str, ask: &str) -> Result<Vec<u8>, String> {
    static N: AtomicU64 = AtomicU64::new(0);
    let file = crate::config::home()
        .join(format!("say-{}-{}.json", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    std::fs::write(&file, ask).map_err(|e| format!("could not write the request: {e}"))?;
    let out = (|| {
        let mut child = crate::pty::quiet_command(crate::pty::curl_path())
            .args(["-sS", "--max-time", "60", "-K", "-", "-H", "Content-Type: application/json"])
            .arg("--data-binary")
            .arg(format!("@{}", file.display()))
            .arg("https://openrouter.ai/api/v1/chat/completions")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("could not run curl: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = writeln!(stdin, "header = \"Authorization: Bearer {key}\"");
        }
        let out = child.wait_with_output().map_err(|e| format!("curl did not finish: {e}"))?;
        if !out.status.success() {
            return Err(format!("OpenRouter was not reached: {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
        Ok(out.stdout)
    })();
    let _ = std::fs::remove_file(&file);
    out
}

/// The text in a chat completion, or the reason there is none.
fn said(answer: &[u8]) -> Result<String, String> {
    let v: serde_json::Value =
        serde_json::from_slice(answer).map_err(|e| format!("OpenRouter answered something else: {e}"))?;
    if let Some(text) = v["choices"][0]["message"]["content"].as_str() {
        return Ok(text.trim().to_string());
    }
    Err(v["error"]["message"].as_str().unwrap_or("OpenRouter gave no text").to_string())
}

/// The bytes after the head. `read_head` stops at the blank line, so whatever
/// follows is still on the socket, waiting.
fn read_body(sock: &mut TcpStream, req: &Request) -> Result<Vec<u8>, String> {
    let len: usize = req
        .header("content-length")
        .and_then(|v| v.trim().parse().ok())
        .ok_or_else(|| "411 length required\n".to_string())?;
    if len as u64 > MAX_INLINE {
        return Err("413 file too large\n".to_string());
    }
    let mut body = vec![0u8; len];
    sock.read_exact(&mut body).map_err(|e| format!("400 body ended early: {e}\n"))?;
    Ok(body)
}

/// The limit for `/api/file`. Large enough for screenshots and assets, small
/// enough that it is not used to pull video files.
const MAX_INLINE: u64 = 25 * 1024 * 1024;

// ----------------------------------------------------------------- control

fn api_status(
    sock: &mut TcpStream,
    cfg: &Config,
    tx: &Sender<Cmd>,
    started: Instant,
) -> io::Result<()> {
    let (reply, wait) = bounded(1);
    if tx.send(Cmd::Stats { reply }).is_err() {
        return respond(sock, 500, "text/plain", b"actor is gone\n");
    }
    // If the actor is stalling, do not leave the caller hanging.
    let (alive, total) = wait
        .recv_timeout(Duration::from_secs(3))
        .unwrap_or((0, 0));

    let body = serde_json::json!({
        "pid": std::process::id(),
        "port": cfg.port,
        "uptime_secs": started.elapsed().as_secs(),
        "terminals_alive": alive,
        "terminals_total": total,
        // Used by another machine before pairing. A version mismatch surfaces
        // here — not later as a parse error mid-upgrade, which would not say
        // which side needs updating.
        "protocol": crate::remote::PROTOCOL,
        "version": env!("CARGO_PKG_VERSION"),
        // Whether `sessionhubd spawn --env` will be honoured here — checked by
        // the CLI before it ever sends one, local or through `--on`, so a
        // daemon too old to apply it is refused up front rather than starting
        // a terminal silently missing the environment it was asked for.
        "term_env": true,
    })
    .to_string();
    respond(sock, 200, "application/json", body.as_bytes())
}

fn api_stop(sock: &mut TcpStream, req: &Request, tx: &Sender<Cmd>) -> io::Result<()> {
    respond(sock, 200, "application/json", br#"{"stopping":true}"#)?;
    let tx = tx.clone();
    // A stop that is half of a restart: the sessions are noted before they end.
    if req.query_param("revive").is_some() {
        let _ = tx.send(Cmd::SaveRevive);
    }
    // Answer first, then die — so `sessionhubd stop` knows the command landed
    // instead of guessing from a dropped connection.
    thread::spawn(move || {
        let _ = tx.send(Cmd::Shutdown);
        thread::sleep(Duration::from_millis(400));
        info!("stopping on request");
        crate::daemon::remove_pid_file();
        std::process::exit(0);
    });
    Ok(())
}

// --------------------------------------------------------------- websocket

fn upgrade(
    mut sock: TcpStream,
    req: Request,
    tx: Sender<Cmd>,
    id: u64,
    limit: usize,
) -> io::Result<()> {
    let Some(key) = req.header("sec-websocket-key") else {
        return respond(&mut sock, 400, "text/plain", b"400 not a websocket handshake\n");
    };
    if !req
        .header("upgrade")
        .map(|u| u.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false)
    {
        return respond(&mut sock, 400, "text/plain", b"400 missing upgrade header\n");
    }

    let accept = derive_accept_key(key.as_bytes());
    sock.write_all(
        format!(
            "HTTP/1.1 101 Switching Protocols\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Accept: {accept}\r\n\r\n"
        )
        .as_bytes(),
    )?;
    sock.flush()?;

    let read_sock = sock.try_clone()?;
    let shutdown_sock = sock.try_clone()?;
    let (out_tx, out_rx) = bounded::<Out>(CLIENT_QUEUE);

    // The actor holds the sending end; the copy of the receiving end exists only
    // to drop the oldest chunk when the queue is full.
    if tx
        .send(Cmd::ClientUp { id, tx: out_tx.clone(), rx: out_rx.clone(), page: page_id(&req), kind: client_kind(&req), hidden: req.query_param("hidden").is_some() })
        .is_err()
    {
        return Ok(());
    }

    // The writer gives up first when the peer stops taking bytes; the reader
    // then only sees its own socket shut down, and needs telling why.
    let write_failed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let write_failed_w = write_failed.clone();
    let writer = thread::spawn(move || {
        let mut ws = WebSocket::from_raw_socket(sock, Role::Server, None);
        for out in out_rx.iter() {
            let msg = match out {
                Out::Text(s) => Message::text(s),
                Out::Binary(b) => Message::binary(b),
                Out::Pong(p) => Message::Pong(p.into()),
            };
            if ws.write(msg).is_err() || ws.flush().is_err() {
                write_failed_w.store(true, std::sync::atomic::Ordering::Relaxed);
                break;
            }
        }
        let _ = ws.close(None);
        let _ = ws.flush();
        // Wake the reader still blocked in read().
        let _ = shutdown_sock.shutdown(Shutdown::Both);
    });

    let mut why = read_loop(read_sock, &tx, &out_tx, id, limit);
    if write_failed.load(std::sync::atomic::Ordering::Relaxed) {
        why = "write_failed";
    }

    // The reader's Sender is released here; once the actor releases its own on
    // ClientDown, the writer thread leaves by itself without any flag.
    drop(out_tx);
    let _ = tx.send(Cmd::ClientDown { id, why });
    let _ = writer.join();
    Ok(())
}

/// The upper bound on one incoming message. The browser sends a dropped file as
/// a single whole frame, so tungstenite's default (16 MiB per frame) has to
/// follow the file size limit — otherwise a large upload drops the connection
/// instead of being refused with a message someone can read.
fn drop_limit(cfg: &Config) -> usize {
    const CEILING: usize = 256 << 20;
    if cfg.drops.max_file_mb == 0 {
        // "No limit" in the config still needs a ceiling here: one WS message is
        // read into memory whole.
        return CEILING;
    }
    let want = cfg.drops.max_file_mb.saturating_add(2).saturating_mul(1 << 20);
    (want as usize).clamp(8 << 20, CEILING)
}

/// How long a page may say nothing before its socket is dropped. A page pings
/// every 15 s, and a background tab the browser throttles still does once a
/// minute; one that says nothing for this long is frozen — a phone's old tab
/// with its socket still open, which kept receiving every terminal it had
/// attached and, through a tunnel, could stay "connected" for hours. If it
/// thaws it reconnects on its own, exactly as after any dropped link.
const IDLE_LIMIT: Duration = Duration::from_secs(150);

/// What sort of thing opened a socket, from its User-Agent — coarse on purpose,
/// so telemetry can tell a phone from a desktop without keeping the string.
/// Another machine's daemon relaying a tab names itself (`remote::dial_ws`).
fn client_kind(req: &Request) -> Option<&'static str> {
    let ua = req.header("user-agent")?;
    Some(if ua.starts_with("sessionhubd") {
        "relay"
    } else if ["Mobi", "Android", "iPhone", "iPad"].iter().any(|m| ua.contains(m)) {
        "mobile"
    } else {
        "desktop"
    })
}

/// Reads until the connection ends, and says why it did, as the daemon saw it.
fn read_loop(sock: TcpStream, tx: &Sender<Cmd>, out: &Sender<Out>, id: u64, limit: usize) -> &'static str {
    // A read that waits past this fails, and the loop below ends on any error.
    let _ = sock.set_read_timeout(Some(IDLE_LIMIT));
    let conf = tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(limit))
        .max_frame_size(Some(limit));
    let mut ws = WebSocket::from_raw_socket(ReadHalf(sock), Role::Server, Some(conf));
    loop {
        match ws.read() {
            Ok(Message::Text(t)) => match serde_json::from_str::<ClientMsg>(t.as_str()) {
                Ok(msg) => {
                    if tx.send(Cmd::ClientMsg { id, msg }).is_err() {
                        return "shutdown";
                    }
                }
                Err(e) => warn!(client = id, error = %e, "unrecognised control JSON"),
            },
            Ok(Message::Binary(b)) => {
                // A dropped file uses a marker id that can never be a real
                // terminal, so both can share one frame type without base64.
                if let Some(d) = decode_drop(&b) {
                    let cmd = Cmd::ClientDrop {
                        id,
                        term: d.term,
                        name: d.name,
                        data: d.data.to_vec(),
                    };
                    if tx.send(cmd).is_err() {
                        return "shutdown";
                    }
                } else if let Some((term, data)) = decode_frame(&b) {
                    if tx
                        .send(Cmd::ClientInput { term, data: data.to_vec(), at: Some(std::time::Instant::now()) })
                        .is_err()
                    {
                        return "shutdown";
                    }
                }
            }
            Ok(Message::Ping(p)) => {
                // Pongs go out through the writer thread; the reading side must
                if out.send(Out::Pong(p.to_vec())).is_err() {
                    return "write_failed";
                }
            }
            Ok(Message::Close(_)) => return "peer_closed",
            Ok(_) => {}
            Err(e) => return read_failure(&e),
        }
    }
}

fn read_failure(e: &tungstenite::Error) -> &'static str {
    use tungstenite::error::{Error, ProtocolError};
    match e {
        // The set_read_timeout in `read_loop`: `IDLE_LIMIT` with not a byte.
        Error::Io(io) if matches!(io.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) => "idle_timeout",
        Error::Io(io) if matches!(io.kind(), io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted) => "reset",
        Error::Io(io) if io.kind() == io::ErrorKind::UnexpectedEof => "eof",
        Error::ConnectionClosed | Error::AlreadyClosed => "eof",
        Error::Protocol(ProtocolError::ResetWithoutClosingHandshake) => "eof",
        // Bigger than `drop_limit`.
        Error::Capacity(_) => "too_big",
        _ => "read_error",
    }
}

/// The WebSocket read side. `Read` goes to the socket, `Write` is thrown away:
/// tungstenite answers ping/close from inside `read()`, and those bytes must
/// not reach the socket and interleave with a frame from the writer thread.
struct ReadHalf(TcpStream);

impl Read for ReadHalf {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for ReadHalf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// ------------------------------------------------------------------- static

/// The contents of `web/` are embedded in the binary so distribution is a single
/// file. On a debug build rust-embed reads them from disk instead, so editing
/// the frontend only needs a reload.
#[derive(rust_embed::RustEmbed)]
#[folder = "web/"]
struct Web;

/// The files served without a token: the manifest and the icons it names, and
/// nothing else (see `handle`).
fn is_public_asset(path: &str) -> bool {
    matches!(
        path,
        "/manifest.json" | "/icon-192.png" | "/icon-512.webp" | "/icon-maskable-512.webp" | "/icon-32.png"
    )
}

fn serve_static(
    sock: &mut TcpStream,
    req: &Request,
    set_cookie: bool,
    token: &str,
) -> io::Result<()> {
    let rel = match req.path.as_str() {
        "/" => "index.html",
        p => p.trim_start_matches('/'),
    };
    // `..` is never valid: rust-embed only knows relative paths inside the
    // folder, but refusing it here makes the intent explicit.
    if rel.contains("..") {
        return respond(sock, 404, "text/plain; charset=utf-8", b"404\n");
    }

    // An installed frontend wins over the one baked into this binary, so a
    // change to `web/` can reach you without swapping 8 MB and killing every
    // terminal. Anything it does not carry — `vendor/`, above all — still comes
    // from the binary.
    let Some(data) = served_asset(rel) else {
        return respond(sock, 404, "text/plain; charset=utf-8", b"404\n");
    };
    // The page is served with every app asset URL stamped `?v=<hash>`. That is
    // what lets an update actually arrive: a changed file changes the hash,
    // which changes the URL, and whatever any cache along the way — a phone
    // browser, a tunnel edge — held under the old URL simply stops being asked
    // for. No cache needs to be cleared, ever; stale copies just go unused.
    if rel == "index.html" {
        let html = stamp_index(&String::from_utf8_lossy(&data), &asset_version());
        let caching = caching_for(rel, false);
        let extra = if set_cookie {
            format!("{caching}{}{}", frame_ancestors(), cookie_header(token))
        } else {
            format!("{caching}{}", frame_ancestors())
        };
        return respond_with(sock, 200, mime_of(rel), html.as_bytes(), &extra);
    }
    let caching = caching_for(rel, req.query_param("v").is_some());
    let extra = if set_cookie {
        format!("{caching}{}", cookie_header(token))
    } else {
        caching.to_string()
    };
    respond_with(sock, 200, mime_of(rel), &data, &extra)
}

/// How long the sign-in cookie lives.
///
/// It used to have no expiry at all, which makes it a *session* cookie: the
/// browser throws it away when it closes. The next visit then lands on the
/// sign-in page — and the token sitting in `localStorage` cannot rescue it,
/// because the only code that reads `localStorage` is `app.js`, which is itself
/// behind this gate and never runs. The whole of it was retyping the token
/// after every browser restart.
///
/// 400 days is as long as a browser will honour — Chrome caps it there and
/// quietly trims anything larger — and it matches what `localStorage` already
/// does on the same origin. That is the point: this is not a new place for the
/// secret to live, it is the same lifetime the frontend already assumed. Of the
/// two, the cookie is the safer, being `HttpOnly` and so unreadable by script.
const COOKIE_MAX_AGE_SECS: u64 = 400 * 24 * 60 * 60;

/// Sign this browser out: tell it to drop the cookie.
///
/// The cookie is HttpOnly — that is what keeps a script served by this daemon
/// from reading it — so the page cannot delete it either; only a Set-Cookie
/// from here can. The point is a borrowed device: Settings clears the
/// localStorage side itself and calls this for the half it cannot reach.
///
/// This does NOT revoke the token. The URL that carried `?token=` may still be
/// in that browser's history, and history is out of everyone's reach — real
/// revocation is `sessionhubd token rotate`, and the pane says so.
fn api_signout(sock: &mut TcpStream) -> io::Result<()> {
    respond_with(
        sock,
        200,
        "text/plain; charset=utf-8",
        b"signed out
",
        "Set-Cookie: sh_token=; Path=/; Max-Age=0; SameSite=Lax; HttpOnly
",
    )
}

/// The sign-in cookie, in one place — it used to be written out twice,
/// identically, which is one edit away from two different cookies.
///
/// `SameSite=Lax`, not `Strict`. Strict withholds the cookie on a cross-site
/// top-level navigation, and opening the app from a link — a chat message, a
/// note — is exactly that: the sign-in page appeared even with a perfectly good
/// cookie in the jar. Lax still withholds it from cross-site subresource loads
/// and form posts, which is the shape that actually matters here.
///
/// No `Secure`. The daemon is reached over plain HTTP on a LAN, and it cannot
/// tell what scheme the client used anyway once a tunnel is in front of it;
/// marking the cookie Secure would simply stop it being sent on the LAN.
fn cookie_header(token: &str) -> String {
    format!(
        "Set-Cookie: sh_token={token}; Path=/; Max-Age={COOKIE_MAX_AGE_SECS}; \
         SameSite=Lax; HttpOnly\r\n"
    )
}

/// Cache headers for one asset.
///
/// Without `Cache-Control`, a browser falls back on its own heuristics and may
/// hold an old `app.js` without ever asking again. Frontend changes then appear
/// not to apply, and the only way out is a hard reload — something a user
/// should never need to know about.
///
/// `vendor/` is excluded: it holds xterm and Monaco, which only change when
/// their version does, and Monaco alone is nearly 5 MB. Re-fetching it on every
/// load makes the first open feel heavy for no reason.
/// Who may put the app in an iframe: itself, other tools on this machine
/// (`http://127.0.0.1:*`, `http://localhost:*` — abwork shows a terminal in
/// one, `?t=<name>&embed=1`), and the hostnames of this machine's own forwards
/// — the same tools, opened through the tunnel from another device. Nothing
/// else. The token is still what lets anyone in; a framing page cannot read or
/// script what it frames.
fn frame_ancestors() -> String {
    let hosts: Vec<String> = FORWARDS
        .lock()
        .ok()
        .and_then(|slot| slot.as_ref().map(|m| m.values().filter_map(|f| f.host.clone()).collect()))
        .unwrap_or_default();
    frame_ancestors_for(&hosts)
}

fn frame_ancestors_for(hosts: &[String]) -> String {
    let mut sources = String::from("'self' http://127.0.0.1:* http://localhost:*");
    let mut hosts: Vec<&String> = hosts.iter().collect();
    hosts.sort();
    for h in hosts {
        sources.push_str(&format!(" https://{h}"));
    }
    format!("Content-Security-Policy: frame-ancestors {sources}\r\n")
}

fn caching_for(rel: &str, versioned: bool) -> &'static str {
    // A `?v=<hash>` URL names one exact content: when the content changes, the
    // page asks under a new URL. So these may be cached hard — that is what
    // makes a phone open instantly — while the unversioned name stays
    // revalidated for anything that still fetches it directly.
    if rel.starts_with("vendor/") || versioned {
        "Cache-Control: public, max-age=31536000, immutable\r\n"
    } else {
        "Cache-Control: no-cache\r\n"
    }
}

/// One hash over every app file (vendor excluded — those change only with their
/// own version). Two builds serving the same bytes stamp the same version; any
/// edit to any file changes it. On a debug build rust-embed reads from disk, so
/// this also tracks live edits without a restart.
fn asset_version() -> String {
    use std::hash::Hasher;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let mut names: Vec<String> =
        Web::iter().filter(|n| !n.starts_with("vendor/")).map(|n| n.to_string()).collect();
    // An installed frontend may carry a file the binary never had, and it must
    // change the hash too — otherwise the browser keeps serving itself the old
    // page from cache and the update looks like it did nothing.
    if let Ok(Some(_)) = crate::webpack::installed() {
        if let Ok(entries) = std::fs::read_dir(crate::webpack::installed_dir()) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
    }
    // Iteration order is not promised; the hash must not depend on it.
    names.sort();
    for name in names {
        h.write(name.as_bytes());
        if let Some(data) = served_asset(&name) {
            h.write(&data);
        }
    }
    format!("{:016x}", h.finish())
}

/// Every app file this binary carries, for building a frontend bundle. Vendor is
/// left out on purpose: xterm and Monaco are 5 MB and change almost never, and a
/// frontend that needs a new one of those needs a new daemon anyway.
pub fn embedded_app_files() -> std::collections::BTreeMap<String, Vec<u8>> {
    Web::iter()
        .filter(|n| !n.starts_with("vendor/"))
        .filter_map(|n| Web::get(&n).map(|f| (n.to_string(), f.data.to_vec())))
        .collect()
}

/// The bytes actually served for one path: the installed frontend first, then
/// what is baked into the binary.
fn served_asset(rel: &str) -> Option<Vec<u8>> {
    if let Some(data) = crate::webpack::installed_file(rel) {
        return Some(data);
    }
    Web::get(rel).map(|f| f.data.to_vec())
}

/// The app files the page is built out of, sorted, `vendor/` left out.
///
/// An installed frontend answers for itself: `install()` replaces its folder
/// whole, so what is not in there is not part of it. That matters once the
/// modules are shipped bundled — the binary still carries the twenty
/// unbundled ones, and listing them in an import map the bundle never imports
/// would put a kilobyte of dead names in the one file that is never cached.
/// A file only the binary has still gets served; it just goes unstamped, which
/// costs a revalidation rather than breaking anything.
fn app_file_names() -> Vec<String> {
    let mut names: Vec<String> = if matches!(crate::webpack::installed(), Ok(Some(_))) {
        std::fs::read_dir(crate::webpack::installed_dir())
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|e| e.path().is_file())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    if names.is_empty() {
        names = Web::iter().filter(|n| !n.starts_with("vendor/")).map(|n| n.to_string()).collect();
    }
    names.sort();
    names
}

/// Stamp `?v=` onto every app asset the page references.
///
/// Two mechanisms, because assets are reached two ways:
/// - the `<link>`/`<script src>` tags are rewritten directly;
/// - an import map covers the ES modules, which reach each other through
///   `import './x.js'` statements the server never sees. The map remaps every
///   root-level module to its versioned URL at resolution time, nested imports
///   included. It must be in place before the first module loads, hence
///   injected at the top of `<head>`.
fn stamp_index(html: &str, version: &str) -> String {
    let mut out = html.to_string();
    let mut imports: Vec<String> = Vec::new();
    let names = app_file_names();
    for name in &names {
        if name.ends_with(".js") {
            imports.push(format!("\"/{name}\": \"/{name}?v={version}\""));
        }
        // Tag rewriting: only the exact quoted form index.html uses.
        let plain = format!("\"/{name}\"");
        let stamped = format!("\"/{name}?v={version}\"");
        out = out.replace(&plain, &stamped);
    }
    let map = format!(
        "<script type=\"importmap\">{{\"imports\":{{{}}}}}</script>",
        imports.join(",")
    );
    out.replacen("<head>", &format!("<head>\n{map}"), 1)
}

/// A request that deserves a page rather than one line of text.
///
/// Not simply "has `Accept: text/html`": a `fetch()` from a page whose token
/// expired can carry that too, and an HTML page landing where JSON was expected
/// is more confusing than a plain 401.
fn wants_html(req: &Request) -> bool {
    if req.path == "/ws" || req.path.starts_with("/api/") {
        return false;
    }
    // A real navigation always asks for a document. This header is sent by every
    // mainstream browser and never appears on an ordinary `fetch()`.
    if req.header("sec-fetch-mode").is_some_and(|m| m == "navigate") {
        return true;
    }
    // Older browsers without Sec-Fetch-*: fall back to Accept, but only when HTML
    // is genuinely asked for ahead of `*/*`.
    req.header("accept").is_some_and(|a| a.starts_with("text/html"))
}

/// The token input box. Embedded here rather than in `web/`, because everything
/// in `web/` needs a token to fetch — so this page has to stand without a single
/// asset from there.
fn signin_page(path: &str) -> String {
    // Where to go once the token is filled in. Only our own paths are accepted;
    // anything arriving from outside could be someone else's address.
    let dest = "/";
    let _ = path;
    format!(
        r##"<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>sessionhub</title>
<style>
  :root {{ color-scheme: light dark; --bg:#FBFBFA; --fg:#23262A; --mut:#8A8F94;
           --bd:#E2E0DB; --ac:#4C9A8A; }}
  @media (prefers-color-scheme: dark) {{
    :root {{ --bg:#0F1113; --fg:#D6D9DC; --mut:#7C858D; --bd:#24282C; }}
  }}
  * {{ box-sizing: border-box; }}
  body {{ margin:0; min-height:100vh; display:flex; align-items:center;
          justify-content:center; background:var(--bg); color:var(--fg);
          font:14px/1.5 ui-sans-serif, system-ui, "Segoe UI", Roboto, sans-serif; }}
  form {{ width:min(92vw, 380px); }}
  h1 {{ font-size:15px; font-weight:600; margin:0 0 4px; }}
  p {{ margin:0 0 18px; color:var(--mut); font-size:12.5px; }}
  input {{ width:100%; height:36px; padding:0 10px; color:var(--fg);
           background:transparent; border:1px solid var(--bd); border-radius:4px;
           font:13px ui-monospace, Consolas, monospace; outline:none; }}
  input:focus {{ border-color:var(--ac); }}
  button {{ margin-top:10px; width:100%; height:36px; border:0; border-radius:4px;
            background:var(--ac); color:#fff; font-size:13px; font-weight:500;
            cursor:pointer; }}
  .hint {{ margin:14px 0 0; font-size:11.5px; }}
  code {{ font-family:ui-monospace, Consolas, monospace; }}
</style></head>
<body>
  <form onsubmit="go(event)">
    <h1>sessionhub</h1>
    <p>Paste the daemon token to sign in.</p>
    <input id="t" type="password" autocomplete="off" autofocus spellcheck="false"
           placeholder="token" aria-label="Token">
    <button type="submit">Sign in</button>
    <p class="hint">The token is in <code>~/.sessionhub/config.toml</code>, or on the
       <code>url</code> line of <code>sessionhubd status</code>.</p>
  </form>
<script>
function go(e) {{
  e.preventDefault();
  var v = document.getElementById('t').value.trim();
  if (v) location.href = {dest:?} + '?token=' + encodeURIComponent(v);
}}
</script>
</body></html>
"##
    )
}

fn mime_of(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str() {
        "html" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "woff2" => "font/woff2",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        // Monaco's icons arrive as TTF; without the right type Chrome refuses to
        // load them and every editor icon turns into an empty box.
        "ttf" => "font/ttf",
        "map" => "application/json",
        // Played in the file panel's <audio>.
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" | "oga" => "audio/ogg",
        "opus" => "audio/opus",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "flac" => "audio/flac",
        _ => "application/octet-stream",
    }
}

fn respond(sock: &mut TcpStream, status: u16, ctype: &str, body: &[u8]) -> io::Result<()> {
    respond_with(sock, status, ctype, body, "")
}

fn respond_with(
    sock: &mut TcpStream,
    status: u16,
    ctype: &str,
    body: &[u8],
    extra_headers: &str,
) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        206 => "Partial Content",
        416 => "Range Not Satisfiable",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "Error",
    };
    sock.write_all(
        format!(
            "HTTP/1.1 {status} {reason}\r\n\
             Content-Type: {ctype}\r\n\
             Content-Length: {}\r\n\
             {extra_headers}\
             Connection: close\r\n\r\n",
            body.len()
        )
        .as_bytes(),
    )?;
    sock.write_all(body)?;
    sock.flush()
}

// ------------------------------------------------------------- HTTP parsing

struct Request {
    path: String,
    query: String,
    headers: Vec<(String, String)>,
}

impl Request {
    fn parse(head: &str) -> Option<Request> {
        let mut lines = head.split("\r\n");
        let mut parts = lines.next()?.split(' ');
        let _method = parts.next()?;
        let target = parts.next()?;

        let (path, query) = match target.split_once('?') {
            Some((p, q)) => (p.to_string(), q.to_string()),
            None => (target.to_string(), String::new()),
        };

        let headers = lines
            .filter(|l| !l.is_empty())
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
            .collect();

        Some(Request { path, query, headers })
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn cookie(&self, name: &str) -> Option<String> {
        self.header("cookie")?
            .split(';')
            .filter_map(|kv| kv.trim().split_once('='))
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.to_string())
    }

    fn query_param(&self, name: &str) -> Option<String> {
        self.query
            .split('&')
            .filter_map(|kv| kv.split_once('='))
            .find(|(k, _)| *k == name)
            .map(|(_, v)| percent_decode(v))
    }

    /// The same address with the token taken out of it, for the redirect that
    /// follows setting the cookie. A token left in the bar is a token in every
    /// screenshot and every history list.
    fn path_without_token(&self) -> String {
        let rest: Vec<&str> = self
            .query
            .split('&')
            .filter(|kv| !kv.is_empty() && !kv.starts_with("token="))
            .collect();
        if rest.is_empty() {
            self.path.clone()
        } else {
            format!("{}?{}", self.path, rest.join("&"))
        }
    }
}

/// Decode `%XX` only. `+` is deliberately **not** turned into a space: that rule
/// belongs to HTML forms, while the values here come from `encodeURIComponent`,
/// which writes a space as `%20` and leaves `+` alone — and `+` really can
/// appear in a file name.
fn percent_decode(raw: &str) -> String {
    if !raw.contains('%') {
        return raw.to_string();
    }
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(b) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    // Byte sequences that are not UTF-8 are left as replacements rather than
    // dropping the request: what fails next is the file's metadata, with a far
    // more useful message.
    String::from_utf8_lossy(&out).into_owned()
}

/// Read to the end of the headers, byte by byte. Slow, but it never swallows
/// bytes belonging to a WebSocket frame that arrived in the same packet.
fn read_head(sock: &mut TcpStream) -> io::Result<String> {
    let mut buf = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    while buf.len() < MAX_HEAD {
        if sock.read(&mut byte)? == 0 {
            break;
        }
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n\r\n") {
            return String::from_utf8(buf).map_err(|_| io::Error::other("header is not UTF-8"));
        }
    }
    Err(io::Error::other("incomplete header"))
}

/// A constant-time comparison; it does not leak how many characters matched.
fn token_ok(expected: &str, given: Option<&str>) -> bool {
    let Some(given) = given else { return false };
    if given.len() != expected.len() {
        return false;
    }
    let diff = expected
        .as_bytes()
        .iter()
        .zip(given.as_bytes())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b));
    diff == 0
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_words_come_out_of_an_answer() {
        assert_eq!(said(br#"{"choices":[{"message":{"content":" run the tests \n"}}]}"#).unwrap(), "run the tests");
        assert_eq!(said(br#"{"error":{"message":"no credits"}}"#).unwrap_err(), "no credits");
        assert!(said(b"<html>").is_err());
    }

    #[test]
    fn markdown_becomes_a_page() {
        let page = super::markdown_page("C:\\x\\<b>.md", "# Judul\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n- [x] beres ~~batal~~\n");
        assert!(page.contains("<h1>Judul</h1>") && page.contains("<table>") && page.contains("<del>batal</del>"), "{page}");
        assert!(page.contains("type=\"checkbox\""), "{page}");
        assert!(page.contains("<title>&lt;b&gt;.md</title>"), "the name is text, not markup");
    }

    use super::chosen_addrs;

    fn ips(list: &[&str]) -> Vec<std::net::IpAddr> {
        list.iter().map(|s| s.parse().unwrap()).collect()
    }

    /// Choosing one address, and the two ways of not choosing.
    #[test]
    fn a_chosen_address_narrows_the_listener_but_a_stale_one_does_not() {
        let all = ips(&["192.168.0.108", "192.168.88.1"]);

        assert_eq!(chosen_addrs(all.clone(), "192.168.88.1"), ips(&["192.168.88.1"]));
        // Nothing chosen: every address, which is the default.
        assert_eq!(chosen_addrs(all.clone(), ""), all);
        assert_eq!(chosen_addrs(all.clone(), "   "), all);
        // A choice from another network. Falling back to all is what keeps the
        // panel reachable after the laptop moved.
        assert_eq!(chosen_addrs(all.clone(), "10.1.2.3"), all);
        // Junk is not an address and is read as "all", never stored as a bind.
        assert_eq!(chosen_addrs(all.clone(), "not-an-address"), all);
    }

    use super::*;

    const HEAD: &str = "GET /ws?token=abc&x=1 HTTP/1.1\r\n\
                        Host: 127.0.0.1:7717\r\n\
                        Upgrade: websocket\r\n\
                        Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";

    #[test]
    fn parses_path_query_and_headers() {
        let r = Request::parse(HEAD).unwrap();
        assert_eq!(r.path, "/ws");
        assert_eq!(r.query_param("token").as_deref(), Some("abc"));
        assert_eq!(r.query_param("x").as_deref(), Some("1"));
        assert_eq!(r.query_param("tidak-ada"), None);
        assert_eq!(r.header("upgrade"), Some("websocket"));
        assert_eq!(r.header("UPGRADE"), None, "lookup memang lowercase");
    }

    #[test]
    fn parses_target_without_query() {
        let r = Request::parse("GET / HTTP/1.1\r\n\r\n").unwrap();
        assert_eq!(r.path, "/");
        assert_eq!(r.query_param("token"), None);
    }

    #[test]
    fn rejects_wrong_missing_and_truncated_tokens() {
        assert!(token_ok("rahasia", Some("rahasia")));
        assert!(!token_ok("rahasia", Some("rahasiA")));
        assert!(!token_ok("rahasia", Some("rahasi")));
        assert!(!token_ok("rahasia", Some("")));
        assert!(!token_ok("rahasia", None));
    }

    #[test]
    fn accept_key_follows_rfc6455_example() {
        // The official example from RFC 6455 §1.3.
        assert_eq!(
            derive_accept_key(b"dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }


    #[test]
    fn query_values_are_percent_decoded() {
        let req = Request::parse(
            "GET /api/file?path=C%3A%5Cdata%5Cmy%20app%5Ca.png HTTP/1.1\r\nHost: x\r\n\r\n",
        )
        .unwrap();
        assert_eq!(req.query_param("path").unwrap(), r"C:\data\my app\a.png");
    }

    #[test]
    fn a_plus_in_a_name_survives_decoding() {
        // The "+ means space" rule belongs to HTML forms, not `encodeURIComponent`.
        let req = Request::parse(
            "GET /api/file?path=c%3A%5Cc%2B%2B%5Cx.png HTTP/1.1\r\nHost: x\r\n\r\n",
        )
        .unwrap();
        assert_eq!(req.query_param("path").unwrap(), r"c:\c++\x.png");
    }

    #[test]
    fn a_broken_escape_is_left_alone_rather_than_dropping_the_request() {
        let req = Request::parse(
            "GET /x?path=50%25%zz HTTP/1.1\r\nHost: x\r\n\r\n",
        )
        .unwrap();
        assert_eq!(req.query_param("path").unwrap(), "50%%zz");
    }

    #[test]
    fn tokens_are_unaffected_by_decoding() {
        // base64url never contains `%`, so the fast path is the one taken.
        let t = "EXAMPLE-token-not-a-real-one-0123456789abcd";
        let raw = format!("GET /?token={t} HTTP/1.1\r\nHost: x\r\n\r\n");
        let req = Request::parse(&raw).unwrap();
        assert_eq!(req.query_param("token").unwrap(), t);
    }

    fn req(head: &str) -> Request {
        Request::parse(head).unwrap()
    }

    #[test]
    fn app_assets_are_never_cached_silently() {
        // This is what makes a frontend change arrive without a hard reload.
        assert_eq!(caching_for("app.js", false), "Cache-Control: no-cache\r\n");
        assert_eq!(caching_for("index.html", false), "Cache-Control: no-cache\r\n");
        assert_eq!(caching_for("keybar.js", false), "Cache-Control: no-cache\r\n");
    }

    #[test]
    fn vendor_assets_are_cached_forever() {
        // Monaco is nearly 5 MB and only changes when its version does.
        assert!(caching_for("vendor/xterm.js", false).contains("immutable"));
        assert!(caching_for("vendor/monaco/loader.js", false).contains("max-age=31536000"));
    }

    #[test]
    fn versioned_assets_are_cached_forever() {
        // A `?v=<hash>` URL names one exact content, so it may be held for
        // good; the update arrives as a different URL, not a fresher copy.
        assert!(caching_for("app.js", true).contains("immutable"));
        // But the page itself never is — it is where the fresh URLs come from.
        assert_eq!(caching_for("index.html", false), "Cache-Control: no-cache\r\n");
    }

    #[test]
    fn both_loopbacks_are_tried_for_a_local_target() {
        // Vite on Windows binds `::1` and nothing else while the browser, using
        // `localhost`, reaches it — so dialling only the written `127.0.0.1`
        // reports nothing listening against a server that is running.
        let tried = dial_candidates("127.0.0.1:5173");
        assert!(tried.iter().any(|a| a.is_ipv4() && a.port() == 5173), "{tried:?}");
        assert!(tried.iter().any(|a| a.is_ipv6() && a.port() == 5173), "{tried:?}");

        let named = dial_candidates("localhost:8001");
        assert!(named.iter().any(|a| a.is_ipv4()), "{named:?}");
        assert!(named.iter().any(|a| a.is_ipv6()), "{named:?}");
    }

    #[test]
    fn a_target_on_the_network_is_left_as_it_is() {
        // Only loopback gets the second family added; a machine on the network
        // answers where it answers.
        let tried = dial_candidates("192.168.0.104:3100");
        assert_eq!(tried.len(), 1, "{tried:?}");
        assert_eq!(tried[0].to_string(), "192.168.0.104:3100");
    }

    #[test]
    fn the_page_is_stamped_with_the_asset_version() {
        let html = "<head>\n<link rel=\"stylesheet\" href=\"/app.css\">\
                    <script type=\"module\" src=\"/app.js\"></script>\
                    <script src=\"/vendor/xterm.js\"></script>";
        let out = stamp_index(html, "abc123");
        // Tags are rewritten…
        assert!(out.contains("\"/app.css?v=abc123\""), "{out}");
        assert!(out.contains("\"/app.js?v=abc123\""), "{out}");
        // …vendor is left alone (its own caching already handles it)…
        assert!(out.contains("\"/vendor/xterm.js\""), "{out}");
        assert!(!out.contains("vendor/xterm.js?v="), "{out}");
        // …and the import map carries every module, so `import './conn.js'`
        // inside app.js resolves to a versioned URL too.
        assert!(out.contains("<script type=\"importmap\">"), "{out}");
        assert!(out.contains("\"/conn.js\": \"/conn.js?v=abc123\""), "{out}");
        assert!(out.contains("\"/sidebar.js\": \"/sidebar.js?v=abc123\""), "{out}");
        // The map must precede the first module load.
        assert!(out.find("importmap").unwrap() < out.find("/app.js?").unwrap(), "{out}");
    }

    #[test]
    fn the_asset_version_is_stable_and_real() {
        // Twice the same answer, and it looks like a hash rather than a stub.
        let a = asset_version();
        assert_eq!(a, asset_version());
        assert_eq!(a.len(), 16);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn browser_navigation_gets_a_page() {
        let r = req("GET / HTTP/1.1\r\nSec-Fetch-Mode: navigate\r\nAccept: text/html\r\n\r\n");
        assert!(wants_html(&r));
    }

    #[test]
    fn old_browsers_without_sec_fetch_get_one_too() {
        let r = req("GET / HTTP/1.1\r\nAccept: text/html,application/xhtml+xml\r\n\r\n");
        assert!(wants_html(&r));
    }

    #[test]
    fn ws_and_api_never_get_a_page() {
        // Clients here are waiting for an upgrade or JSON; an HTML page landing
        // there only becomes a misleading parse error.
        assert_eq!(byte_range("bytes=0-1", 10), Some((0, 1)));
        assert_eq!(byte_range("bytes=4-", 10), Some((4, 9)));
        assert_eq!(byte_range("bytes=-3", 10), Some((7, 9)));
        assert_eq!(byte_range("bytes=2-99", 10), Some((2, 9)));
        assert_eq!(byte_range("bytes=10-", 10), None);
        assert_eq!(byte_range("bytes=5-2", 10), None);
        assert_eq!(byte_range("bytes=0-", 0), None);
        for path in ["/ws", "/api/status", "/api/file"] {
            let head = format!(
                "GET {path} HTTP/1.1\r\nSec-Fetch-Mode: navigate\r\nAccept: text/html\r\n\r\n"
            );
            assert!(!wants_html(&req(&head)), "{path} seharusnya tetap teks polos");
        }
    }

    #[test]
    fn plain_fetch_still_gets_text() {
        let r = req("GET /app.js HTTP/1.1\r\nSec-Fetch-Mode: cors\r\nAccept: */*\r\n\r\n");
        assert!(!wants_html(&r));
    }

    #[test]
    fn a_forward_addresses_the_server_behind_it_by_its_own_name() {
        let head = "GET /api/x HTTP/1.1\r\nhost: abc123.example.com\r\nX-Forwarded-Host: spoofed\r\nCookie: a=b\r\n\r\n";
        let out = with_target_host(head, "127.0.0.1:7720");
        assert_eq!(
            out,
            "GET /api/x HTTP/1.1\r\nHost: 127.0.0.1:7720\r\nX-Forwarded-Host: abc123.example.com\r\nCookie: a=b\r\n\r\n"
        );
    }

    #[test]
    fn only_this_machine_and_its_own_forwards_may_frame_the_page() {
        assert_eq!(
            frame_ancestors_for(&[]),
            "Content-Security-Policy: frame-ancestors 'self' http://127.0.0.1:* http://localhost:*\r\n"
        );
        let h = frame_ancestors_for(&["b.example.com".into(), "a.example.com".into()]);
        assert!(h.ends_with("http://localhost:* https://a.example.com https://b.example.com\r\n"), "{h}");
    }

    #[test]
    fn only_what_installing_needs_is_served_without_a_token() {
        for p in ["/manifest.json", "/icon-192.png", "/icon-512.webp", "/icon-maskable-512.webp", "/icon-32.png"] {
            assert!(is_public_asset(p), "{p}");
        }
        for p in ["/", "/index.html", "/app.js", "/app.css", "/ws", "/api/status", "/manifest.json/../app.js", "/icon-192.png?x"] {
            assert!(!is_public_asset(p), "{p}");
        }
    }

    #[test]
    fn the_signin_page_stands_alone() {
        let page = signin_page("/");
        // Must not reference a single asset from `web/`: they all need a token, so
        // this page would render half-finished.
        assert!(!page.contains("/app.css"));
        assert!(!page.contains("/vendor/"));
        assert!(!page.contains("src="));
        assert!(page.contains("<input"));
    }

    #[test]
    fn the_destination_cannot_be_steered_from_outside() {
        // An unknown path falls back to "/", so there is no way to make this page
        // send a token to an address of someone else's choosing.
        let page = signin_page("//evil.example/x");
        assert!(!page.contains("evil.example"));
    }

    /// The cookie outlives the browser.
    ///
    /// This is the whole reason the header exists: without an expiry it is a
    /// session cookie, the browser drops it on close, and the next visit is the
    /// sign-in page again — with the token still in `localStorage` and no way to
    /// reach it, because `app.js` is behind the same gate.
    #[test]
    fn the_cookie_survives_the_browser_closing() {
        let h = cookie_header("abc");
        assert!(h.contains("Max-Age="), "no expiry makes it a session cookie: {h}");
        let secs: u64 = h
            .split("Max-Age=")
            .nth(1)
            .and_then(|s| s.split(';').next())
            .and_then(|s| s.trim().parse().ok())
            .expect("Max-Age should be a number of seconds");
        // Long enough to be worth having; not so long a browser trims it.
        assert!(secs >= 30 * 24 * 60 * 60, "too short to help: {secs}s");
        assert!(secs <= 400 * 24 * 60 * 60, "browsers cap this at 400 days: {secs}s");
    }

    /// Arriving by a link from somewhere else still carries the cookie.
    ///
    /// `Strict` withholds it on a cross-site top-level navigation, which is what
    /// opening the app from a chat message is — the sign-in page appeared with a
    /// good cookie in the jar.
    #[test]
    fn a_link_from_elsewhere_still_arrives_signed_in() {
        let h = cookie_header("abc");
        assert!(h.contains("SameSite=Lax"), "{h}");
        assert!(!h.contains("SameSite=Strict"), "{h}");
    }

    #[test]
    fn the_cookie_is_scoped_and_hidden_from_scripts() {
        let h = cookie_header("abc");
        assert!(h.contains("sh_token=abc"));
        // Every asset lives under the root, so the cookie has to as well.
        assert!(h.contains("Path=/"));
        // The frontend takes its token from the query string; nothing reads this
        // one from script, and keeping it unreadable is what makes it the safer
        // of the two places the secret lives.
        assert!(h.contains("HttpOnly"));
        // A header is one line and must end as one.
        assert!(h.ends_with("\r\n"));
        assert_eq!(h.matches("\r\n").count(), 1);
        // No `Secure`: the LAN is plain HTTP, and the daemon cannot see through a
        // tunnel to know otherwise. Marking it Secure would stop it being sent.
        assert!(!h.contains("Secure"));
    }
}
