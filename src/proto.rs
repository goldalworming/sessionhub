//! The WS protocol. Control travels in text frames (JSON), terminal data in
//! binary frames prefixed with a 4-byte little-endian id.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ClientMsg {
    List,
    Spawn {
        project: String,
        agent: String,
        #[serde(default)]
        resume: Option<String>,
        /// Start the agent's own session picker instead: no session named here,
        /// the agent asks. Ignored when `resume` says which one.
        #[serde(default)]
        pick: bool,
        cols: u16,
        rows: u16,
    },
    /// Continue a session into a NEW one, leaving the original untouched.
    Fork {
        project: String,
        agent: String,
        session_id: String,
        #[serde(default)]
        name: String,
        cols: u16,
        rows: u16,
    },
    Attach {
        id: u32,
        cols: u16,
        rows: u16,
        /// The stream position the client already has everything up to, and
        /// its FNV-1a hash of the `ring::RESUME_TAIL` bytes before it. With
        /// both, the daemon sends only what came after — when it can vouch
        /// for them — and says which it did with `Replay`.
        #[serde(default)]
        since: Option<u64>,
        #[serde(default)]
        tail: Option<u32>,
        /// The page can inflate raw DEFLATE, so a large replay may be sent
        /// packed (`Replay::deflate` says when it was). A daemon that predates
        /// this ignores it and sends the bytes as they are.
        #[serde(default)]
        deflate: bool,
    },
    Detach {
        id: u32,
    },
    Resize {
        id: u32,
        cols: u16,
        rows: u16,
    },
    Kill {
        id: u32,
    },
    /// Ask for a memory sample of every terminal. On request by design, not
    /// broadcast — reading the process table is not cheap.
    Mem,
    /// Ask for the agent settings plus where each command resolves on PATH.
    Config,
    /// Change one agent and save it to `config.toml`. A name that does not
    /// exist yet creates one — this is how you add your own harness.
    SetAgent {
        name: String,
        command: String,
        /// Arguments always passed, before the others. Omitted means "leave what
        /// is stored alone" — an older frontend does not know about this field
        /// and must not wipe it by saying nothing.
        #[serde(default)]
        args: Option<Vec<String>>,
        #[serde(default)]
        resume_args: Vec<String>,
        enabled: bool,
        /// Omitted means "leave what is stored alone". An empty list means this
        /// agent genuinely cannot fork.
        #[serde(default)]
        fork_args: Option<Vec<String>>,
    },
    /// Remove one agent from `config.toml`.
    RemoveAgent {
        name: String,
    },
    /// The contents of a folder on the daemon's machine. Empty starts at home.
    Browse {
        #[serde(default)]
        path: String,
    },
    /// Create a folder, then step into it. The folder picker's own message; the
    /// file panel uses `make_entry`, which answers with the tree's shape.
    MakeDir {
        parent: String,
        name: String,
    },
    /// Create one empty file or one folder from the file panel.
    MakeEntry {
        parent: String,
        name: String,
        /// `true` for a folder, `false` for an empty file.
        dir: bool,
    },
    /// Make a folder a project, and save it to `config.toml`.
    AddProject {
        path: String,
    },
    /// Take it out of the project list. Only applies to ones added by hand;
    /// those discovered from agent sessions come back on their own, and that is
    /// the intended behaviour.
    RemoveProject {
        path: String,
    },
    /// The contents of one folder for the file panel: folders **and** files. One
    /// request per folder opened — no index is built up front, because a large
    /// repo makes that pointless.
    Tree {
        path: String,
    },
    /// The file browser's sidebar shortcuts (Places/Favorites, Storage) —
    /// fixed for the life of a page, so asked for once when Browser mode
    /// first opens, not on every folder navigated into.
    Shortcuts,
    /// Open one file in the editor.
    OpenFile {
        path: String,
    },
    /// The code files changed in a project since its snapshot (`changes.rs`).
    /// Answered with `Changes`; the first ask for a project starts tracking it.
    Changes {
        root: String,
    },
    /// Take a new snapshot: what is listed now counts as reviewed.
    ChangesReset {
        root: String,
    },
    /// One changed file, both sides. Answered with `ChangeDiff`. With
    /// `record`, from that saved record rather than the live snapshot.
    ChangeDiff {
        root: String,
        path: String,
        #[serde(default)]
        record: Option<u64>,
    },
    /// The files of one saved record. Answered with `ChangeRecord`.
    ChangeRecord {
        root: String,
        id: u64,
    },
    /// Save the file currently open.
    SaveFile {
        path: String,
        text: String,
    },
    /// Open or close access from the local network. Takes effect at once;
    /// loopback is untouched, so no terminal is disconnected.
    /// Turn "start with the daemon" on or off for a saved terminal. Takes
    /// effect at the next start; nothing is started or stopped now.
    SetAutostart {
        project: String,
        name: String,
        on: bool,
    },
    /// Take a session out of "live & today", or put it back. Kept on the
    /// daemon rather than in one browser's storage, so hiding it is the same
    /// choice on every device that opens this machine.
    SetHiddenSession {
        session_id: String,
        hidden: bool,
    },
    /// Give a session a name of your own; empty takes it away. Kept on the
    /// daemon for the same reason as `SetHiddenSession`.
    SetSessionName {
        session_id: String,
        name: String,
    },
    /// Close (or reopen) a terminal's tab without touching the terminal
    /// itself — the daemon's record of which tabs are put away, shared by
    /// every device, and gone on its own the moment the daemon restarts and
    /// the ids it names stop meaning anything.
    SetDismissed {
        id: u32,
        dismissed: bool,
    },
    /// Ask GitHub what the newest release is. Answered with `Update`.
    UpdateCheck,
    /// Install that release: download it, then restart into it. Every live
    /// terminal dies with the daemon, so the UI asks twice before sending this.
    UpdateApply,
    /// Stop the daemon and start it again, as it is — for a setting only read
    /// at the start. Agent sessions are resumed by the one that comes up.
    RestartDaemon,
    /// Install only the interface from that release. Costs no restart and kills
    /// no terminal — most releases change nothing else.
    UpdateApplyWeb,
    /// Run an agent's own updater — `claude update`, `opencode upgrade` — in a
    /// terminal, so what it says is visible rather than swallowed.
    UpdateAgentCli {
        name: String,
        cols: u16,
        rows: u16,
    },
    /// Restart a terminal in place: same tab, same folder, same session resumed.
    /// What you do after updating an agent, since a running process keeps the
    /// binary it started with.
    Relaunch {
        id: u32,
        cols: u16,
        rows: u16,
    },
    /// Which address network access should use. Empty means every one of them.
    SetLanAddr {
        addr: String,
    },
    SetLanAccess {
        enabled: bool,
    },
    /// Allow, or stop allowing, another machine to run commands here without a
    /// person watching. Saved to `config.toml` and applied at once.
    SetRemoteCommands {
        enabled: bool,
    },
    /// Replace this machine's token. Everything holding the old one stops
    /// working the moment it is done — which is the point of asking.
    RotateToken,
    /// Write the skill that teaches an agent on THIS machine how to reach the
    /// others. Overwrites whatever is there.
    InstallSkill,
    /// Change the storage limits for dropped files, then sweep right away.
    SetDrops {
        max_age_hours: u64,
        max_total_mb: u64,
        max_file_mb: u64,
    },
    /// Sweep the drop folder now, without changing its limits.
    SweepDrops,
    /// The list of paired machines. Their tokens are not included.
    Remotes,
    /// Pair a machine from its pairing link.
    Pair {
        link: String,
        /// A name of your own; empty takes one from the address.
        #[serde(default)]
        name: String,
    },
    /// Hand over a Cloudflare API token, or choose from what one already
    /// found.
    ///
    /// Sent twice in the usual flow: once with a token, which comes back with
    /// the domains and tunnels it can see, and once with the two ids chosen
    /// from that list. An empty token with no ids forgets the account, and
    /// every address falls back to a throwaway tunnel.
    SetCloudflare {
        #[serde(default)]
        api_token: String,
        #[serde(default)]
        zone_id: String,
        #[serde(default)]
        tunnel_id: String,
    },
    /// Give an address a way in from outside: `localhost:5173`,
    /// `192.168.0.104:3100`, or the same with a scheme in front.
    AddForward {
        url: String,
    },
    /// Close one again. Whatever is running behind it is untouched.
    RemoveForward {
        name: String,
    },
    /// Open this machine's tunnel hostname on this machine directly, or stop.
    /// Answered with `local_https`, after the administrator prompt it raises
    /// on this machine's screen.
    LocalHttps {
        on: bool,
    },
    /// Point an already paired machine at a different address.
    ///
    /// A machine whose IP moved is still the same machine: its name and its
    /// token are kept, so nothing that refers to it by name — tabs, stored
    /// projects — is disturbed. Without this the only way through was to forget
    /// it and pair again, which throws the name away and asks the other side
    /// for a fresh link.
    ///
    /// A bare host with no `:port` keeps the port it already had, since the
    /// thing that moves is almost always the address in front of it.
    SetRemoteAddr {
        name: String,
        addr: String,
    },
    /// Give an already paired machine a different name.
    ///
    /// The name is what a machine is referred to by everywhere — its tab, its
    /// `?via=`, its row in `config.toml` — so the only way to change it used to
    /// be forgetting the machine and pairing it again, which throws its token
    /// away and needs a fresh link from the other side. Here nothing but the
    /// name moves.
    SetRemoteName {
        name: String,
        to: String,
    },
    /// Whether the page is on screen. Hidden — another browser tab in front, a
    /// phone asleep — it is sent only `Terminals`, what its notifications
    /// need, instead of the whole `State`, and a full `State` once it shows
    /// again. Assumed visible until said otherwise.
    Visibility {
        visible: bool,
    },
    /// The paired machines in the order wanted — for their tabs and the list
    /// in Settings, on every device, since it is kept in the config. Names it
    /// leaves out keep their place after the ones it gives.
    SetRemoteOrder {
        names: Vec<String>,
    },
    /// Forget a machine. This is the only thing that deletes its token.
    Forget {
        name: String,
    },
    /// Remember a live terminal under a name, so it outlives the daemon. Saving
    /// the same name in the same project again updates it — that is how the
    /// command gets changed.
    SaveTerminal {
        /// The live terminal being named; its folder and agent come from it.
        id: u32,
        name: String,
        /// Run when it is opened later. Empty just opens the shell.
        #[serde(default)]
        command: String,
        /// Start it with the daemon. Absent means "leave it as it is" — which
        /// for a new entry is on, and for one being saved over is whatever it
        /// was already set to.
        #[serde(default)]
        autostart: Option<bool>,
    },
    /// Stop remembering one. A terminal running under that name right now is
    /// left alone — this forgets the note, not the process.
    ForgetTerminal {
        project: String,
        name: String,
    },
    /// Open a saved terminal: its shell, in its folder, running its command.
    OpenSaved {
        project: String,
        name: String,
        cols: u16,
        rows: u16,
    },
    /// What was last run in this terminal, to offer as the command when naming
    /// it. Asked for only when that dialog opens — typed input has no business
    /// riding along in every state broadcast.
    LastCommand {
        id: u32,
    },
    /// Is this connection still alive? Answered with `Pong`.
    ///
    /// A WebSocket that dies without a close frame — a tunnel idling it out, a
    /// phone changing network, a laptop waking up — leaves the browser believing
    /// it is still open. Sends vanish, nothing arrives, and the page looks frozen
    /// until it is reloaded by hand. The client cannot send a WebSocket-level
    /// ping (the browser API does not expose one), so it asks here instead.
    Ping,
    /// What the page has seen done, batched: `[{"e":"switch","how":"tab","ts":…}, …]`.
    /// Written to the local behaviour log and nowhere else; see `telemetry.rs`
    /// for what is kept of each. Never answered.
    Track {
        events: Vec<serde_json::Value>,
    },
    /// Tag this terminal's tab with a colour, so it can be picked out of a strip
    /// of tabs that otherwise read alike. Empty clears the tag. On a saved
    /// terminal the colour is stored with it and comes back on the next open.
    SetColor {
        id: u32,
        #[serde(default)]
        color: String,
    },
    /// Take this terminal out from under the one whose agent started it, so
    /// the sidebar lists it on its own. What it started itself stays under it.
    Unparent {
        id: u32,
    },
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ServerMsg {
    State {
        projects: Vec<ProjectInfo>,
        terminals: Vec<TerminalInfo>,
        /// Agents available per the config — the UI needs them for the "new
        /// terminal" menu, and a user can add agents through the config alone.
        /// Fork capability is included so the button only shows on sessions that
        /// can actually be forked.
        agents: Vec<AgentBrief>,
        /// Terminals that were given a name. Unlike sessions these are the
        /// daemon's own record — a plain shell leaves nothing on disk to read
        /// back — so they are listed here rather than under a project's
        /// sessions.
        saved: Vec<SavedInfo>,
        /// `true` until the first registry scan finishes. Without it the UI
        /// cannot tell "not scanned yet" from "there really are no projects" and
        /// would give the wrong guidance for a few seconds.
        scanning: bool,
        /// Session ids taken out of "live & today" by hand, from `config.toml` —
        /// the same list on every device.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        hidden_sessions: Vec<String>,
        /// Names given to sessions by hand, by session id. Always sent, even
        /// empty: its absence is how a page tells a daemon too old to keep
        /// names, and keeps them in its own storage instead.
        session_names: std::collections::BTreeMap<String, String>,
        /// Terminal ids whose tab was closed by hand this run. Never written to
        /// disk; see `SetDismissed`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        dismissed_terminals: Vec<u32>,
    },
    /// The answer to `Ping`: proof the link is alive end to end, including the
    /// relay when this connection is going to another machine.
    Pong,
    /// The answer to `LastCommand`. Empty when nothing could be read honestly —
    /// a command recalled from shell history never passed through the daemon.
    LastCommand {
        id: u32,
        command: String,
    },
    Attached {
        id: u32,
        cols: u16,
        rows: u16,
        /// The stream position just past the last byte sent so far. Its
        /// presence is also how a page learns this daemon can resume.
        end: u64,
    },
    /// Sent before the bytes of an attach that asked to resume: `from` is the
    /// stream position they start at. Equal to the `since` asked for, they
    /// continue the screen; anything else is a full replay, and the page
    /// clears its screen first.
    Replay {
        id: u32,
        from: u64,
        /// The binary frame that follows is raw DEFLATE, to be inflated before
        /// it is written. Only ever set for an attach that asked with `deflate`.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        deflate: bool,
    },
    /// `sessionhubd show PATH`: put this file or folder in front of whoever
    /// is looking. `terminal` is the one that asked (its
    /// `SESSIONHUB_TERMINAL`), so only a browser showing that terminal moves.
    Show {
        path: String,
        dir: bool,
        terminal: Option<u32>,
    },
    Size {
        id: u32,
        cols: u16,
        rows: u16,
    },
    Exit {
        id: u32,
        code: i32,
    },
    Error {
        code: String,
        message: String,
    },
    /// What a release check found. Sent whenever the panel asks, and again
    /// right before the daemon restarts into a new build.
    Update {
        /// The version running right now.
        current: String,
        /// The newest tag published, or empty when the check failed.
        latest: String,
        /// Is `latest` actually newer than `current`?
        newer: bool,
        /// False when that release carries no build for this platform — an
        /// update that cannot be installed must not offer a button.
        installable: bool,
        /// The release notes, shown so nobody installs blind.
        notes: String,
        /// Set once the download is done and the swap is about to happen.
        #[serde(default)]
        applying: bool,
        /// The interface being served right now, and where it came from.
        web_current: String,
        /// True when that is the copy baked into the binary rather than one
        /// installed on top of it — worth saying, because "revert" only means
        /// something in the other case.
        web_builtin: bool,
        /// The interface that release offers, when it carries one.
        #[serde(default)]
        web_latest: String,
        /// Is it newer than what is being served, and installable by this
        /// daemon? A bundle that needs a newer daemon is reported, not offered.
        #[serde(default)]
        web_newer: bool,
        /// Why the interface cannot be updated, when it cannot.
        #[serde(default)]
        web_note: String,
    },
    Mem {
        terminals: Vec<MemInfo>,
    },
    /// The file has landed on this machine. The `path` sent back is the path on
    /// the daemon's side — that is what is useful to the agent, not the file
    /// name on the device that dropped it.
    Dropped {
        id: u32,
        path: String,
        name: String,
        bytes: u64,
    },
    /// How busy this machine is: sent every couple of seconds, unasked.
    ///
    /// Unlike `Mem`, which walks the whole process table and so is only sent
    /// when the panel asks, this costs a few hundred microseconds to produce —
    /// cheap enough to push at every client that is connected. A daemon too old
    /// to send it simply never does, and the readout stays off the screen.
    Load {
        /// The whole machine, across every core. 0–100.
        cpu_percent: f32,
        ram_used: u64,
        ram_total: u64,
    },
    /// Paired machines. **Without tokens** — a client only ever names them, and
    /// the token never leaves this daemon.
    /// The forwarding settings on their own, after one of them changed. The
    /// whole `config` message would do, but building that one resolves every
    /// agent command on PATH and asks each for its version — far too much work
    /// to redraw one pane.
    Cloudflare {
        cloudflare: CloudflareInfo,
    },
    /// Where opening this machine's own hostname locally stands, after a
    /// `local_https` request.
    LocalHttps {
        local_https: Option<crate::localhttps::Info>,
    },
    /// The token was replaced, and this is the address that works now.
    ///
    /// Sent only to the client that asked, down the socket it already holds —
    /// that connection was authenticated when it was upgraded and survives the
    /// change, which is the only reason there is a way to hand the new address
    /// over at all. Every other browser is signed out where it stands.
    TokenRotated {
        url: String,
    },
    Remotes {
        remotes: Vec<RemoteInfo>,
        /// That this daemon understands `set_remote_addr`.
        ///
        /// A daemon that does not drops an unknown message with a line in its
        /// log and no answer, so a client that offered the control anyway would
        /// leave someone waiting on a reply that is never coming. Read the same
        /// way `can_pick` is: absent means no.
        can_move: bool,
        /// The same, for `set_remote_name`.
        can_rename: bool,
        /// The same, for `set_remote_order`.
        can_order: bool,
    },
    /// One folder's contents, for the folder picker in the "New project" panel.
    Dir(DirList),
    /// One folder's contents for the file panel.
    Tree(TreeList),
    /// Answers `changes`. `state` is "ready", "taking" (the snapshot is still
    /// being made; ask again), "too_big", or "idle" (no terminal is open in the
    /// project, so nothing is tracked). `since_ms` is when the snapshot was
    /// taken. `history` is the saved records of earlier snapshots, newest first.
    Changes {
        root: String,
        state: &'static str,
        since_ms: u64,
        files: Vec<ChangedFile>,
        history: Vec<RecordInfo>,
    },
    /// Answers `change_record`.
    ChangeRecord {
        root: String,
        id: u64,
        info: RecordInfo,
        files: Vec<ChangedFile>,
    },
    /// Answers `change_diff`: the file at the snapshot and after. An added file
    /// has an empty `before`, a deleted one an empty `after`.
    ChangeDiff {
        root: String,
        path: String,
        record: Option<u64>,
        status: String,
        before: String,
        after: String,
    },
    /// The file browser's sidebar shortcuts — answers `ClientMsg::Shortcuts`.
    Shortcuts {
        /// Home plus the standard folders that actually exist on this
        /// machine (a Linux desktop often has no Music/Videos — left out
        /// rather than shown as a dead link). "Places" on Windows/Linux,
        /// "Favorites" on macOS; the client picks the label.
        places: Vec<Crumb>,
        /// Every drive/volume mounted on this machine.
        drives: Vec<Crumb>,
        /// `std::env::consts::OS` of the machine these folders are on — the
        /// client draws Finder-style icons for "macos", Explorer-style
        /// otherwise. The browser's own OS says nothing about a paired machine.
        os: &'static str,
    },
    /// What `make_entry` created. The panel then asks for the parent folder
    /// again and opens or expands what came back — rather than this message
    /// carrying a listing that the tree would have to merge by hand.
    Made {
        path: String,
        parent: String,
        is_dir: bool,
    },
    /// One file's contents.
    File(FileBody),
    /// The file is saved; the new `modified_ms` is how a client knows its copy
    /// is in step with the disk again.
    Saved {
        path: String,
        modified_ms: u64,
    },
    /// The terminals alone, for a page that is not on screen (`Visibility`):
    /// enough to notice work finishing and announce it, without the project
    /// list — nine tenths of a `State` — that only the sidebar draws.
    Terminals {
        terminals: Vec<TerminalInfo>,
    },
    /// One agent's version, for an `AgentInfo` that went out with
    /// `version_pending` — empty when it could not be had.
    AgentVersion {
        name: String,
        version: String,
    },
    Config {
        agents: Vec<AgentInfo>,
        config_path: String,
        /// Shells actually installed on this machine, to offer as choices for a
        /// terminal-type agent.
        shells: Vec<ShellPreset>,
        /// Drop folder limits, along with what is currently used.
        drops: DropInfo,
        /// The stored network access setting.
        lan_access: bool,
        /// Every address this machine has right now, most reachable first, each
        /// with the adapter it belongs to. What makes the list readable: two
        /// private addresses look alike, "Wi-Fi" and "VMware VMnet8" do not.
        lan_addrs: Vec<NetAddr>,
        /// Which one was chosen, or empty for all of them.
        lan_addr: String,
        /// That this daemon understands `set_lan_addr`. Read the same way
        /// `can_move` is: absent means no, and no chooser is drawn.
        can_pick_lan: bool,
        /// The address actually being listened on, token included. `None` when
        /// access is off or this machine has no LAN address.
        #[serde(skip_serializing_if = "Option::is_none")]
        lan_url: Option<String>,
        /// A link to pair from another machine. Present only while network
        /// access is on — without it nothing could reach us anyway.
        #[serde(skip_serializing_if = "Option::is_none")]
        pair_url: Option<String>,
        /// Giving a local port a hostname of its own. **Without the API token**
        /// — a client only ever sees what was arranged with it, the same rule
        /// the machine tokens follow.
        cloudflare: CloudflareInfo,
        /// Whether another machine may run commands here unattended.
        remote_commands: bool,
        /// Where the agent skill would go, and whether it is already there:
        /// `missing`, `current`, or `stale` — written by an older version, or
        /// edited by hand.
        skill_path: String,
        skill_state: String,
        /// That this daemon understands `set_remote_commands` at all. Read the
        /// same way `can_move` is: absent means no, and no switch is drawn —
        /// an older daemon would drop the message without answering, leaving a
        /// switch that flips back on its own.
        can_run_remotely: bool,
        /// This machine's tunnel hostname, and whether it is opened here
        /// without the internet. Absent where that cannot be done.
        #[serde(skip_serializing_if = "Option::is_none")]
        local_https: Option<crate::localhttps::Info>,
    },
}

/// What the panel is told about reaching this machine from outside.
#[derive(Debug, Clone, Default, Serialize)]
pub struct CloudflareInfo {
    /// That this daemon understands the messages above at all. Read the way
    /// `can_pick` and `can_move` are: an older one leaves the field out, and a
    /// pane whose every control is refused is not drawn.
    pub can_forward: bool,
    /// Whether a token is stored — never the token itself.
    pub connected: bool,
    /// Whether hostnames can be arranged on a domain of your own. When false,
    /// everything still works through throwaway tunnels.
    pub ready: bool,
    pub account_name: String,
    pub zone_name: String,
    pub tunnel_name: String,
    /// The domains and tunnels that token can see, to choose between. Empty
    /// until a token has been handed over in this session.
    pub zones: Vec<crate::cloudflare::Named>,
    pub tunnels: Vec<crate::cloudflare::Named>,
    pub forwards: Vec<ForwardedPort>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ForwardedPort {
    /// The label in front of the domain; also how one is closed again.
    pub name: String,
    /// What it reaches, as it was typed.
    pub target: String,
    /// Where to open it, token and all. Empty while a throwaway tunnel is still
    /// coming up.
    pub url: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ShellPreset {
    pub label: String,
    pub command: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DirList {
    /// The folder currently open.
    pub path: String,
    pub name: String,
    /// `None` at a drive root — the "up" button is disabled there.
    pub parent: Option<String>,
    pub is_repo: bool,
    pub is_project: bool,
    pub entries: Vec<DirEntry>,
    /// `true` when there was too much and the list was cut.
    pub truncated: bool,
    /// Starting points: home, then every drive that exists.
    pub roots: Vec<DirEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RemoteInfo {
    pub name: String,
    pub addr: String,
    /// The version that machine answered with when last paired — useful when one
    /// machine falls behind and starts behaving oddly.
    pub version: String,
}

/// One row of `ServerMsg::Changes`. `status` is "added", "modified" or
/// "deleted"; the counts are lines.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangedFile {
    pub path: String,
    pub status: String,
    pub added: u32,
    pub removed: u32,
}

/// A saved record of what changed during one snapshot, kept on disk after the
/// snapshot ended. `since_ms` is its id.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordInfo {
    pub since_ms: u64,
    pub until_ms: u64,
    pub files: u32,
    pub added: u32,
    pub removed: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct TreeList {
    pub path: String,
    /// This folder's own name, for the row that stands at the head of the tree.
    /// A drive root has no file name, so it answers with its path.
    pub name: String,
    /// The folder above this one. `None` at a drive root — there is nowhere
    /// left to go up to, and the panel draws no `..` row there.
    ///
    /// Computed here rather than in the browser for the same reason the listing
    /// is: this is the machine that owns the disk. A browser splitting the path
    /// itself would be using its own idea of a separator against a daemon that
    /// may be on another operating system — and `C:\data` would come back as
    /// `C:`, which this side normalises to `C:\`, leaving the panel waiting on
    /// a folder it never asked for. An empty string is worse still: it means
    /// "home" here, so climbing past the top would silently land somewhere else
    /// entirely.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    pub entries: Vec<FileEntry>,
    /// `true` when the folder was too full and the list was cut.
    pub truncated: bool,
    /// That this daemon understands `make_entry`. Read the same way `can_move`
    /// is: absent means no, and the panel offers no way to create anything.
    ///
    /// It rides on the folder listing rather than on `config`, because the
    /// panel can be pointed at another machine — and then it is *that* daemon,
    /// the one that answered this listing, whose age decides.
    pub can_make: bool,
    /// The path from a drive root (or `/`) down to this folder, root first —
    /// a clickable breadcrumb. Computed here, not split out of `path` on the
    /// client: a browser guessing at `\` vs `/` would be using its own idea of
    /// a separator against a daemon that may be on another operating system,
    /// same reasoning as `parent` above.
    pub crumbs: Vec<Crumb>,
}

/// One segment of a breadcrumb trail.
#[derive(Debug, Clone, Serialize)]
pub struct Crumb {
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    /// Bytes; always 0 for folders — a folder's size means walking its contents,
    /// and that is exactly the work this panel avoids.
    pub size: u64,
    /// Milliseconds since the epoch; 0 when the filesystem would not say.
    pub modified_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileBody {
    pub path: String,
    pub name: String,
    pub text: String,
    /// A binary file: `text` is deliberately empty.
    pub binary: bool,
    /// An image the browser can draw. Its bytes are not in this message — the
    /// client fetches them from `GET /api/file?path=…`, so they do not swell by a
    /// third as base64 inside JSON.
    pub image: bool,
    /// Only the head of the file was sent, because its size passed the limit.
    pub truncated: bool,
    pub size: u64,
    pub modified_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct DirEntry {
    pub name: String,
    pub path: String,
    /// Holds a `.git` — the most useful marker when hunting for a project folder.
    pub is_repo: bool,
    /// Already registered as a project, so there is nothing to add.
    pub is_project: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DropInfo {
    pub dir: String,
    pub max_age_hours: u64,
    pub max_total_mb: u64,
    pub max_file_mb: u64,
    /// What is really in that folder right now.
    pub files: usize,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentInfo {
    pub name: String,
    pub command: String,
    /// Arguments always passed to this agent, before every other kind.
    pub args: Vec<String>,
    pub resume_args: Vec<String>,
    pub enabled: bool,
    /// The full path when the command resolves, `null` when it does not — so
    /// settings can say "not installed" instead of waiting for a spawn to fail.
    pub resolved: Option<String>,
    /// `true` for agents with no stored sessions (a plain shell).
    pub is_terminal: bool,
    pub fork_args: Vec<String>,
    /// Arguments that open this agent's own session picker; empty when it has
    /// none, and then no entry is offered.
    pub picker_args: Vec<String>,
    /// Arguments that make this agent update itself; empty when it has none, and
    /// then no button is offered.
    pub update_args: Vec<String>,
    /// What `<command> --version` printed, when it could be asked. Shown so the
    /// panel says which build is installed rather than only where it is.
    pub version: String,
    /// The version is still being asked for; it follows in `AgentVersion`.
    /// The panel is sent without waiting on it — a cold `--version` of an
    /// npm-installed agent takes seconds, and every other setting was stuck
    /// behind it.
    pub version_pending: bool,
    /// `false` for agents rebuilt every time the daemon starts, where removing
    /// one would only appear to work until the next restart.
    pub removable: bool,
    /// How many terminals are alive using this agent. The UI uses it to warn
    /// before removing.
    pub live: usize,
}

/// One address this machine can be reached at, and the adapter it lives on.
#[derive(Debug, Clone, Serialize)]
pub struct NetAddr {
    pub name: String,
    pub addr: String,
    /// `true` when network access is actually listening on it now.
    pub live: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct MemInfo {
    pub id: u32,
    /// Resident set of this terminal's whole process tree.
    pub rss_bytes: u64,
    /// How many processes were counted — which makes the RSS number readable.
    pub processes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AgentBrief {
    pub name: String,
    pub can_fork: bool,
    /// Whether this agent can be asked to show a session list of its own, which
    /// is what the "Resume" entry beside "New" starts.
    pub can_pick: bool,
    /// `false` for agents that can fork but take no session name from the CLI —
    /// the dialog has to say so rather than promise a name that ends up ignored.
    pub fork_takes_name: bool,
    /// Whether sessionhub can read this agent's own session list at all. When it
    /// cannot, an empty history says nothing about the agent.
    pub tracked: bool,
    /// Whether its command can actually be found on this machine.
    ///
    /// Every new `config.toml` enables claude, opencode and pi, so a machine
    /// with one of them installed was still being offered all three. Settings
    /// has always known — it shows `resolved` and counts the broken ones — but
    /// the sidebar was never told, and offering to start something that cannot
    /// start is worse than not offering it.
    pub found: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProjectInfo {
    pub path: String,
    pub name: String,
    /// `false` when the directory is gone. Such a project is marked, not removed
    /// — its sessions can still be looked at.
    pub exists: bool,
    pub sessions: Vec<SessionInfo>,
    /// The project's own app icon, when it has one (`registry::project_icon`)
    /// — drawn in the sidebar in place of the folder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<ProjectIcon>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProjectIcon {
    pub path: String,
    /// Last modified, milliseconds — put in the icon's URL, so it can be
    /// cached for good and still change the moment the file does.
    pub modified_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionInfo {
    pub agent: String,
    pub session_id: String,
    pub title: String,
    pub updated_at: String,
    /// Set when this session currently has a live terminal — this is the
    /// difference between a filled dot (attach instantly) and a hollow one
    /// (spawn again).
    pub live_terminal_id: Option<u32>,
    /// The session this one carries on from (`registry::continued_from`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub continues: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TerminalInfo {
    pub id: u32,
    pub project: String,
    pub agent: String,
    pub alive: bool,
    pub cols: u16,
    pub rows: u16,
    pub session_id: Option<String>,
    /// The saved name this terminal is running under, when it has one. Without
    /// it the sidebar would show a saved terminal twice: once as the name, once
    /// as "terminal 7".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The terminal whose agent started this one with `sessionhubd spawn`, so
    /// the sidebar can hang it under that one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<u32>,
    /// The colour its tab is tagged with, one of `config::TAB_COLORS`. Absent
    /// when untagged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// Something is running under this terminal that is not the agent itself: a
    /// background command, a build, a dev server. Read from the process tree,
    /// so it holds for every harness — and it is the only thing that separates
    /// "the agent finished" from "the work finished".
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub working: bool,
    /// What that work is called, when the harness wrote it down. Claude Code
    /// does; the rest leave this empty and the panel says how many rather than
    /// which.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jobs: Vec<BgJob>,
}

/// One background job an agent started and has not reported finished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BgJob {
    /// What the agent called it — a line written for a person to read.
    pub label: String,
    /// `agent` for a subagent, `shell` for a background command.
    pub kind: String,
    /// When it started, in milliseconds since the epoch. 0 when unknown.
    pub since_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SavedInfo {
    pub name: String,
    pub project: String,
    pub agent: String,
    pub command: String,
    pub color: String,
    /// Set when this saved terminal is running right now — the difference
    /// between attaching to it and starting it again.
    pub live_terminal_id: Option<u32>,
    /// Does it start with the daemon? The row says so, because a thing that
    /// comes up on its own and a thing you have to open are different things to
    /// live with, and nothing else on screen would tell them apart.
    pub autostart: bool,
}

/// Wrap a terminal payload into a binary frame: `id` (u32 LE) + raw bytes.
pub fn encode_frame(id: u32, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + data.len());
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(data);
    out
}

/// Replays below this go as they are: packing a few kilobytes saves less than
/// the round of inflating costs the page.
pub const DEFLATE_MIN: usize = 16 * 1024;

/// A replay as raw DEFLATE, at the fastest level — this runs on the actor, so
/// every terminal waits while it does. `None` if packing somehow fails, and the
/// replay then goes unpacked.
pub fn pack(data: &[u8]) -> Option<Vec<u8>> {
    use std::io::Write;
    let mut z = flate2::write::DeflateEncoder::new(Vec::with_capacity(data.len() / 6), flate2::Compression::fast());
    z.write_all(data).ok()?;
    z.finish().ok()
}

/// The inverse of `encode_frame`. `None` when the frame is shorter than the header.
pub fn decode_frame(buf: &[u8]) -> Option<(u32, &[u8])> {
    if buf.len() < 4 {
        return None;
    }
    let id = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    Some((id, &buf[4..]))
}

/// A terminal id that will never be used for real, borrowed as a marker that
/// this binary frame is not typing but a dropped file. Chosen so uploads need
/// no base64 — a 3 MB screenshot would swell to 4 MB going through JSON.
pub const DROP_MARK: u32 = u32::MAX;

/// `DROP_MARK` + terminal id (u32 LE) + name length (u16 LE) + UTF-8 name +
/// file bytes.
pub struct DropFrame<'a> {
    pub term: u32,
    pub name: String,
    pub data: &'a [u8],
}

pub fn decode_drop(buf: &[u8]) -> Option<DropFrame<'_>> {
    if buf.len() < 10 || u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) != DROP_MARK {
        return None;
    }
    let term = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
    let n = u16::from_le_bytes([buf[8], buf[9]]) as usize;
    let rest = buf.get(10..)?;
    let name = rest.get(..n)?;
    // A broken name must not drop the connection; `save` filters it again.
    let name = String::from_utf8_lossy(name).into_owned();
    Some(DropFrame { term, name, data: rest.get(n..)? })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip() {
        let f = encode_frame(3, b"hai");
        assert_eq!(f, vec![3, 0, 0, 0, b'h', b'a', b'i']);
        let (id, data) = decode_frame(&f).unwrap();
        assert_eq!(id, 3);
        assert_eq!(data, b"hai");
    }

    #[test]
    fn frame_id_is_little_endian() {
        let f = encode_frame(0x0102_0304, b"");
        assert_eq!(&f[..4], &[0x04, 0x03, 0x02, 0x01]);
    }

    #[test]
    fn empty_payload_is_valid() {
        let frame = encode_frame(9, b"");
        let (id, data) = decode_frame(&frame).unwrap();
        assert_eq!(id, 9);
        assert!(data.is_empty());
    }

    #[test]
    fn short_frame_is_rejected() {
        assert!(decode_frame(&[1, 2, 3]).is_none());
        assert!(decode_frame(&[]).is_none());
    }

    #[test]
    fn parses_control_messages() {
        let m: ClientMsg = serde_json::from_str(r#"{"t":"list"}"#).unwrap();
        assert!(matches!(m, ClientMsg::List));

        let m: ClientMsg = serde_json::from_str(
            r#"{"t":"spawn","project":"C:\\data\\code\\notex","agent":"claude","resume":null,"cols":120,"rows":32}"#,
        )
        .unwrap();
        match m {
            ClientMsg::Spawn { project, agent, resume, pick, cols, rows } => {
                assert_eq!(project, "C:\\data\\code\\notex");
                assert_eq!(agent, "claude");
                assert_eq!(resume, None);
                assert!(!pick, "a message without the field asks for a new session");
                assert_eq!((cols, rows), (120, 32));
            }
            other => panic!("salah varian: {other:?}"),
        }

        let m: ClientMsg = serde_json::from_str(r#"{"t":"attach","id":3,"cols":80,"rows":24}"#).unwrap();
        assert!(matches!(m, ClientMsg::Attach { id: 3, cols: 80, rows: 24, since: None, tail: None, deflate: false }));
    }

    #[test]
    fn spawn_accepts_missing_resume_field() {
        let m: ClientMsg = serde_json::from_str(
            r#"{"t":"spawn","project":"p","agent":"claude","cols":80,"rows":24}"#,
        )
        .unwrap();
        assert!(matches!(m, ClientMsg::Spawn { resume: None, .. }));
    }

    #[test]
    fn serializes_server_messages_with_tag() {
        let s = serde_json::to_string(&ServerMsg::Attached { id: 3, cols: 120, rows: 32, end: 7 }).unwrap();
        assert_eq!(s, r#"{"t":"attached","id":3,"cols":120,"rows":32,"end":7}"#);

        let s = serde_json::to_string(&ServerMsg::Error {
            code: "spawn_failed".into(),
            message: "x".into(),
        })
        .unwrap();
        assert_eq!(s, r#"{"t":"error","code":"spawn_failed","message":"x"}"#);
    }
}

#[cfg(test)]
mod contract {
    /// Every `{ t: '…' }` the frontend sends must be a message this daemon
    /// understands.
    ///
    /// This is what makes shipping the frontend separately safe. A frontend that
    /// sends a message an older daemon has never heard of does not fail loudly:
    /// the daemon ignores it and the button simply does nothing — the exact
    /// shape of several bugs found by hand rather than by tests. Once the two
    /// can move independently, that mistake becomes easy to make and invisible
    /// to review, so it is caught here instead.
    ///
    /// Read from disk rather than `include_str!` so a new web file is covered
    /// the moment it exists, without anyone remembering to list it here.
    #[test]
    fn the_frontend_sends_nothing_the_daemon_cannot_read() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("web");
        let mut sent: Vec<(String, String)> = Vec::new();
        for entry in std::fs::read_dir(&root).expect("web/ is next to src/") {
            let path = entry.expect("readable entry").path();
            if path.extension().and_then(|e| e.to_str()) != Some("js") {
                continue;
            }
            let text = std::fs::read_to_string(&path).expect("web files are utf-8");
            let file = path.file_name().unwrap().to_string_lossy().into_owned();
            for name in message_names(&text) {
                sent.push((file.clone(), name));
            }
        }
        assert!(sent.len() > 10, "found almost nothing to check — the scan is broken");

        let known = client_msg_variants();
        let mut unknown: Vec<String> = sent
            .into_iter()
            .filter(|(_, name)| !known.contains(&pascal(name)))
            .map(|(file, name)| format!("{file}: {{ t: '{name}' }}"))
            .collect();
        unknown.sort();
        unknown.dedup();
        assert!(
            unknown.is_empty(),
            "the frontend sends messages this daemon does not accept.\n\
             Add them to ClientMsg, or raise `needs_daemon` in web/version.json \
             so an older daemon refuses this frontend instead of ignoring it:\n  {}",
            unknown.join("\n  ")
        );
    }

    /// `{ t: 'name' }` and `{ t: "name" }`, however they are spaced.
    fn message_names(text: &str) -> Vec<String> {
        let mut out = Vec::new();
        let bytes = text.as_bytes();
        let mut i = 0;
        while let Some(found) = text[i..].find("t:") {
            let at = i + found;
            i = at + 2;
            // `t:` must start a key — the character before it is `{`, a comma or
            // whitespace, never part of a longer identifier like `format:`.
            let before = text[..at].chars().next_back().unwrap_or('{');
            if before.is_alphanumeric() || before == '_' || before == '.' {
                continue;
            }
            let rest = &text[i..];
            let rest = rest.trim_start();
            let quote = match rest.chars().next() {
                Some(q @ ('\'' | '"')) => q,
                _ => continue,
            };
            let body = &rest[1..];
            let Some(end) = body.find(quote) else { continue };
            let name = &body[..end];
            if !name.is_empty() && name.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
                out.push(name.to_string());
            }
            let _ = bytes;
        }
        out
    }

    /// The variant names of `ClientMsg`, read from this file.
    fn client_msg_variants() -> Vec<String> {
        // Carriage returns stripped first: git hands a Windows checkout CRLF,
        // and every line-shaped search below — starting with the closing brace
        // at column 0 — would otherwise find nothing in a file that is
        // perfectly well formed.
        let src = include_str!("proto.rs").replace('\r', "");
        let src = src.as_str();
        let start = src.find("pub enum ClientMsg {").expect("ClientMsg is in this file");
        let body = &src[start..];
        let end = body.find("\n}\n").expect("its closing brace is at column 0");
        body[..end]
            .lines()
            .filter_map(|l| {
                let l = l.trim_end();
                let name = l.strip_prefix("    ")?;
                if name.starts_with(' ') || name.starts_with("//") || name.starts_with('#') {
                    return None;
                }
                let name = name.trim_end_matches([' ', '{', ',']);
                if name.chars().next()?.is_ascii_uppercase()
                    && name.chars().all(|c| c.is_ascii_alphanumeric())
                {
                    Some(name.to_string())
                } else {
                    None
                }
            })
            .collect()
    }

    fn pascal(snake: &str) -> String {
        snake
            .split('_')
            .map(|w| {
                let mut c = w.chars();
                match c.next() {
                    Some(f) => f.to_ascii_uppercase().to_string() + c.as_str(),
                    None => String::new(),
                }
            })
            .collect()
    }

    #[test]
    fn a_packed_replay_inflates_to_the_same_bytes_and_is_far_smaller() {
        use std::io::Read;
        // Something like a full ring: an agent's redraws, colours and all.
        let mut ring = Vec::new();
        let mut i = 0u32;
        while ring.len() < 2 * 1024 * 1024 {
            ring.extend_from_slice(
                format!("\x1b[2K\x1b[38;5;{}m● Reading src/state.rs line {i}\x1b[0m  (esc to interrupt)\r\n", i % 255).as_bytes(),
            );
            i += 1;
        }
        let started = std::time::Instant::now();
        let packed = super::pack(&ring).expect("packs");
        let took = started.elapsed();
        let mut back = Vec::new();
        flate2::read::DeflateDecoder::new(&packed[..]).read_to_end(&mut back).unwrap();
        assert_eq!(back, ring, "inflates to exactly what went in");
        assert!(packed.len() * 5 < ring.len(), "{} → {}", ring.len(), packed.len());
        eprintln!("2 MB packed to {} KB in {took:?}", packed.len() / 1024);
    }

    #[test]
    fn the_scan_finds_what_is_really_there() {
        // The scan is only worth having if it can be trusted, so it is checked
        // against hand-written input rather than only against the real files.
        let found = message_names(
            "conn.send({ t: 'spawn', project }); x.send({t:\"kill\", id}); const format: 'x';",
        );
        assert_eq!(found, vec!["spawn", "kill"], "a key called `format:` is not a message");

        assert_eq!(pascal("set_lan_access"), "SetLanAccess");
        assert_eq!(pascal("ping"), "Ping");

        let known = client_msg_variants();
        assert!(known.contains(&"Ping".to_string()), "{known:?}");
        assert!(known.contains(&"OpenSaved".to_string()));
        assert!(!known.contains(&"Pong".to_string()), "Pong is a server message");
    }
}
