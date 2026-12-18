//! Echo-RS: the launcher, a front end for `echo-rust-server`. The first run
//! asks for the backend config; then Home (start, matches, log), Games,
//! Balance and Settings tabs, in a light or dark theme.
//!
//! Paste the EchoRelay or Nakama config (`config.json` with
//! `serverdb_host`), set how many game servers run at once, the ports, the
//! frame rate and which modes and maps they host, then Start.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};

mod echovrce;
mod replays;
mod settings;
mod tray;
mod update;
use serde::{Deserialize, Serialize};

const MODES: &[(&str, &str)] = &[
    ("echo_arena", "Arena (public)"),
    ("echo_arena_private", "Arena (private)"),
    ("echo_arena_public_ai", "Arena vs AI"),
    ("echo_arena_practice", "Arena practice"),
    ("echo_combat", "Combat (public)"),
    ("echo_combat_private", "Combat (private)"),
    ("social_2.0", "Social lobby"),
    ("social_2.0_private", "Social lobby (private)"),
];

const MAPS: &[(&str, &str)] = &[
    ("mpl_arena_a", "Arena"),
    ("mpl_lobby_b2", "Lobby"),
    ("mpl_combat_dyson", "Dyson"),
    ("mpl_combat_combustion", "Combustion"),
    ("mpl_combat_fission", "Fission"),
    ("mpl_combat_gauss", "Gauss"),
];

/// The launcher's name, on its window, header and tray.
const APP_NAME: &str = "Echo-RS";

const LOG_LINES: usize = 3000;
/// A byte-order mark some editors put at the start of a saved file.
const BOM: char = '\u{feff}';

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
enum ModeChoice {
    All,
    OnlyOne,
    Exclude,
}

/// The server's checks on what clients claim (`--cheat-checks`).
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
enum CheatChecks {
    Off,
    Log,
    Enforce,
}

/// How the game servers sign in to EchoVRCE.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
enum SignIn {
    /// A code approved on echovrce.com with Discord (`--account-file`).
    Discord,
    /// A pasted config.json with the account's Discord ID and password.
    Config,
}

/// The Discord sign-in the server reads and keeps renewed.
fn account_path() -> PathBuf {
    exe_dir().join("echovrce-account.json")
}

/// The guilds the account is in, as the server last listed them
/// (`--list-guilds`, and at each start).
fn guilds_path() -> PathBuf {
    exe_dir().join("echovrce-account-guilds.json")
}

/// A guild in the list: (Discord ID, name, can host for it).
#[derive(Deserialize, Clone, Debug, PartialEq)]
struct Guild {
    id: String,
    name: String,
    host: bool,
}

fn guilds_on_file() -> Option<Vec<Guild>> {
    serde_json::from_str(&std::fs::read_to_string(guilds_path()).ok()?).ok()
}

/// Pure: the guild IDs in a comma-separated list (digits only, once each).
fn guild_ids(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for g in text.split([',', ' ', '\n']).map(str::trim) {
        if !g.is_empty() && g.bytes().all(|b| b.is_ascii_digit()) && !out.iter().any(|x| x == g) {
            out.push(g.to_string());
        }
    }
    out
}

/// Whose the sign-in in the account file is: (name, Discord ID).
fn account_on_file() -> Option<(String, String)> {
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(account_path()).ok()?).ok()?;
    v.get("refresh_token")?.as_str().filter(|t| !t.is_empty())?;
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or_default().to_string();
    Some((s("username"), s("discord_id")))
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
struct Setup {
    /// How the game servers sign in. Unset (setups from before): the pasted
    /// config when there is one, else Discord.
    #[serde(default)]
    sign_in: Option<SignIn>,
    /// The pasted config.json (or a bare serverdb URL).
    config_json: String,
    /// Game servers: all of them run, registered and waiting for players.
    max_games: u32,
    /// UDP port of game server 1; game server N uses this + N - 1.
    udp_port: u16,
    frame_hz: u32,
    mode_choice: ModeChoice,
    only_mode: String,
    excluded_modes: Vec<String>,
    excluded_maps: Vec<String>,
    region: String,
    /// EchoVRCE: the Discord guilds to host for (IDs, comma-separated).
    /// Empty: every guild where the account has the server host role.
    #[serde(default)]
    guilds: String,
    /// In EchoVRCE's public matchmaking (the `default` region). Off: the
    /// game servers are used only through `/allocate` (`--allocate-only`).
    #[serde(default = "yes")]
    public_matchmaking: bool,
    public_ip: String,
    /// Ask the router (UPnP) to forward the game ports.
    upnp: bool,
    /// Players reach the game servers through playit.gg tunnels.
    #[serde(default)]
    playit: bool,
    /// The tunnels' public addresses, one per game server (`host:port`,
    /// comma or line separated; `host:first-last` for a port range).
    #[serde(default)]
    playit_addrs: String,
    cheat_checks: CheatChecks,
    /// Answer EchoCombat (VeilNet). Off: players get stock Combat.
    echocombat: bool,
    /// Settings page: balance values that differ from the stock game's.
    balance: serde_json::Map<String, serde_json::Value>,
    /// Get the newest release from GitHub when the launcher starts.
    auto_update: bool,
    /// Write the server's debug lines (every touch, ping and packet summary).
    /// Off by default: on a busy server they are most of its work and log.
    #[serde(default)]
    debug_log: bool,
    /// Event drive (`--drive event`): other players' movement goes out as it
    /// arrives instead of with the next server frame. On by default (saved
    /// under a new name, so setups saved while it was off by default get it).
    #[serde(default = "yes", rename = "faster_player_updates")]
    event_drive: bool,
    /// Up to 8 players a team instead of 5 (`--allow-8v8`).
    #[serde(default)]
    allow_8v8: bool,
    /// Start the launcher (and its servers, to the tray) when Windows starts.
    #[serde(default)]
    start_with_windows: bool,
    /// Light or dark window.
    #[serde(default = "dark")]
    theme: Theme,
    /// First-run setup done: from then on the connection settings stay
    /// folded away until opened.
    #[serde(default)]
    configured: bool,
    /// Match replays (and sending them to the replay bot).
    #[serde(default)]
    replays: replays::Replays,
}

fn dark() -> Theme {
    Theme::Dark
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            sign_in: None,
            config_json: String::new(),
            max_games: 4,
            udp_port: 6792,
            frame_hz: 120,
            mode_choice: ModeChoice::All,
            only_mode: "echo_arena".into(),
            excluded_modes: Vec::new(),
            excluded_maps: Vec::new(),
            region: "default".into(),
            guilds: String::new(),
            public_matchmaking: true,
            public_ip: String::new(),
            upnp: true,
            playit: false,
            playit_addrs: String::new(),
            cheat_checks: CheatChecks::Log,
            echocombat: true,
            balance: serde_json::Map::new(),
            auto_update: true,
            start_with_windows: false,
            debug_log: false,
            event_drive: true,
            allow_8v8: false,
            theme: Theme::Dark,
            configured: false,
            replays: replays::Replays::default(),
        }
    }
}

fn yes() -> bool {
    true
}

enum Parsed {
    Empty,
    Bad(String),
    Ok(String),
}

impl Setup {
    fn sign_in(&self) -> SignIn {
        self.sign_in.unwrap_or(if self.config_json.trim().is_empty() { SignIn::Discord } else { SignIn::Config })
    }

    fn parse(&self) -> Parsed {
        if self.sign_in() == SignIn::Discord {
            // The server goes to EchoVRCE's token route with the account's session.
            return if account_on_file().is_some() { Parsed::Ok("ws://g.echovrce.com:80/nevr".into()) } else { Parsed::Empty };
        }
        let t = self.config_json.trim();
        if t.is_empty() {
            return Parsed::Empty;
        }
        if t.starts_with("ws://") || t.starts_with("wss://") {
            return Parsed::Ok(t.to_string());
        }
        match serde_json::from_str::<serde_json::Value>(t) {
            Err(e) => Parsed::Bad(format!("Not valid JSON: {e}")),
            Ok(v) => match v.get("serverdb_host").and_then(|s| s.as_str()).map(str::trim) {
                Some(s) if !s.is_empty() => Parsed::Ok(s.to_string()),
                _ => Parsed::Bad("The config has no \"serverdb_host\".".into()),
            },
        }
    }

    /// The config's `loginservice_host`: where EchoRelay saves players' loadout changes.
    fn login_url(&self) -> Option<String> {
        if self.sign_in() == SignIn::Discord {
            return None;
        }
        let v: serde_json::Value = serde_json::from_str(self.config_json.trim()).ok()?;
        let s = v.get("loginservice_host")?.as_str()?.trim();
        (!s.is_empty()).then(|| s.to_string())
    }

    /// Game servers that will run: with playit, one per tunnel address.
    fn game_count(&self) -> u32 {
        match self.tunnels() {
            Some(Ok(t)) if !t.is_empty() => self.max_games.max(1).min(t.len() as u32),
            _ => self.max_games.max(1),
        }
    }

    fn udp_last(&self) -> u32 {
        u32::from(self.udp_port) + self.game_count() - 1
    }

    /// The playit.gg addresses, one per game server; None with playit off.
    fn tunnels(&self) -> Option<Result<Vec<String>, String>> {
        self.playit.then(|| parse_tunnels(&self.playit_addrs))
    }

    /// `hub` is the local-only TCP port the game servers use to reach the
    /// bridge in this process; nothing outside this PC connects to it.
    fn args(&self, upstream: &str, hub: u16) -> Vec<String> {
        let region = if self.region.trim().is_empty() { "default" } else { self.region.trim() };
        let mut a: Vec<String> = [
            "--backend", "echorelay",
            "--upstream", upstream,
            "--bind", &format!("127.0.0.1:{hub}"),
            "--udp-port", &self.udp_port.to_string(),
            "--max-instances", &self.game_count().to_string(),
            "--min-idle", &self.game_count().to_string(),
            "--frame-hz", &self.frame_hz.to_string(),
            "--region", region,
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        if let Some(login) = self.login_url() {
            a.extend(["--login-url".into(), login]);
        }
        if self.sign_in() == SignIn::Discord {
            a.extend(["--account-file".into(), account_path().display().to_string()]);
        }
        let guilds = guild_ids(&self.guilds);
        if !guilds.is_empty() {
            a.extend(["--guilds".into(), guilds.join(",")]);
        }
        if !self.public_matchmaking {
            a.push("--allocate-only".into());
        }
        match self.tunnels() {
            Some(Ok(t)) if !t.is_empty() => {
                a.extend(["--public-addr".into(), t.join(","), "--no-upnp".into()]);
            }
            _ => {
                if !self.public_ip.trim().is_empty() {
                    a.extend(["--public-ip".into(), self.public_ip.trim().into()]);
                }
            }
        }
        match self.mode_choice {
            ModeChoice::All => {}
            ModeChoice::OnlyOne => a.extend(["--only-modes".into(), self.only_mode.clone()]),
            ModeChoice::Exclude if !self.excluded_modes.is_empty() => a.extend(["--exclude-modes".into(), self.excluded_modes.join(",")]),
            ModeChoice::Exclude => {}
        }
        if !self.excluded_maps.is_empty() {
            a.extend(["--exclude-maps".into(), self.excluded_maps.join(",")]);
        }
        if !self.echocombat {
            a.push("--no-veilnet".into());
        }
        if !self.upnp && !self.playit {
            a.push("--no-upnp".into());
        }
        let checks = match self.cheat_checks {
            CheatChecks::Off => "off",
            CheatChecks::Log => "log",
            CheatChecks::Enforce => "enforce",
        };
        a.extend(["--cheat-checks".into(), checks.into()]);
        if self.event_drive {
            a.extend(["--drive".into(), "event".into()]);
        }
        if self.allow_8v8 {
            a.push("--allow-8v8".into());
        }
        a
    }

    fn problems(&self) -> Vec<String> {
        let mut p = Vec::new();
        match self.parse() {
            Parsed::Empty if self.sign_in() == SignIn::Discord => p.push("Sign in with Discord, or paste a config.".into()),
            Parsed::Empty => p.push("Paste your config.".into()),
            Parsed::Bad(e) => p.push(e),
            Parsed::Ok(_) => {}
        }
        match self.tunnels() {
            Some(Ok(t)) if t.is_empty() => p.push("Paste your playit.gg tunnel address, or turn playit.gg off.".into()),
            Some(Err(e)) => p.push(format!("playit.gg: {e}")),
            _ => {}
        }
        if self.udp_last() > 65535 {
            p.push("The UDP ports run past 65535.".into());
        }
        if self.mode_choice == ModeChoice::Exclude && self.excluded_modes.len() == MODES.len() {
            p.push("Every game mode is excluded.".into());
        }
        p
    }
}

struct Running {
    child: Child,
    /// The server reads commands here (`frame-hz N`).
    stdin: Option<ChildStdin>,
    exited: Option<String>,
}

impl Drop for Running {
    fn drop(&mut self) {
        if self.exited.is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// How a Start ran the server, to run it again after an update.
#[derive(Clone)]
struct Launch {
    exe: PathBuf,
    args: Vec<String>,
    log_filter: String,
    /// The replay bot key: in the server's environment, never its command line.
    replay_key: Option<String>,
}

/// What the window and the update steward share. The steward has its own
/// thread: a window hidden to the tray gets no frames, and that is where a
/// launcher hosting for days usually is.
#[derive(Default)]
struct Shared {
    running: Mutex<Option<Running>>,
    launch: Mutex<Option<Launch>>,
    /// Draining for an update since then: the server takes nobody new and
    /// exits once its matches are empty; then the update goes in and the
    /// servers start again.
    drain: Mutex<Option<Instant>>,
    auto_update: AtomicBool,
    /// Hidden to the tray (shared with the log pumps, which then stop
    /// waking the window).
    hidden: Arc<AtomicBool>,
    /// A status line for the window, from the steward.
    notice: Mutex<Option<String>>,
}

impl Shared {
    fn live(&self) -> bool {
        self.running.lock().expect("running").as_ref().is_some_and(|r| r.exited.is_none())
    }

    fn draining_since(&self) -> Option<Instant> {
        *self.drain.lock().expect("drain")
    }

    fn send_line(&self, line: &str) -> bool {
        use std::io::Write;
        let mut running = self.running.lock().expect("running");
        if let Some(r) = running.as_mut()
            && r.exited.is_none()
            && let Some(w) = &mut r.stdin
        {
            if writeln!(w, "{line}").and_then(|_| w.flush()).is_ok() {
                return true;
            }
            r.stdin = None;
        }
        false
    }

    fn spawn(&self, l: &Launch, log: &Log, ctx: &egui::Context) -> std::io::Result<()> {
        let mut cmd = Command::new(&l.exe);
        cmd.args(&l.args)
            .current_dir(l.exe.parent().unwrap_or(Path::new(".")))
            .env("NO_COLOR", "1")
            .env("ERS_LOG", &l.log_filter)
            .env_remove("ERS_REPLAY_KEY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(k) = &l.replay_key {
            cmd.env("ERS_REPLAY_KEY", k);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = cmd.spawn()?;
        if let Some(o) = child.stdout.take() {
            pump(o, log.clone(), ctx.clone(), self.hidden.clone());
        }
        if let Some(e) = child.stderr.take() {
            pump(e, log.clone(), ctx.clone(), self.hidden.clone());
        }
        let stdin = child.stdin.take();
        *self.running.lock().expect("running") = Some(Running { child, stdin, exited: None });
        *self.launch.lock().expect("launch") = Some(l.clone());
        Ok(())
    }

    /// Ends the server now. `keep_drain`: for "Update now", the update still
    /// goes in and the servers start again; a plain Stop cancels that.
    fn kill(&self, log: &Log, keep_drain: bool) -> bool {
        if !keep_drain {
            *self.drain.lock().expect("drain") = None;
        }
        let mut running = self.running.lock().expect("running");
        let Some(r) = running.as_mut().filter(|r| r.exited.is_none()) else { return false };
        let _ = r.child.kill();
        let _ = r.child.wait();
        r.exited = Some("stopped".into());
        push(log, "— stopped —".into());
        true
    }

    /// The server's exit, once: its message.
    fn reap(&self, log: &Log) -> Option<String> {
        let mut running = self.running.lock().expect("running");
        let r = running.as_mut().filter(|r| r.exited.is_none())?;
        let st = r.child.try_wait().ok()??;
        let msg = st.code().map_or("ended".into(), |c| format!("exited (code {c})"));
        push(log, format!("— {msg} —"));
        r.exited = Some(msg.clone());
        Some(msg)
    }

    /// Ask the running server to drain for the update `tag`.
    fn begin_drain(&self, log: &Log, tag: &str) {
        if self.draining_since().is_some() || !self.send_line("drain") {
            return;
        }
        *self.drain.lock().expect("drain") = Some(Instant::now());
        push(log, format!("— {tag} downloaded: running matches take nobody new and finish first; then the update goes in and the servers start again —"));
    }
}

/// How often the steward asks GitHub for a new release (the launcher also
/// asks once as it starts).
const CHECK_EVERY: Duration = Duration::from_secs(10 * 60);

/// Ask the window to redraw, unless it is hidden to the tray. On Windows a
/// redraw asked of a hidden window is never delivered, and eframe then polls
/// its event loop nonstop (a whole core) until the window is shown again.
/// Showing it redraws anyway.
fn redraw(ctx: &egui::Context, hidden: &AtomicBool) {
    if !hidden.load(Ordering::Relaxed) {
        ctx.request_repaint();
    }
}

/// The update steward: checks for releases, drains a running server when one
/// is downloaded, installs it once the server is gone, and starts the servers
/// again (or the new launcher, when the launcher itself changed).
fn steward(shared: Arc<Shared>, updater: update::Updater, log: Log, ctx: egui::Context, bridge: Arc<tray::Bridge>, me: Option<PathBuf>) {
    use update::Status;
    let mut next_check = Instant::now() + CHECK_EVERY;
    loop {
        std::thread::sleep(Duration::from_secs(2));
        if let Some(msg) = shared.reap(&log) {
            *shared.notice.lock().expect("notice") = Some(format!("Server {msg}."));
            redraw(&ctx, &shared.hidden);
        }
        let live = shared.live();
        let auto = shared.auto_update.load(Ordering::Relaxed);
        let status = updater.status();
        if auto && Instant::now() >= next_check {
            next_check = Instant::now() + CHECK_EVERY;
            if !updater.busy() && !matches!(status, Status::Ready(_) | Status::Installed { restart: true, .. }) {
                let (c, h) = (ctx.clone(), shared.hidden.clone());
                updater.check(exe_dir(), false, move || redraw(&c, &h));
            }
        }
        let Status::Ready(tag) = status else { continue };
        if live {
            if auto {
                shared.begin_drain(&log, &tag);
                redraw(&ctx, &shared.hidden);
            }
            continue;
        }
        // The server is gone (drained, stopped or never started): in it goes.
        updater.install_pending(&exe_dir());
        let resume = shared.drain.lock().expect("drain").take().is_some();
        let launch = shared.launch.lock().expect("launch").clone();
        let hidden = shared.hidden.load(Ordering::Relaxed);
        match updater.status() {
            Status::Installed { restart: true, .. } => {
                // The launcher itself changed: start the new one, and close this one.
                let Some(me) = &me else { continue };
                let mut cmd = Command::new(me);
                if resume {
                    cmd.arg("--start");
                }
                if hidden {
                    cmd.arg("--hidden");
                }
                cmd.current_dir(exe_dir());
                match cmd.spawn() {
                    Ok(_) => {
                        push(&log, format!("— updated to {tag}: the new launcher takes over —"));
                        bridge.request_quit();
                    }
                    Err(e) => {
                        push(&log, format!("— updated to {tag}, but the new launcher did not start ({e}): start it yourself —"));
                        *shared.notice.lock().expect("notice") = Some(format!("Updated to {tag}: restart the launcher"));
                    }
                }
            }
            s => {
                if let Status::Failed(e) = &s {
                    push(&log, format!("— the update did not go in ({e}) —"));
                }
                if resume && let Some(l) = launch {
                    let what = if matches!(s, Status::Installed { .. }) { format!("updated to {tag}") } else { "still on the old version".to_string() };
                    match shared.spawn(&l, &log, &ctx) {
                        Ok(()) => {
                            push(&log, format!("— {what}: servers started again —"));
                            *shared.notice.lock().expect("notice") = Some("Running.".into());
                        }
                        Err(e) => *shared.notice.lock().expect("notice") = Some(format!("Could not start again after the update: {e}")),
                    }
                }
            }
        }
        redraw(&ctx, &shared.hidden);
    }
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\u{1b}' {
            if it.peek() == Some(&'[') {
                it.next();
                for d in it.by_ref() {
                    if d.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

type Log = Arc<Mutex<VecDeque<String>>>;

/// This run's log file (`logs/server-<unix time>.log` next to the launcher).
static LOG_FILE: Mutex<Option<std::fs::File>> = Mutex::new(None);
/// Log files kept; older ones are deleted when a server starts.
const LOG_FILES_KEPT: usize = 20;

/// Start a new log file for a server run, deleting the oldest past the limit.
fn open_log_file() -> Option<PathBuf> {
    let dir = exe_dir().join("logs");
    std::fs::create_dir_all(&dir).ok()?;
    let mut old: Vec<PathBuf> = std::fs::read_dir(&dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("server-") && n.ends_with(".log")))
        .collect();
    old.sort();
    while old.len() >= LOG_FILES_KEPT {
        let _ = std::fs::remove_file(old.remove(0));
    }
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let path = dir.join(format!("server-{secs}.log"));
    let file = std::fs::File::create(&path).ok()?;
    *LOG_FILE.lock().expect("log file") = Some(file);
    Some(path)
}

fn push(log: &Log, line: String) {
    // Keys and passwords never reach the window or the file.
    let line = line.split(' ').map(redact).collect::<Vec<_>>().join(" ");
    if let Some(f) = LOG_FILE.lock().expect("log file").as_mut() {
        use std::io::Write;
        let _ = writeln!(f, "{line}");
    }
    let mut l = log.lock().expect("log lock");
    if l.len() >= LOG_LINES {
        l.pop_front();
    }
    l.push_back(line);
}

fn pump(stream: impl Read + Send + 'static, log: Log, ctx: egui::Context, hidden: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let mut r = BufReader::new(stream);
        let mut buf = Vec::new();
        while matches!(r.read_until(b'\n', &mut buf), Ok(n) if n > 0) {
            push(&log, strip_ansi(String::from_utf8_lossy(&buf).trim_end()));
            buf.clear();
            // Redraw for new output, batched. Not while hidden: eframe still
            // runs and paints a hidden window's frames, so a busy log kept the
            // launcher drawing (on the software renderer) in the tray.
            if !hidden.load(Ordering::Relaxed) {
                ctx.request_repaint_after(Duration::from_millis(200));
            }
        }
    });
}

/// Hide passwords and keys in a URL's query.
fn redact(url: &str) -> String {
    let Some((base, q)) = url.split_once('?') else { return url.to_string() };
    let parts: Vec<String> = q
        .split('&')
        .map(|kv| match kv.split_once('=') {
            Some((k, _)) if ["password", "api_key", "token", "key", "auth"].contains(&k.to_ascii_lowercase().as_str()) => format!("{k}=•••"),
            _ => kv.to_string(),
        })
        .collect();
    format!("{base}?{}", parts.join("&"))
}

/// Writes a file whole or not at all (the sign-in: never half a token).
fn write_private(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)
}

fn exe_dir() -> PathBuf {
    std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)).unwrap_or_else(|| PathBuf::from("."))
}

/// The Windows sign-in startup entry (`HKCU\...\Run`): this launcher with
/// `--start --hidden`, or none.
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_NAME: &str = "Echo-RS";

fn set_start_with_windows(on: bool) -> Result<(), String> {
    if !cfg!(windows) {
        return Err("only on Windows".into());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = std::process::Command::new("reg");
    if on {
        cmd.args(["add", RUN_KEY, "/v", RUN_NAME, "/t", "REG_SZ", "/d", &format!("\"{}\" --start --hidden", exe.display()), "/f"]);
    } else {
        cmd.args(["delete", RUN_KEY, "/v", RUN_NAME, "/f"]);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = cmd.output().map_err(|e| e.to_string())?;
    // Deleting an entry that is not there is fine.
    if out.status.success() || !on {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

fn server_exe_name() -> &'static str {
    if cfg!(windows) { "echo-rust-server.exe" } else { "echo-rust-server" }
}

fn find_server() -> Option<PathBuf> {
    let d = exe_dir();
    [d.join(server_exe_name()), d.join("..").join(server_exe_name()), d.join("../../../target/release").join(server_exe_name())]
        .into_iter()
        .find(|p| p.is_file())
}

/// Where the server writes its game servers' state every 2 s (`--status-file`).
fn status_path() -> PathBuf {
    exe_dir().join("server-status.json")
}

fn setup_path() -> PathBuf {
    exe_dir().join("launcher-setup.json")
}

struct App {
    setup: Setup,
    /// The game rules the running server last took (`--balance` at start,
    /// then each "Apply now"): the Rules page offers to apply any change.
    applied_balance: Option<serde_json::Map<String, serde_json::Value>>,
    shared: Arc<Shared>,
    /// From `--start` / `--hidden` (the launcher restarting after an update):
    /// done on the first frame.
    autostart: bool,
    autohide: bool,
    log: Log,
    status: String,
    ctx: egui::Context,
    bridge: std::sync::Arc<tray::Bridge>,
    tray: Option<tray::Tray>,
    hidden: bool,
    page: Page,
    /// The connection settings are open on the Settings page.
    edit_connection: bool,
    settings: settings::State,
    updater: update::Updater,
    /// The playit.gg help window is open.
    playit_help: bool,
    /// The status file as last read, and when.
    servers: (Option<Instant>, Option<serde_json::Value>),
    /// Games page, per running match (by UDP port): the rule picked in its
    /// editor and the value typed for it.
    match_edit: std::collections::HashMap<u64, (usize, i32)>,
    /// The replay bot key this launcher was given, and a link in progress.
    linked: Option<replays::Linked>,
    /// The Discord sign-in going on, and its cancel switch.
    sign_in: Arc<Mutex<echovrce::Flow>>,
    sign_in_cancel: Arc<std::sync::atomic::AtomicBool>,
    link: replays::LinkState,
    /// The guild list being fetched (`--list-guilds`): busy, or what went wrong.
    guild_fetch: Arc<Mutex<GuildFetch>>,
}

#[derive(Default, Clone)]
struct GuildFetch {
    busy: bool,
    tried: bool,
    error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Home,
    Games,
    Balance,
    Settings,
}

impl App {
    fn new(cc: &eframe::CreationContext) -> Self {
        let mut setup: Setup = std::fs::read_to_string(setup_path()).ok().and_then(|t| serde_json::from_str(t.trim_start_matches(BOM)).ok()).unwrap_or_default();
        // Saved before first-run setup existed, with a working config: done.
        if !setup.configured && matches!(setup.parse(), Parsed::Ok(_)) {
            setup.configured = true;
        }
        style(&cc.egui_ctx, setup.theme);
        let bridge = tray::Bridge::new(cc.egui_ctx.clone());
        #[cfg(windows)]
        {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(h) = cc.window_handle()
                && let RawWindowHandle::Win32(w) = h.as_raw()
            {
                bridge.set_hwnd(w.hwnd.get());
            }
        }
        let setup: Setup = setup;
        // This executable's path, taken before an update can rename it aside.
        let me = std::env::current_exe().ok();
        update::clean_old(&exe_dir());
        let updater = update::Updater::default();
        let shared = Arc::new(Shared::default());
        if setup.auto_update {
            let (ctx, hidden) = (cc.egui_ctx.clone(), shared.hidden.clone());
            updater.check(exe_dir(), false, move || redraw(&ctx, &hidden));
        }
        shared.auto_update.store(setup.auto_update, Ordering::Relaxed);
        let log: Log = Arc::default();
        {
            let (shared, updater, log, ctx, bridge) = (shared.clone(), updater.clone(), log.clone(), cc.egui_ctx.clone(), bridge.clone());
            std::thread::Builder::new().name("update-steward".into()).spawn(move || steward(shared, updater, log, ctx, bridge, me)).ok();
        }
        let args: Vec<String> = std::env::args().skip(1).collect();
        Self {
            setup,
            applied_balance: None,
            shared,
            autostart: args.iter().any(|a| a == "--start"),
            autohide: args.iter().any(|a| a == "--hidden"),
            log,
            status: String::new(),
            ctx: cc.egui_ctx.clone(),
            bridge,
            tray: None,
            hidden: false,
            page: Page::Home,
            edit_connection: false,
            settings: settings::State::default(),
            updater,
            playit_help: false,
            servers: (None, None),
            match_edit: Default::default(),
            linked: replays::load_key(),
            sign_in: Default::default(),
            sign_in_cancel: Default::default(),
            link: Default::default(),
            guild_fetch: Default::default(),
        }
    }

    /// The update line under the header: what the updater is doing, and its controls.
    fn update_row(&mut self, ui: &mut egui::Ui, live: bool) {
        use update::Status;
        let draining = self.shared.draining_since();
        // (short text, colour, detail on hover)
        let (text, color, detail) = match self.updater.status() {
            Status::Ready(t) if live && draining.is_some() => {
                let mins = draining.map_or(0, |d| d.elapsed().as_secs() / 60);
                (
                    format!("Updating to {t}: waiting for the running matches to empty ({mins} min)"),
                    c_amber(),
                    Some("Running matches take nobody new and play on until their players leave; idle game servers have stopped. Then the update goes in and the servers start again on their own.".to_string()),
                )
            }
            Status::Ready(t) if live && self.setup.auto_update => (format!("{t} ready: updating once the running matches are over"), c_amber(), None),
            Status::Ready(t) if live => (format!("{t} ready"), c_amber(), Some("Update when empty: running matches finish first, then the servers restart on the new version.".to_string())),
            Status::Ready(t) => (format!("Installing {t}…"), c_amber(), None),
            Status::Idle => ("Not checked yet".to_string(), c_muted(), None),
            Status::Checking => ("Checking for updates…".to_string(), c_muted(), None),
            Status::UpToDate(t) => ("Up to date".to_string(), c_green(), Some(format!("Newest release on GitHub: {t}"))),
            Status::Downloading(t) => (format!("Downloading {t}…"), c_amber(), None),
            Status::Installed { tag, restart: true } => (format!("Updated to {tag}: restarting the launcher…"), c_green(), None),
            Status::Installed { tag, restart: false } => (format!("Updated to {tag}"), c_green(), None),
            Status::Failed(e) => ("Update check failed".to_string(), c_red(), Some(e)),
        };
        let busy = self.updater.busy();
        {
            {
                ui.horizontal(|ui| {
                    if busy {
                        ui.add(egui::Spinner::new().size(12.0).color(c_muted()));
                    } else {
                        let (r, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                        ui.painter().circle_filled(r.center(), 4.0, color);
                    }
                    let l = ui.label(RichText::new(text).size(13.0).color(if color == c_muted() { c_muted() } else { c_text() }));
                    if let Some(d) = detail {
                        l.on_hover_text(d);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let small = |t: &str| egui::Button::new(RichText::new(t).size(12.5)).corner_radius(6).min_size(egui::vec2(0.0, 24.0));
                        if let Status::Ready(tag) = self.updater.status()
                            && live
                        {
                            if draining.is_some() {
                                if ui.add(small("Update now")).on_hover_text("Stop the server now, players and all, and update").clicked() {
                                    self.shared.kill(&self.log, true);
                                    self.status = "Updating…".into();
                                }
                            } else if !self.setup.auto_update
                                && ui.add(small("Update when empty")).on_hover_text("Running matches take nobody new and finish first; then the update goes in and the servers start again").clicked()
                            {
                                self.shared.begin_drain(&self.log, &tag);
                            }
                            ui.add_space(6.0);
                        }
                        let check = small("Check now");
                        if ui.add_enabled(!busy, check).on_hover_text("Look for a newer release on GitHub now").clicked() {
                            let ctx = self.ctx.clone();
                            self.updater.check(exe_dir(), true, move || ctx.request_repaint());
                        }
                        ui.add_space(6.0);
                        let auto = ui
                            .checkbox(&mut self.setup.auto_update, RichText::new("Auto-update").size(12.5).color(c_muted()))
                            .on_hover_text("Check GitHub as the launcher starts and every 30 minutes. A new release goes in once the running matches are over: they take nobody new, idle servers stop, and the servers start again on the new version.");
                        if auto.changed() {
                            self.shared.auto_update.store(self.setup.auto_update, Ordering::Relaxed);
                            self.save();
                        }
                        if cfg!(windows) {
                            ui.add_space(6.0);
                            let boot = ui
                                .checkbox(&mut self.setup.start_with_windows, RichText::new("Start with Windows").size(12.5).color(c_muted()))
                                .on_hover_text("When you sign in to Windows, the launcher starts, starts the servers and goes to the tray.");
                            if boot.changed() {
                                if let Err(e) = set_start_with_windows(self.setup.start_with_windows) {
                                    push(&self.log, format!("Start with Windows: {e}"));
                                    self.setup.start_with_windows = !self.setup.start_with_windows;
                                }
                                self.save();
                            }
                        }
                    });
                });
            }
        }
    }

    fn live(&self) -> bool {
        self.shared.live()
    }

    fn save(&mut self) {
        if let Err(e) = std::fs::write(setup_path(), serde_json::to_string_pretty(&self.setup).unwrap_or_default()) {
            self.status = format!("Could not save settings: {e}");
        }
    }

    fn start(&mut self) {
        let Parsed::Ok(upstream) = self.setup.parse() else { return };
        let Some(exe) = find_server() else {
            self.status = format!("Can't find {} next to the launcher.", server_exe_name());
            return;
        };
        self.save();
        // Any free local port: only the game servers inside the server program use it.
        let hub = std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).map_or(7777, |a| a.port());
        let mut args = self.setup.args(&upstream, hub);
        args.extend(replays::args(&self.setup.replays, self.linked.as_ref()));
        let replay_key = (self.setup.replays.on && self.setup.replays.upload).then(|| self.linked.as_ref().map(|l| l.key.clone())).flatten();
        let _ = std::fs::remove_file(status_path());
        args.extend(["--status-file".into(), status_path().display().to_string()]);
        if !self.setup.balance.is_empty() {
            let path = balance_path();
            if let Err(e) = std::fs::write(&path, serde_json::to_string_pretty(&self.setup.balance).unwrap_or_default()) {
                self.status = format!("Could not write {}: {e}", path.display());
                return;
            }
            args.extend(["--balance".into(), path.display().to_string()]);
        }
        self.applied_balance = Some(self.setup.balance.clone());
        self.log.lock().expect("log").clear();
        let log_path = open_log_file();
        if let Some(p) = &log_path {
            push(&self.log, format!("(saving this log to {})", p.display()));
        }
        let shown: Vec<String> = args.iter().map(|a| redact(a)).collect();
        push(&self.log, format!("> {} {}", exe.display(), shown.join(" ")));
        // Debug lines (disc and touch decisions, pings, packet summaries)
        // only when asked for: they cost the server more than anything else.
        let log_filter = std::env::var("ERS_LOG").unwrap_or_else(|_| if self.setup.debug_log { "info,echo_rust_server=debug".into() } else { "info".into() });
        match self.shared.spawn(&Launch { exe, args, log_filter, replay_key }, &self.log, &self.ctx) {
            Ok(()) => self.status = "Running.".into(),
            Err(e) => self.status = format!("Could not start: {e}"),
        }
    }

    /// Tells a running server the new frame rate (its games switch at once).
    fn send_frame_hz(&mut self, hz: u32) {
        self.send_line(&format!("frame-hz {hz}"));
    }

    /// The Rules page's changes to the running server: the file written
    /// again and read again by the server (`rules-reload`), matches and all.
    fn apply_rules_live(&mut self) {
        let path = balance_path();
        let written = if self.setup.balance.is_empty() {
            std::fs::remove_file(&path).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) })
        } else {
            std::fs::write(&path, serde_json::to_string_pretty(&self.setup.balance).unwrap_or_default())
        };
        if let Err(e) = written {
            self.status = format!("Could not write {}: {e}", path.display());
            return;
        }
        self.send_line(&format!("rules-reload {}", path.display()));
        self.applied_balance = Some(self.setup.balance.clone());
        self.status = "Rules applied: running matches have them now.".into();
    }

    /// A command line for the running server's stdin.
    fn send_line(&mut self, line: &str) {
        self.shared.send_line(line);
    }

    fn stop(&mut self) {
        if self.shared.kill(&self.log, false) {
            self.status = "Stopped.".into();
        }
    }

    fn reap(&mut self) {
        if let Some(msg) = self.shared.reap(&self.log) {
            self.status = format!("Server {msg}.");
        }
        if let Some(n) = self.shared.notice.lock().expect("notice").take() {
            self.status = n;
        }
    }
}

/// Where the launcher keeps the game rules it gives the server.
fn balance_path() -> std::path::PathBuf {
    exe_dir().join("balance-settings.json")
}

// ---- Look ---------------------------------------------------------------

/// Light or dark: the window's colours follow it.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
enum Theme {
    Dark,
    Light,
}

static LIGHT: AtomicBool = AtomicBool::new(false);

struct Palette {
    bg: Color32,
    card: Color32,
    border: Color32,
    field: Color32,
    raised: Color32,
    hover: Color32,
    text: Color32,
    muted: Color32,
    accent: Color32,
    green: Color32,
    amber: Color32,
    red: Color32,
    log: Color32,
}

const DARK_PALETTE: Palette = Palette {
    bg: Color32::from_rgb(15, 17, 22),
    card: Color32::from_rgb(24, 27, 34),
    border: Color32::from_rgb(40, 45, 56),
    field: Color32::from_rgb(12, 14, 18),
    raised: Color32::from_rgb(34, 38, 48),
    hover: Color32::from_rgb(46, 52, 66),
    text: Color32::from_rgb(234, 237, 243),
    muted: Color32::from_rgb(140, 148, 166),
    accent: Color32::from_rgb(92, 142, 255),
    green: Color32::from_rgb(90, 200, 130),
    amber: Color32::from_rgb(235, 170, 60),
    red: Color32::from_rgb(235, 95, 95),
    log: Color32::from_rgb(172, 178, 194),
};

const LIGHT_PALETTE: Palette = Palette {
    bg: Color32::from_rgb(243, 245, 249),
    card: Color32::from_rgb(255, 255, 255),
    border: Color32::from_rgb(218, 223, 232),
    field: Color32::from_rgb(247, 248, 251),
    raised: Color32::from_rgb(236, 239, 245),
    hover: Color32::from_rgb(225, 230, 240),
    text: Color32::from_rgb(24, 28, 38),
    muted: Color32::from_rgb(104, 112, 130),
    accent: Color32::from_rgb(45, 100, 230),
    green: Color32::from_rgb(30, 145, 80),
    amber: Color32::from_rgb(190, 120, 10),
    red: Color32::from_rgb(205, 55, 60),
    log: Color32::from_rgb(60, 66, 80),
};

fn pal() -> &'static Palette {
    if LIGHT.load(Ordering::Relaxed) { &LIGHT_PALETTE } else { &DARK_PALETTE }
}

fn c_bg() -> Color32 {
    pal().bg
}
fn c_card() -> Color32 {
    pal().card
}
fn c_border() -> Color32 {
    pal().border
}
fn c_field() -> Color32 {
    pal().field
}
fn c_raised() -> Color32 {
    pal().raised
}
fn c_text() -> Color32 {
    pal().text
}
fn c_muted() -> Color32 {
    pal().muted
}
fn c_accent() -> Color32 {
    pal().accent
}
fn c_green() -> Color32 {
    pal().green
}
fn c_amber() -> Color32 {
    pal().amber
}
fn c_red() -> Color32 {
    pal().red
}
/// Text on an accent-filled button (white in both themes).
fn on_accent() -> Color32 {
    Color32::WHITE
}

fn style(ctx: &egui::Context, theme: Theme) {
    use egui::{CornerRadius, Stroke};
    LIGHT.store(theme == Theme::Light, Ordering::Relaxed);
    let mut v = if theme == Theme::Light { egui::Visuals::light() } else { egui::Visuals::dark() };
    v.panel_fill = c_bg();
    v.window_fill = c_card();
    v.extreme_bg_color = c_field();
    v.faint_bg_color = c_raised();
    v.override_text_color = Some(c_text());
    v.selection.bg_fill = c_accent().gamma_multiply(0.35);
    v.selection.stroke = Stroke::new(1.0_f32, c_accent());
    v.hyperlink_color = c_accent();
    v.window_corner_radius = CornerRadius::same(12);
    v.menu_corner_radius = CornerRadius::same(8);
    v.slider_trailing_fill = true;
    v.window_stroke = Stroke::new(1.0_f32, c_border());
    let r = CornerRadius::same(8);
    for (w, fill, stroke) in [
        (&mut v.widgets.noninteractive, c_card(), c_border()),
        (&mut v.widgets.inactive, c_raised(), c_border()),
        (&mut v.widgets.hovered, pal().hover, c_accent().gamma_multiply(0.6)),
        (&mut v.widgets.active, c_accent(), c_accent()),
        (&mut v.widgets.open, c_raised(), c_accent()),
    ] {
        w.bg_fill = fill;
        w.weak_bg_fill = fill;
        w.bg_stroke = Stroke::new(1.0_f32, stroke);
        w.corner_radius = r;
        w.expansion = 0.0;
        w.fg_stroke = Stroke::new(1.0_f32, c_text());
    }
    // egui draws bold text in the pressed-widget colour: keep it readable.
    v.widgets.active.fg_stroke = Stroke::new(1.0_f32, c_text());
    ctx.set_visuals(v);
    ctx.style_mut(|s| {
        s.spacing.item_spacing = egui::vec2(10.0, 10.0);
        s.spacing.button_padding = egui::vec2(14.0, 7.0);
        s.spacing.interact_size = egui::vec2(72.0, 30.0);
        s.spacing.slider_width = 300.0;
        for (t, size) in [
            (egui::TextStyle::Body, 15.0),
            (egui::TextStyle::Button, 15.0),
            (egui::TextStyle::Heading, 21.0),
            (egui::TextStyle::Small, 12.5),
            (egui::TextStyle::Monospace, 13.0),
        ] {
            if let Some(f) = s.text_styles.get_mut(&t) {
                f.size = size;
            }
        }
    });
}

/// A rounded panel with a small caption.
fn card<R>(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::default()
        .fill(c_card())
        .stroke(egui::Stroke::new(1.0_f32, c_border()))
        .corner_radius(12)
        .inner_margin(egui::Margin::same(18))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title.to_uppercase()).size(12.0).strong().extra_letter_spacing(1.2).color(c_muted()));
            ui.add_space(4.0);
            add(ui)
        })
        .inner
}

fn hint(ui: &mut egui::Ui, s: &str) {
    ui.label(RichText::new(s).size(12.5).color(c_muted()));
}

/// A row of options that act as one control.
fn segmented<T: PartialEq + Copy>(ui: &mut egui::Ui, value: &mut T, opts: &[(T, &str)]) {
    egui::Frame::default().fill(c_field()).corner_radius(9).inner_margin(egui::Margin::same(3)).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            for (v, l) in opts {
                let on = *value == *v;
                let b = egui::Button::new(RichText::new(*l).color(if on { on_accent() } else { c_muted() }).strong())
                    .fill(if on { c_accent() } else { Color32::TRANSPARENT })
                    .stroke(egui::Stroke::NONE)
                    .corner_radius(7)
                    .min_size(egui::vec2(104.0, 30.0));
                if ui.add(b).clicked() {
                    *value = *v;
                }
            }
        });
    });
}

/// Pills for excluding names from a list: an excluded one is red and struck through.
fn chips(ui: &mut egui::Ui, list: &[(&str, &str)], off: &mut Vec<String>) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
        for (n, l) in list {
            let excluded = off.iter().any(|m| m == n);
            let text = if excluded {
                RichText::new(format!("🗙  {l}")).color(c_red()).strikethrough()
            } else {
                RichText::new(format!("✔  {l}")).color(c_text())
            };
            let b = egui::Button::new(text)
                .fill(if excluded { c_red().gamma_multiply(0.14) } else { c_raised() })
                .stroke(egui::Stroke::new(1.0_f32, if excluded { c_red().gamma_multiply(0.5) } else { c_border() }))
                .corner_radius(20);
            if ui.add(b).on_hover_text(if excluded { "Excluded: click to allow" } else { "Allowed: click to exclude" }).clicked() {
                off.retain(|m| m != n);
                if !excluded {
                    off.push(n.to_string());
                }
            }
        }
    });
}


/// An arena match's rules as its RULES screen names them (the server's
/// `rules::API_NAMES`), with their range; `None`: on/off.
const MATCH_RULES: [(&str, Option<(i32, i32)>); 22] = [
    ("MINUTES", Some((0, 60))),
    ("SECONDS", Some((0, 59))),
    ("BLUE SCORE", Some((0, 99))),
    ("ORANGE SCORE", Some((0, 99))),
    ("DISC LOCATION", Some((0, 2))),
    ("GOAL STOPS TIME", None),
    ("RESPAWN TIME", Some((0, 99))),
    ("CATAPULT TIME", Some((0, 99))),
    ("ROUND COUNT", Some((1, 99))),
    ("ROUNDS PLAYED", Some((0, 1))),
    ("ROUND WAIT TIME", Some((0, 59))),
    ("CARRY POINTS OVER", None),
    ("BLUE ROUNDS WON", Some((0, 99))),
    ("ORANGE ROUNDS WON", Some((0, 99))),
    ("OVERTIME", Some((0, 2))),
    ("STANDARD CHASSIS", None),
    ("MERCY ENABLED", None),
    ("MERCY SCORE DIFF", Some((0, 99))),
    ("TEAM ONLY VOICE", None),
    ("DISC CURVE", None),
    ("SELF-GOALING", None),
    ("GOALIE PING ADV", None),
];

impl App {
    /// Games page, server running: each match now, with its own rules
    /// (`game-rule PORT RULE VALUE`: that match only, at once; the Balance
    /// tab's Apply changes every server) and whether god voice reaches it
    /// (`god-target`).
    fn running_matches(&mut self, ui: &mut egui::Ui) {
        if self.servers.0.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            self.servers = (Some(Instant::now()), std::fs::read_to_string(status_path()).ok().and_then(|t| serde_json::from_str(&t).ok()));
        }
        let servers = self.servers.1.as_ref().and_then(|d| d["servers"].as_array().cloned()).unwrap_or_default();
        let busy: Vec<serde_json::Value> = servers.into_iter().filter(|s| s["session"].is_object()).collect();
        let all_hear = !busy.is_empty() && busy.iter().all(|s| s["god_voice"].as_bool().unwrap_or(true));
        let mut lines: Vec<String> = Vec::new();
        card(ui, "Running matches", |ui| {
            hint(ui, "Change one match's rules while it is played, or speak to it alone with god voice. The Balance tab changes every server at once.");
            if busy.is_empty() {
                return hint(ui, "No matches right now.");
            }
            ui.horizontal(|ui| {
                ui.label(RichText::new("God voice").strong());
                ui.label(RichText::new(if all_hear { "every match hears it" } else { "only the matches marked below" }).color(c_muted()));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !all_hear && ui.button("Speak to all").clicked() {
                        lines.push("god-target all".into());
                    }
                });
            });
            for s in &busy {
                let port = s["port"].as_u64().unwrap_or(0);
                let x = &s["session"];
                ui.add_space(8.0);
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("UDP {port}")).strong());
                    ui.label(RichText::new(format!("{} · {}", x["mode"].as_str().unwrap_or("?"), x["map"].as_str().unwrap_or(""))).color(c_muted()));
                    if let Some(line) = score_line(&x["score"]) {
                        ui.label(RichText::new(line).color(c_accent()));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let hears = s["god_voice"].as_bool().unwrap_or(false);
                        if hears && !all_hear {
                            pill(ui, "🎙 god voice", c_green());
                        }
                        if ui.button("🎙 Speak only here").on_hover_text("God voice goes to this match alone; the others carry on undisturbed").clicked() {
                            lines.push(format!("god-target {port}"));
                        }
                    });
                });
                let rules = x["rules"].as_object();
                let Some(rules) = rules else {
                    hint(ui, "Its rules can't be changed here (only arena matches have them).");
                    continue;
                };
                let (pick, value) = self.match_edit.entry(port).or_insert((0, 0));
                ui.horizontal(|ui| {
                    let before = *pick;
                    egui::ComboBox::from_id_salt(("match-rule", port)).selected_text(MATCH_RULES[*pick].0).width(200.0).show_ui(ui, |ui| {
                        for (i, (n, _)) in MATCH_RULES.iter().enumerate() {
                            let now = rules.get(*n).and_then(|v| v.as_i64()).map_or(String::new(), |v| format!("  ({v})"));
                            ui.selectable_value(pick, i, format!("{n}{now}"));
                        }
                    });
                    let (name, range) = MATCH_RULES[*pick];
                    let current = rules.get(name).and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                    if *pick != before {
                        *value = current;
                    }
                    match range {
                        Some((lo, hi)) => {
                            ui.add(egui::DragValue::new(value).range(lo..=hi));
                        }
                        None => {
                            let mut on = *value != 0;
                            ui.checkbox(&mut on, "on");
                            *value = i32::from(on);
                        }
                    }
                    ui.label(RichText::new(format!("now {current}")).color(c_muted()));
                    if ui.add_enabled(*value != current, egui::Button::new("Apply to this match")).clicked() {
                        lines.push(format!("game-rule {port} {name} {value}"));
                    }
                });
            }
        });
        for l in lines {
            self.send_line(&l);
        }
    }

    fn servers_ui(&mut self, ui: &mut egui::Ui, live: bool) {
        if !live {
            return hint(ui, "The server isn't running. Press Start, and its game servers show here: who is in each, their ping, the match and its score, and the lobby ID.");
        }
        if self.servers.0.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            self.servers = (Some(Instant::now()), std::fs::read_to_string(status_path()).ok().and_then(|t| serde_json::from_str(&t).ok()));
        }
        let Some(doc) = self.servers.1.clone() else {
            return hint(ui, "Waiting for the server to list its game servers…");
        };
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let age = now.saturating_sub(doc["updated"].as_u64().unwrap_or(0));
        if age > 15 {
            pill(ui, &format!("Not updating (last {} ago); the server may be stopped", ago(age)), c_amber());
            ui.add_space(6.0);
        }
        let servers = doc["servers"].as_array().cloned().unwrap_or_default();
        let (busy, idle): (Vec<_>, Vec<_>) = servers.iter().partition(|s| s["session"].is_object());
        let players: usize = busy.iter().map(|s| s["session"]["players"].as_array().map_or(0, Vec::len)).sum();
        let plural = |n: usize| if n == 1 { "" } else { "s" };
        ui.label(
            RichText::new(format!(
                "{} game server{} · {} in use · {} waiting · {} player{}",
                servers.len(),
                plural(servers.len()),
                busy.len(),
                idle.len(),
                players,
                plural(players)
            ))
            .color(c_muted()),
        );
        ui.add_space(4.0);
        if busy.is_empty() {
            hint(ui, "No matches right now: every game server is waiting for players.");
        }
        for s in busy {
            server_card(ui, s);
            ui.add_space(10.0);
        }
        if !idle.is_empty() {
            let ports: Vec<String> = idle.iter().filter_map(|s| s["port"].as_u64()).map(|p| p.to_string()).collect();
            hint(ui, &format!("Waiting for players: UDP {}.", ports.join(", ")));
        }
    }
}

fn ago(secs: u64) -> String {
    if secs < 120 {
        format!("{secs} s")
    } else if secs < 7200 {
        format!("{} min", secs / 60)
    } else {
        format!("{} h", secs / 3600)
    }
}

fn clock(v: &serde_json::Value) -> Option<String> {
    let s = v.as_f64()? as u64;
    Some(format!("{}:{:02}", s / 60, s % 60))
}

fn team_color(team: &str) -> Color32 {
    match team {
        "blue" => Color32::from_rgb(90, 150, 255),
        "orange" => Color32::from_rgb(255, 150, 60),
        "spectator" | "moderator" => c_muted(),
        _ => c_text(),
    }
}

fn ping_color(ms: u64) -> Color32 {
    if ms < 90 {
        c_green()
    } else if ms < 160 {
        c_amber()
    } else {
        c_red()
    }
}

/// The match's score line, if it has one (a social lobby has none).
fn score_line(score: &serde_json::Value) -> Option<String> {
    if score.is_null() {
        return None;
    }
    let mut parts = Vec::new();
    if let (Some(b), Some(o)) = (score["blue"].as_u64(), score["orange"].as_u64()) {
        parts.push(format!("Blue {b} – {o} Orange"));
    }
    if let Some(r) = score["rounds"].as_array() {
        let n = |i: usize| r.get(i).and_then(|v| v.as_u64()).unwrap_or(0);
        parts.push(format!("Rounds: Blue {} – {} Orange", n(0), n(1)));
        if let Some(round) = score["round"].as_u64() {
            parts.push(format!("round {round}"));
        }
    }
    if let Some(c) = clock(&score["clock_s"]) {
        parts.push(format!("{c} left"));
    }
    if let Some(p) = score["phase"].as_str() {
        parts.push(p.to_lowercase());
    }
    Some(parts.join("  ·  "))
}

fn server_card(ui: &mut egui::Ui, s: &serde_json::Value) {
    let x = &s["session"];
    let title = format!("Server {} · UDP {}", s["instance"].as_u64().unwrap_or(0) + 1, s["port"].as_u64().unwrap_or(0));
    card(ui, &title, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new(x["mode"].as_str().unwrap_or("?")).size(17.0).strong());
            ui.label(RichText::new(x["map"].as_str().unwrap_or("")).color(c_muted()));
        });
        if let Some(line) = score_line(&x["score"]) {
            ui.label(RichText::new(line).size(15.0).color(c_accent()));
        }
        ui.add_space(4.0);
        let players = x["players"].as_array().cloned().unwrap_or_default();
        if players.is_empty() {
            hint(ui, "Nobody in it yet.");
        } else {
            egui::Grid::new(("players", s["instance"].as_u64())).num_columns(3).spacing([28.0, 4.0]).striped(true).show(ui, |ui| {
                for h in ["Player", "Team", "Ping"] {
                    ui.label(RichText::new(h).size(12.0).color(c_muted()));
                }
                ui.end_row();
                for p in &players {
                    let name = p["name"].as_str().filter(|n| !n.is_empty()).unwrap_or("(joining)");
                    let team = p["team"].as_str().unwrap_or("");
                    ui.label(RichText::new(name).strong());
                    ui.label(RichText::new(team).color(team_color(team)));
                    match p["ping_ms"].as_u64() {
                        Some(ms) => ui.label(RichText::new(format!("{ms} ms")).color(ping_color(ms))),
                        None => ui.label(RichText::new("–").color(c_muted())),
                    };
                    ui.end_row();
                }
            });
        }
        ui.add_space(6.0);
        let lobby = x["lobby"].as_str().unwrap_or("");
        ui.horizontal(|ui| {
            ui.label(RichText::new("Lobby ID").color(c_muted()));
            let mut text = lobby.to_string();
            ui.add(egui::TextEdit::singleline(&mut text).font(egui::TextStyle::Monospace).desired_width(330.0));
            if ui.button("Copy").on_hover_text("Copy the lobby ID").clicked() {
                ui.ctx().copy_text(lobby.to_string());
            }
        });
    });
}


/// playit.gg tunnel addresses as typed: `host:port` or `host:first-last`,
/// separated by commas, spaces or lines. One per game server, in order.
fn parse_tunnels(text: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for g in text.split([',', ' ', '\n', '\r', '\t', ';']).map(str::trim).filter(|g| !g.is_empty()) {
        let g = g.trim_start_matches("udp://");
        let Some((host, ports)) = g.rsplit_once(':') else {
            return Err(format!("\"{g}\" needs a port: copy the whole address, like name.gl.at.ply.gg:41234"));
        };
        if host.is_empty() || host.contains(['/', '&', '?', '#', '=']) {
            return Err(format!("\"{g}\" isn't an address"));
        }
        let port = |p: &str| p.trim().parse::<u16>().ok().filter(|&p| p > 0);
        let (a, b) = match ports.split_once('-') {
            Some((a, b)) => (port(a), port(b)),
            None => (port(ports), port(ports)),
        };
        let (Some(a), Some(b)) = (a, b) else {
            return Err(format!("\"{ports}\" in \"{g}\" isn't a port"));
        };
        if b < a || b - a >= 128 {
            return Err(format!("the port range in \"{g}\" must go upwards and hold at most 128 ports"));
        }
        out.extend((a..=b).map(|p| format!("{host}:{p}")));
    }
    Ok(out)
}

/// The "?" next to a setting: opens its help window.
fn help_button(ui: &mut egui::Ui, open: &mut bool, what: &str) {
    let b = egui::Button::new(RichText::new("?").strong().color(c_accent())).fill(c_field()).stroke(egui::Stroke::new(1.0_f32, c_accent().gamma_multiply(0.6))).corner_radius(20).min_size(egui::vec2(22.0, 22.0));
    if ui.add(b).on_hover_text(format!("How to set up {what}")).clicked() {
        *open = !*open;
    }
}

/// A numbered step in a help window.
fn step(ui: &mut egui::Ui, n: u32, title: &str, body: &str) {
    ui.horizontal_top(|ui| {
        ui.label(RichText::new(format!("{n}")).size(16.0).strong().color(c_accent()));
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(RichText::new(title).strong().color(c_text()));
            if !body.is_empty() {
                ui.label(RichText::new(body).size(12.5).color(c_muted()));
            }
        });
    });
    ui.add_space(8.0);
}

/// A label with a muted explanation under it.
fn field_label(ui: &mut egui::Ui, label: &str, help: &str) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 1.0;
        ui.label(RichText::new(label).color(c_text()));
        if !help.is_empty() {
            ui.label(RichText::new(help).size(12.0).color(c_muted()));
        }
    });
}

fn pill(ui: &mut egui::Ui, text: &str, color: Color32) {
    egui::Frame::default().fill(color.gamma_multiply(0.18)).corner_radius(20).inner_margin(egui::Margin::symmetric(12, 5)).show(ui, |ui| {
        // Laid out by hand, so it reads the same in right-to-left rows.
        let galley = ui.painter().layout_no_wrap(text.to_string(), egui::FontId::proportional(15.0), color);
        let (r, _) = ui.allocate_exact_size(egui::vec2(16.0 + galley.size().x, galley.size().y), egui::Sense::hover());
        ui.painter().circle_filled(egui::pos2(r.left() + 5.0, r.center().y), 4.5, color);
        ui.painter().galley(egui::pos2(r.left() + 16.0, r.top()), galley, color);
    });
}

fn big_button(text: &str, fill: Color32) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text.to_string()).size(17.0).strong().color(on_accent()))
        .fill(fill)
        .stroke(egui::Stroke::NONE)
        .corner_radius(10)
        .min_size(egui::vec2(140.0, 42.0))
}

impl App {
    /// The pasted config.json, checked as it is typed.
    fn config_section(&mut self, ui: &mut egui::Ui) {
        let mut choice = self.setup.sign_in();
        segmented(ui, &mut choice, &[(SignIn::Discord, "Sign in with Discord"), (SignIn::Config, "Paste a config")]);
        if choice != self.setup.sign_in() || self.setup.sign_in.is_none() {
            self.setup.sign_in = Some(choice);
        }
        ui.add_space(6.0);
        if choice == SignIn::Discord {
            self.discord_section(ui);
            self.hosting_section(ui);
            return;
        }
        let s = &mut self.setup;
        field_label(ui, "Backend config", "Paste your EchoVRCE (Nakama) or EchoRelay config.json. The game servers register with its serverdb_host.");
        ui.add(
            egui::TextEdit::multiline(&mut s.config_json)
                .code_editor()
                .desired_rows(6)
                .desired_width(f32::INFINITY)
                .margin(egui::Margin::same(10))
                .hint_text("{\n  \"serverdb_host\": \"ws://…/serverdb?…\",\n  …\n}"),
        );
        match s.parse() {
            Parsed::Empty => {}
            Parsed::Bad(e) => {
                ui.label(RichText::new(format!("🗙  {e}")).color(c_red()));
            }
            Parsed::Ok(u) => {
                ui.label(RichText::new(format!("✔  {}", redact(&u))).color(c_green()).size(13.0));
            }
        }
        self.hosting_section(ui);
    }

    /// EchoVRCE: which guilds to host for, and public matchmaking or
    /// allocate only.
    fn hosting_section(&mut self, ui: &mut egui::Ui) {
        ui.add_space(10.0);
        if self.setup.sign_in() == SignIn::Discord {
            self.guild_picker(ui);
        } else {
            field_label(ui, "Guilds", "Discord server IDs to host for, comma-separated. Empty: every guild where your account has the server host role. A guilds= already in the config's address wins.");
            ui.add(egui::TextEdit::singleline(&mut self.setup.guilds).desired_width(320.0).hint_text("all guilds you host for"));
        }
        ui.add_space(6.0);
        ui.checkbox(&mut self.setup.public_matchmaking, "Public matchmaking");
        hint(
            ui,
            if self.setup.public_matchmaking {
                "Players matchmaking in the public pool (the default region) can land on your servers, as well as /allocate and /create in your guilds."
            } else {
                "Allocate only: your servers are used only when someone uses /allocate or /create in a guild you host for. They stay out of public matchmaking."
            },
        );
    }

    /// Signed in with Discord: the guilds the account is in, to tick.
    fn guild_picker(&mut self, ui: &mut egui::Ui) {
        if account_on_file().is_none() {
            return;
        }
        let fetch = self.guild_fetch.lock().expect("guilds").clone();
        let list = guilds_on_file();
        if list.is_none() && !fetch.busy && !fetch.tried && !self.shared.live() {
            self.fetch_guilds();
        }
        field_label(ui, "Guilds", "The guilds to host for. EchoVRCE lets your servers host only where your account has the guild's server host role.");
        let mut chosen = guild_ids(&self.setup.guilds);
        let list = list.unwrap_or_default();
        let name_of = |id: &str| list.iter().find(|g| g.id == id).map_or(id.to_string(), |g| g.name.clone());
        let shown = if chosen.is_empty() { "All guilds you host for".to_string() } else { chosen.iter().map(|id| name_of(id)).collect::<Vec<_>>().join(", ") };
        let open_id = egui::Id::new("guilds-open");
        let mut open = ui.data(|d| d.get_temp::<bool>(open_id)).unwrap_or(false);
        let mut changed = false;
        ui.horizontal(|ui| {
            let b = ui.add(egui::Button::new(RichText::new(&shown).size(15.0)).min_size(egui::vec2(360.0, 30.0)));
            // The open/closed arrow, drawn: the font has no arrow glyphs.
            let c = egui::pos2(b.rect.right() - 16.0, b.rect.center().y);
            let pts = if open { vec![c + egui::vec2(-5.0, 3.0), c + egui::vec2(5.0, 3.0), c + egui::vec2(0.0, -3.0)] } else { vec![c + egui::vec2(-5.0, -3.0), c + egui::vec2(5.0, -3.0), c + egui::vec2(0.0, 3.0)] };
            ui.painter().add(egui::Shape::convex_polygon(pts, ui.visuals().text_color(), egui::Stroke::NONE));
            if b.clicked() {
                open = !open;
            }
            let live = self.shared.live();
            let r = ui.add_enabled(!fetch.busy && !live, egui::Button::new(RichText::new(if fetch.busy { "Listing…" } else { "Refresh" }).size(15.0)).min_size(egui::vec2(90.0, 30.0)));
            let r = if live { r.on_disabled_hover_text("The running server lists them at each start: stop it to list them now") } else { r.on_hover_text("Ask EchoVRCE which guilds your account is in") };
            if r.clicked() {
                self.fetch_guilds();
            }
        });
        if open {
            egui::Frame::group(ui.style()).inner_margin(egui::Margin::same(10)).show(ui, |ui| {
                ui.set_width(360.0);
                ui.spacing_mut().item_spacing.y = 8.0;
                ui.spacing_mut().icon_width = 20.0;
                ui.add_space(4.0);
                let mut all = chosen.is_empty();
                if ui.checkbox(&mut all, RichText::new("All guilds you host for").size(16.0)).changed() && all {
                    chosen.clear();
                    changed = true;
                }
                ui.separator();
                if list.is_empty() {
                    ui.label(RichText::new("No guilds listed yet: press Refresh").color(c_muted()));
                }
                for g in &list {
                    let mut on = chosen.contains(&g.id);
                    let label = if g.host { RichText::new(&g.name).size(16.0) } else { RichText::new(format!("{}  (no server host role)", g.name)).size(16.0).color(c_muted()) };
                    let r = ui.add_enabled(g.host || on, egui::Checkbox::new(&mut on, label)).on_hover_text(format!("Discord server ID {}", g.id));
                    if r.changed() {
                        if on {
                            chosen.push(g.id.clone());
                        } else {
                            chosen.retain(|x| x != &g.id);
                        }
                        changed = true;
                    }
            }
            });
        }
        ui.data_mut(|d| d.insert_temp(open_id, open));
        if changed {
            self.setup.guilds = chosen.join(",");
        }
        if let Some(e) = &fetch.error {
            ui.label(RichText::new(format!("🗙  {e}")).color(c_red()));
        } else if !list.is_empty() && !list.iter().any(|g| g.host) {
            ui.label(RichText::new("Your account has the server host role in none of its guilds: ask a guild's admins for it.").color(c_red()));
        }
    }

    /// Lists the account's guilds with the server (`--list-guilds`), which
    /// renews the sign-in as it does when it runs: never while it runs.
    fn fetch_guilds(&mut self) {
        let Some(exe) = find_server() else {
            self.guild_fetch.lock().expect("guilds").error = Some("The server program isn't next to the launcher.".into());
            return;
        };
        if self.shared.live() {
            return;
        }
        *self.guild_fetch.lock().expect("guilds") = GuildFetch { busy: true, tried: true, error: None };
        let (state, ctx) = (self.guild_fetch.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let mut cmd = Command::new(&exe);
            cmd.args(["--account-file", &account_path().display().to_string(), "--list-guilds"])
                .current_dir(exe.parent().unwrap_or(Path::new(".")))
                .env("NO_COLOR", "1")
                .env("ERS_LOG", "warn")
                .stdin(Stdio::null());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
            }
            let error = match cmd.output() {
                Ok(o) if o.status.success() && String::from_utf8_lossy(&o.stdout).lines().any(|l| l.starts_with("GUILDS ")) => None,
                Ok(o) => {
                    let text = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
                    let last = text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("no details").trim().to_string();
                    Some(format!("Couldn't list your guilds: {}", last.chars().take(200).collect::<String>()))
                }
                Err(e) => Some(format!("Couldn't run the server to list your guilds: {e}")),
            };
            *state.lock().expect("guilds") = GuildFetch { busy: false, tried: true, error };
            ctx.request_repaint();
        });
    }

    /// Sign in with Discord: a code approved on echovrce.com.
    fn discord_section(&mut self, ui: &mut egui::Ui) {
        hint(ui, "Your game servers sign in as your EchoVRCE account: approve a code on echovrce.com with Discord, and the server keeps the sign-in renewed. No password or config needed.");
        ui.add_space(6.0);
        let flow = self.sign_in.lock().expect("flow").clone();
        let busy = matches!(flow, echovrce::Flow::Asking | echovrce::Flow::Waiting { .. });
        let on_file = account_on_file();
        ui.horizontal(|ui| {
            match &on_file {
                Some((name, _)) => {
                    ui.label(RichText::new(format!("✔  Signed in{}", if name.is_empty() { String::new() } else { format!(" as {name}") })).color(c_green()));
                }
                None => {
                    ui.label(RichText::new("Not signed in").color(c_muted()));
                }
            }
            if !busy {
                let label = if on_file.is_some() { "Sign in again" } else { "Sign in with Discord" };
                if ui.add(big_button(label, c_accent())).on_hover_text("Opens echovrce.com in your browser: sign in with Discord there and approve the code").clicked() {
                    self.start_sign_in();
                }
                if on_file.is_some() && ui.small_button("Sign out").on_hover_text("Forget the sign-in on this PC").clicked() {
                    let _ = std::fs::remove_file(account_path());
                    *self.sign_in.lock().expect("flow") = echovrce::Flow::Idle;
                }
            }
        });
        match &flow {
            echovrce::Flow::Asking => hint(ui, "Asking EchoVRCE for a code…"),
            echovrce::Flow::Waiting { code, url, until } => {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("Approve this code on echovrce.com:");
                    ui.label(RichText::new(code).monospace().strong().size(18.0));
                });
                ui.horizontal(|ui| {
                    if ui.button("Open the page again").clicked() {
                        echovrce::open(url);
                    }
                    if ui.button("Cancel").clicked() {
                        self.sign_in_cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    let left = until.saturating_duration_since(std::time::Instant::now()).as_secs();
                    hint(ui, &format!("Waiting for the approval ({}:{:02} left)", left / 60, left % 60));
                });
                ui.ctx().request_repaint_after(Duration::from_secs(1));
            }
            echovrce::Flow::Failed(e) => {
                ui.label(RichText::new(format!("🗙  {e}")).color(c_red()));
            }
            echovrce::Flow::Done { .. } | echovrce::Flow::Idle => {}
        }
    }

    fn start_sign_in(&mut self) {
        self.sign_in_cancel.store(false, std::sync::atomic::Ordering::SeqCst);
        let ctx = self.ctx.clone();
        echovrce::sign_in(self.sign_in.clone(), self.sign_in_cancel.clone(), move || ctx.request_repaint(), move |ok| {
            write_private(&account_path(), ok.file.as_bytes()).map_err(|e| format!("Couldn't save the sign-in: {e}"))
        });
    }

    /// How players reach this PC: ports opened by the router, or playit.gg.
    fn network_section(&mut self, ui: &mut egui::Ui) {
        let s = &mut self.setup;
        let playit_help = &mut self.playit_help;
        field_label(ui, "How players reach you", "");
        ui.horizontal(|ui| {
            let mut playit = s.playit;
            segmented(ui, &mut playit, &[(false, "Open ports"), (true, "playit.gg")]);
            s.playit = playit;
            help_button(ui, playit_help, "playit.gg");
        });
        if s.playit {
            hint(ui, "For when ports can't be opened (Starlink, mobile internet, a router you can't change). Paste each tunnel's public address, in order: commas or one per line.");
            ui.add(
                egui::TextEdit::multiline(&mut s.playit_addrs)
                    .code_editor()
                    .desired_rows(2)
                    .desired_width(f32::INFINITY)
                    .hint_text("name.gl.at.ply.gg:41234"),
            );
            match parse_tunnels(&s.playit_addrs) {
                Ok(t) if t.is_empty() => {
                    ui.horizontal(|ui| {
                        hint(ui, "Not set up yet?");
                        if ui.link("Show me how").clicked() {
                            *playit_help = true;
                        }
                    });
                }
                Ok(t) => {
                    let n = (t.len() as u32).min(s.max_games.max(1));
                    egui::Grid::new("tunnels").num_columns(2).spacing([14.0, 3.0]).show(ui, |ui| {
                        for (i, addr) in t.iter().take(n as usize).enumerate() {
                            ui.label(RichText::new(format!("Game server {}", i + 1)).size(12.5).color(c_muted()));
                            ui.label(RichText::new(format!("{addr}  →  UDP {}", u32::from(s.udp_port) + i as u32)).size(12.5).color(c_green()));
                            ui.end_row();
                        }
                    });
                    if t.len() as u32 > n {
                        hint(ui, &format!("{} more address{} than game servers: raise the count on Games to use them.", t.len() as u32 - n, if t.len() as u32 - n == 1 { "" } else { "es" }));
                    } else if s.max_games > n {
                        hint(ui, &format!("Only {n} game server{} will run: one per tunnel address.", if n == 1 { "" } else { "s" }));
                    }
                }
                Err(e) => {
                    ui.label(RichText::new(format!("🗙  {e}")).color(c_red()));
                }
            }
        } else {
            ui.checkbox(&mut s.upnp, "Ask the router to open the ports (UPnP)");
            hint(ui, "Needs UPnP on in the router; otherwise forward the UDP ports below yourself. Behind carrier-grade NAT (Starlink, most mobile) neither works: use playit.gg.");
        }
        ui.add_space(4.0);
        egui::Grid::new("net").num_columns(2).spacing([24.0, 10.0]).min_col_width(150.0).show(ui, |ui| {
            field_label(ui, "First UDP port", &format!("Uses UDP {}–{}", s.udp_port, s.udp_last()));
            ui.add(egui::DragValue::new(&mut s.udp_port).range(1..=65535));
            ui.end_row();
            if !s.playit {
                field_label(ui, "Public IP", "Empty: found automatically");
                ui.add(egui::TextEdit::singleline(&mut s.public_ip).desired_width(160.0).hint_text("auto"));
                ui.end_row();
            }
            field_label(ui, "Region", "One or more, comma-separated; default (public matchmaking) is included while Public matchmaking is on");
            ui.add(egui::TextEdit::singleline(&mut s.region).desired_width(160.0));
            ui.end_row();
        });
    }

    /// First run: the connection, then the tabs.
    fn first_run(&mut self, ui: &mut egui::Ui) {
        let problems = self.setup.problems();
        ui.vertical_centered(|ui| {
            ui.add_space(8.0);
            ui.label(RichText::new("Welcome").size(26.0).strong());
            ui.label(RichText::new("Three things and your servers are ready to host. You can change them later in Settings.").color(c_muted()));
        });
        ui.add_space(14.0);
        card(ui, "1 · Your backend", |ui| self.config_section(ui));
        ui.add_space(12.0);
        card(ui, "2 · Network", |ui| self.network_section(ui));
        ui.add_space(12.0);
        card(ui, "3 · Game servers", |ui| {
            let s = &mut self.setup;
            ui.horizontal(|ui| {
                field_label(ui, "How many run at once", "Each hosts one match; they wait for players");
                ui.add(egui::DragValue::new(&mut s.max_games).range(1..=128));
            });
        });
        ui.add_space(16.0);
        ui.vertical_centered(|ui| {
            let ready = problems.is_empty();
            if ui.add_enabled(ready, big_button("Save and continue", if ready { c_accent() } else { c_raised() })).clicked() {
                self.setup.configured = true;
                self.save();
                self.page = Page::Home;
            }
            for p in problems {
                ui.label(RichText::new(format!("⚠  {p}")).color(c_amber()));
            }
        });
    }

    /// Games: how many, how fast, which modes and maps.
    fn games(&mut self, ui: &mut egui::Ui, live: bool) {
        let hz_before = self.setup.frame_hz;
        let servers_before = self.setup.game_count();
        let s = &mut self.setup;
        card(ui, "Game servers", |ui| {
            ui.horizontal(|ui| {
                field_label(ui, "How many run at once", "All of them run, waiting for players");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add(egui::DragValue::new(&mut s.max_games).range(1..=128));
                });
            });
            if live {
                hint(ui, "Raising it starts more at once. Lowering it stops empty ones right away, and ones with a match once it ends.");
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Frame rate").strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new(format!("{} Hz", s.frame_hz)).size(20.0).strong().color(c_accent()));
                });
            });
            ui.spacing_mut().slider_width = ui.available_width();
            ui.add(egui::Slider::new(&mut s.frame_hz, 10..=240).show_value(false));
            hint(ui, "How often each game updates the disc, players and rules. 120 Hz is the default and what native public servers run; comp servers run 180. Higher is smoother but costs more CPU and bandwidth. Applies to running games at once.");
        });
        ui.add_space(12.0);
        ui.add_enabled_ui(!live, |ui| {
            card(ui, "Game modes", |ui| {
                segmented(ui, &mut s.mode_choice, &[(ModeChoice::All, "All"), (ModeChoice::OnlyOne, "Only one"), (ModeChoice::Exclude, "Exclude")]);
                match s.mode_choice {
                    ModeChoice::All => hint(ui, "Every mode can be hosted."),
                    ModeChoice::OnlyOne => {
                        let label = MODES.iter().find(|(n, _)| *n == s.only_mode).map_or("Pick a mode", |(_, l)| *l);
                        egui::ComboBox::from_id_salt("only").selected_text(label).width(240.0).show_ui(ui, |ui| {
                            for (n, l) in MODES {
                                ui.selectable_value(&mut s.only_mode, n.to_string(), *l);
                            }
                        });
                    }
                    ModeChoice::Exclude => chips(ui, MODES, &mut s.excluded_modes),
                }
            });
            ui.add_space(12.0);
            card(ui, "Maps", |ui| {
                hint(ui, "Click a map to exclude it.");
                chips(ui, MAPS, &mut s.excluded_maps);
            });
            if live {
                hint(ui, "Modes and maps can be changed while the server is stopped.");
            }
        });
        if live {
            ui.add_space(12.0);
            self.running_matches(ui);
        }
        // A running server switches its games to the new rate at once.
        if self.setup.frame_hz != hz_before {
            self.send_frame_hz(self.setup.frame_hz);
        }
        // And starts more game servers when the numbers go up.
        let n = self.setup.game_count();
        if n != servers_before {
            self.send_line(&format!("servers {n} {n}"));
        }
    }

    /// Settings: the connection (folded once set up), server options, look.
    fn settings_page(&mut self, ui: &mut egui::Ui, live: bool) {
        let ok = matches!(self.setup.parse(), Parsed::Ok(_));
        card(ui, "Connection", |ui| {
            if self.edit_connection || !ok {
                ui.add_enabled_ui(!live, |ui| {
                    self.config_section(ui);
                    ui.add_space(8.0);
                    self.network_section(ui);
                });
                if ok && ui.button("Done").clicked() {
                    self.edit_connection = false;
                    self.save();
                }
            } else {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        let backend = match self.setup.parse() {
                            Parsed::Ok(u) => redact(&u),
                            _ => String::new(),
                        };
                        ui.label(RichText::new(format!("✔  {backend}")).color(c_green()));
                        let reach = if self.setup.playit { "playit.gg".to_string() } else if self.setup.upnp { "open ports (UPnP)".into() } else { "open ports".into() };
                        hint(ui, &format!("UDP {}–{} · {} · region {}", self.setup.udp_port, self.setup.udp_last(), reach, self.setup.region.trim()));
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let edit = ui.add_enabled(!live, egui::Button::new("Edit"));
                        if edit.on_disabled_hover_text("Stop the server to change the connection").clicked() {
                            self.edit_connection = true;
                        }
                    });
                });
            }
        });
        ui.add_space(12.0);
        let s = &mut self.setup;
        ui.add_enabled_ui(!live, |ui| {
            card(ui, "Server options", |ui| {
                let opt = |ui: &mut egui::Ui, on: &mut bool, title: &str, help: &str| {
                    ui.checkbox(on, RichText::new(title).strong());
                    ui.indent(title, |ui| hint(ui, help));
                };
                opt(ui, &mut s.echocombat, "EchoCombat", "Answers the EchoCombat mod. Off, players with the mod get stock Combat: its new gear is hidden.");
                opt(ui, &mut s.event_drive, "Faster player updates", "Sends other players' movement as it arrives instead of waiting for the next game frame: about half the delay, and more even. Each player gets about 40% more packets.");
                opt(ui, &mut s.allow_8v8, "Allow 8v8", "Up to 8 players a team instead of 5. The 6th to 8th share their team's five spawn points, and the in-game scoreboard may only list five a team.");
                opt(ui, &mut s.debug_log, "Debug logging", "Logs everything: every grab, shot, explosion, gear use, ping and packet summary. Off, the log keeps to what matters: players joining and leaving, matches, goals, kills, the backend and errors. Only for tracking down a problem: it fills the log fast.");
                ui.add_space(4.0);
                ui.label(RichText::new("Cheat checks").strong());
                segmented(ui, &mut s.cheat_checks, &[(CheatChecks::Off, "Off"), (CheatChecks::Log, "Log"), (CheatChecks::Enforce, "Enforce")]);
                hint(ui, match s.cheat_checks {
                    CheatChecks::Off => "Clients' shots, hits and movement aren't checked.",
                    CheatChecks::Log => "Impossible damage, fire rate, hits far from their target, hits through walls, speed over 100 m/s and disc throws over 18.95 m/s are written to the server log. Nothing is changed.",
                    CheatChecks::Enforce => "As Log, and impossible damage is capped, shots over the fire rate are dropped and hits far from their target do nothing. Hits through walls, speed and throws are only logged.",
                });
                if live {
                    hint(ui, "These apply at the next start.");
                }
            });
        });
        ui.add_space(12.0);
        self.replays_card(ui, live);
        ui.add_space(12.0);
        card(ui, "Appearance", |ui| {
            let before = self.setup.theme;
            segmented(ui, &mut self.setup.theme, &[(Theme::Dark, "🌙  Dark"), (Theme::Light, "☀  Light")]);
            if self.setup.theme != before {
                style(ui.ctx(), self.setup.theme);
                self.save();
            }
        });
        ui.add_space(12.0);
        card(ui, "Updates", |ui| self.update_row(ui, live));
    }

    /// Settings: match replays, and sending them to the replay bot.
    fn replays_card(&mut self, ui: &mut egui::Ui, live: bool) {
        // A link that finished since the last frame.
        let finished = {
            let mut l = self.link.lock().expect("link");
            match &*l {
                replays::Link::Done(k) => {
                    let k = k.clone();
                    *l = replays::Link::Idle;
                    Some(Ok(k))
                }
                replays::Link::Failed(e) => Some(Err(e.clone())),
                _ => None,
            }
        };
        match finished {
            Some(Ok(k)) => {
                self.linked = Some(k);
                self.setup.replays.upload = true;
                self.save();
            }
            Some(Err(_)) if self.linked.is_none() && self.setup.replays.upload => {
                self.setup.replays.upload = false;
                self.save();
            }
            _ => {}
        }
        let link = self.link.lock().expect("link").clone();
        card(ui, "Replays", |ui| {
            let before = self.setup.replays.clone();
            ui.add_enabled_ui(!live, |ui| {
                let r = &mut self.setup.replays;
                ui.checkbox(&mut r.on, RichText::new("Record arena matches").strong());
                ui.indent("replays-on", |ui| {
                    hint(ui, "Each match is saved as a .butter file, which opens in the Demo Viewer and Spark: about 170 KB a minute of play.");
                });
                if r.on {
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label("Matches");
                        segmented(ui, &mut r.which, &[(replays::Which::All, "All"), (replays::Which::Public, "Public"), (replays::Which::Private, "Private")]);
                    });
                    ui.horizontal(|ui| {
                        ui.label("Frames a second");
                        egui::ComboBox::from_id_salt("replay-hz").selected_text(r.hz.to_string()).show_ui(ui, |ui| {
                            for hz in [30u32, 60, 90, 120] {
                                ui.selectable_value(&mut r.hz, hz, hz.to_string());
                            }
                        });
                        ui.add_space(12.0);
                        ui.label("Keep matches over");
                        ui.add(egui::DragValue::new(&mut r.min_secs).range(0..=3600).suffix(" s"));
                        ui.add_space(12.0);
                        ui.label("Delete after");
                        ui.add(egui::DragValue::new(&mut r.keep_days).range(0..=3650).custom_formatter(|v, _| if v == 0.0 { "never".into() } else { format!("{v} days") }));
                    });
                    ui.add_space(6.0);
                    let was = r.upload;
                    ui.checkbox(&mut r.upload, RichText::new("Send to replay bot").strong());
                    ui.indent("replays-bot", |ui| {
                        hint(ui, "Each kept replay is posted in the Echo-RS Discord with the score, players, goals and cheat-check flags, under your Discord name. Ticking it opens Discord in your browser: click Authorise and you're done.");
                    });
                    if r.upload && !was && self.linked.is_none() && !matches!(link, replays::Link::Starting | replays::Link::Waiting { .. }) {
                        replays::start_link(&self.link, ui.ctx());
                    }
                }
            });
            let r = &self.setup.replays;
            if r.on && r.upload {
                ui.indent("replays-link", |ui| match (&self.linked, &link) {
                    (_, replays::Link::Starting) => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Opening Discord…");
                        });
                    }
                    (_, replays::Link::Waiting { url }) => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Click Authorise in your browser.");
                            if ui.small_button("Open it again").clicked() {
                                ui.ctx().open_url(egui::OpenUrl::new_tab(url));
                            }
                            if ui.small_button("Cancel").clicked() {
                                *self.link.lock().expect("link") = replays::Link::Idle;
                            }
                        });
                    }
                    (Some(l), _) => {
                        let mut unlink = false;
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(format!("✔  Linked as {}: posts are under this name", l.user)).color(c_green()));
                            unlink = ui.add_enabled(!live, egui::Button::new("Unlink").small()).clicked();
                        });
                        if unlink {
                            replays::forget_key();
                            self.linked = None;
                            self.setup.replays.upload = false;
                            self.save();
                        }
                    }
                    (None, _) => {}
                });
            }
            if let replays::Link::Failed(e) = &link {
                ui.indent("replays-fail", |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(format!("Not linked: {e}")).color(c_red()));
                        if ui.small_button("OK").clicked() {
                            *self.link.lock().expect("link") = replays::Link::Idle;
                        }
                    });
                });
            }
            ui.horizontal(|ui| {
                if ui.button("📁  Open replays folder").clicked() {
                    let d = replays::dir();
                    let _ = std::fs::create_dir_all(&d);
                    let _ = Command::new("explorer").arg(&d).spawn();
                }
                if live {
                    hint(ui, "Changes apply at the next start.");
                }
            });
            if serde_json::to_string(&self.setup.replays).ok() != serde_json::to_string(&before).ok() {
                self.save();
            }
        });
    }

    /// Home: start or stop, what is running, the log.
    fn home(&mut self, ui: &mut egui::Ui, live: bool, problems: &[String]) {
        let found = find_server().is_some();
        card(ui, "Server", |ui| {
            ui.horizontal(|ui| {
                let (state, color) = if live { ("Running", c_green()) } else { ("Stopped", c_muted()) };
                ui.label(RichText::new(state).size(22.0).strong().color(color));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if live {
                        if ui.add(big_button("⏹  Stop", c_red())).clicked() {
                            self.stop();
                        }
                        if ui.button("Hide to tray").on_hover_text("The servers keep running; click the tray icon to come back.").clicked() {
                            self.hide_to_tray(ui.ctx());
                        }
                    } else {
                        let ready = problems.is_empty() && found;
                        if ui.add_enabled(ready, big_button("▶  Start", if ready { c_accent() } else { c_raised() })).clicked() {
                            self.start();
                        }
                    }
                });
            });
            let s = &self.setup;
            hint(ui, &format!("{} game server{} · {} Hz · UDP {}–{}", s.game_count(), if s.game_count() == 1 { "" } else { "s" }, s.frame_hz, s.udp_port, s.udp_last()));
            let mut notes: Vec<String> = problems.to_vec();
            if !found {
                notes.push(format!("{} not found next to the launcher.", server_exe_name()));
            }
            if !live && !notes.is_empty() {
                for n in notes {
                    ui.label(RichText::new(format!("⚠  {n}")).color(c_amber()));
                }
            } else if !self.status.is_empty() {
                ui.label(RichText::new(&self.status).color(c_muted()));
            }
        });
        ui.add_space(12.0);
        card(ui, "Matches", |ui| self.servers_ui(ui, live));
        if self.shared.running.lock().expect("running").is_some() {
            ui.add_space(12.0);
            card(ui, "Server log", |ui| {
                ui.horizontal(|ui| {
                    hint(ui, "Also saved to the logs folder next to the launcher.");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Clear").clicked() {
                            self.log.lock().expect("log").clear();
                        }
                    });
                });
                egui::Frame::default().fill(c_field()).corner_radius(8).inner_margin(egui::Margin::same(8)).show(ui, |ui| {
                    ui.set_height(260.0);
                    self.log_view(ui);
                });
            });
        }
    }

    fn header(&mut self, ui: &mut egui::Ui, live: bool) {
        ui.horizontal(|ui| {
            ui.label(RichText::new(APP_NAME).size(20.0).strong());
            ui.label(RichText::new(concat!("v", env!("CARGO_PKG_VERSION"))).size(12.5).color(c_muted()));
            ui.add_space(14.0);
            if self.setup.configured {
                let n = settings::changed_count(&self.setup.balance);
                let balance = if n > 0 { format!("Balance ({n})") } else { "Balance".into() };
                let before = self.page;
                segmented(ui, &mut self.page, &[(Page::Home, "Home"), (Page::Games, "Games"), (Page::Balance, balance.as_str()), (Page::Settings, "Settings")]);
                // The connection folds away again until next opened.
                if self.page != before {
                    self.edit_connection = false;
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (icon, tip, next) = match self.setup.theme {
                    Theme::Dark => ("☀", "Light mode", Theme::Light),
                    Theme::Light => ("🌙", "Dark mode", Theme::Dark),
                };
                if ui.add(egui::Button::new(RichText::new(icon).size(16.0)).corner_radius(20).min_size(egui::vec2(32.0, 30.0))).on_hover_text(tip).clicked() {
                    self.setup.theme = next;
                    style(ui.ctx(), next);
                    self.save();
                }
                if self.setup.configured {
                    if live {
                        pill(ui, "Running", c_green());
                    } else {
                        pill(ui, "Stopped", c_muted());
                    }
                }
            });
        });
    }
}

impl App {
    fn hide_to_tray(&mut self, ctx: &egui::Context) {
        if self.tray.is_none() {
            match tray::create(self.bridge.clone()) {
                Ok(t) => self.tray = Some(t),
                Err(e) => {
                    self.status = format!("No system tray available ({e}); minimised instead.");
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                    return;
                }
            }
        }
        self.hidden = true;
        self.shared.hidden.store(true, Ordering::Relaxed);
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        #[cfg(windows)]
        self.bridge.settle_while_hidden(self.shared.hidden.clone());
        // Where a window can't be hidden (Wayland), at least minimise it.
        #[cfg(target_os = "linux")]
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
    }

    fn log_view(&mut self, ui: &mut egui::Ui) {
        // Only the rows on screen are laid out.
        let log = self.log.lock().expect("log");
        let row = ui.text_style_height(&egui::TextStyle::Monospace) + 2.0;
        egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink([false, false]).show_rows(ui, row, log.len(), |ui, range| {
            for l in log.range(range) {
                let c = if l.contains("ERROR") { c_red() } else if l.contains("WARN") { c_amber() } else { pal().log };
                ui.label(RichText::new(l).monospace().color(c));
            }
        });
    }
}

impl App {
    /// How to host through playit.gg, opened from the "?" by its setting.
    fn playit_window(&mut self, ctx: &egui::Context) {
        if !self.playit_help {
            return;
        }
        let first = self.setup.udp_port;
        let mut open = true;
        egui::Window::new("Hosting with playit.gg")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(460.0)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.set_max_width(460.0);
                hint(ui, "playit.gg gives your server a public address and passes players' traffic to your PC, so nobody has to open ports on your router. Use it when \"Open ports automatically\" doesn't work, for example on Starlink, mobile internet, or a router you can't change.");
                ui.add_space(10.0);
                step(ui, 1, "Get the playit program", "Make a free account at playit.gg, then download and install the playit program for Windows and link it to your account. It runs in the background with a tray icon.");
                ui.horizontal(|ui| {
                    ui.add_space(22.0);
                    ui.hyperlink_to("Open playit.gg", "https://playit.gg");
                });
                ui.add_space(8.0);
                step(ui, 2, "Add a UDP tunnel", &format!("On the playit.gg website, add a tunnel with type UDP (free; TCP+UDP needs Premium). Set the local IP to 127.0.0.1 and the local port to {first}. Set the port count to how many game servers you want: the free plan allows 4 ports. Leave Proxy Protocol off."));
                step(ui, 3, "Paste its address here", "playit.gg shows the tunnel's public address and port, e.g. name.gl.at.ply.gg:41234. Copy all of it, port included, into \"playit.gg tunnel address\".");
                step(ui, 4, "More than one game server", &format!("With a port count above 1, the tunnel's public ports follow on from the first one, just like the local ports {first}, {}, …. Paste it as a range: name.gl.at.ply.gg:41234-41237 for 4 ports. Separate tunnels work too: paste their addresses in order of local port, separated by commas.", u32::from(first) + 1));
                step(ui, 5, "Start the server", "Keep the playit program running the whole time you host. In the server log, the game servers show they registered; then they appear on EchoVRCE like any other.");
                ui.separator();
                hint(ui, "Players' ping goes through playit's relay, so it's usually a little higher than with open ports (free tunnels use playit's global network; Premium can pin a region). Works with EchoVRCE (nakama) backends; an old EchoRelay backend ignores the address.");
                ui.add_space(6.0);
                if ui.button("Close").clicked() {
                    self.playit_help = false;
                }
            });
        if !open {
            self.playit_help = false;
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.playit_window(ctx);
        if self.bridge.take_quit() {
            self.stop();
            self.save();
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if self.bridge.take_show() {
            self.hidden = false;
            self.shared.hidden.store(false, Ordering::Relaxed);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        // Restarted by an update: start the servers again, back to the tray.
        if std::mem::take(&mut self.autostart) && self.setup.problems().is_empty() {
            self.start();
        }
        if std::mem::take(&mut self.autohide) {
            self.hide_to_tray(ctx);
        }
        self.reap();
        // Brought back some other way than the tray (Wayland only minimises,
        // and the taskbar restores it): it is shown again, and its log
        // redraws again.
        if self.hidden && ctx.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::WindowFocused(true)))) {
            self.hidden = false;
            self.shared.hidden.store(false, Ordering::Relaxed);
        }
        let live = self.live();
        let problems = self.setup.problems();

        egui::TopBottomPanel::top("header")
            .frame(egui::Frame::default().fill(c_card()).inner_margin(egui::Margin::symmetric(20, 12)).stroke(egui::Stroke::new(1.0_f32, c_border())))
            .show(ctx, |ui| self.header(ui, live));

        egui::CentralPanel::default().frame(egui::Frame::default().fill(c_bg()).inner_margin(egui::Margin::same(20))).show(ctx, |ui| {
            // Each page keeps its own scroll position.
            let scroll = if self.setup.configured {
                match self.page {
                    Page::Home => "home-scroll",
                    Page::Games => "games-scroll",
                    Page::Balance => "balance-scroll",
                    Page::Settings => "settings-scroll",
                }
            } else {
                "first-run-scroll"
            };
            egui::ScrollArea::vertical().id_salt(scroll).auto_shrink([false, false]).show(ui, |ui| {
                // A readable column on wide windows.
                let w = ui.available_width().min(900.0);
                let pad = (ui.available_width() - w) / 2.0;
                ui.horizontal(|ui| {
                    ui.add_space(pad);
                    ui.vertical(|ui| {
                        ui.set_width(w);
                        if !self.setup.configured {
                            self.first_run(ui);
                            return;
                        }
                        match self.page {
                            Page::Home => self.home(ui, live, &problems),
                            Page::Games => self.games(ui, live),
                            // Changed while the server runs: applied with "Apply now".
                            Page::Balance => {
                                let pending = live && self.applied_balance.as_ref() != Some(&self.setup.balance);
                                if pending {
                                    ui.horizontal(|ui| {
                                        if ui.add(big_button("Apply now", c_accent())).on_hover_text("Running matches take the changed rules at once: public matches as they go, private ones on their RULES screen.").clicked() {
                                            self.apply_rules_live();
                                        }
                                        hint(ui, "Changed rules: not in the running matches yet.");
                                    });
                                } else if live {
                                    hint(ui, "Changes here can be applied to the running server at once.");
                                }
                                let before = self.setup.balance.clone();
                                settings::page(ui, &mut self.settings, &mut self.setup.balance);
                                if self.setup.balance != before {
                                    self.save();
                                }
                            }
                            Page::Settings => self.settings_page(ui, live),
                        }
                    });
                });
            });
        });

        // New output wakes the window; this only notices the server exiting.
        if live && !self.hidden {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
    }

    /// The mouse's raw motion (`MouseMoved`, from anywhere on the desktop
    /// while the window has focus) is dropped: every one asked for a redraw,
    /// so moving the mouse on any screen redrew the launcher nonstop (44% CPU
    /// on the software renderer). Pointer moves over the window still come.
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        raw_input.events.retain(|e| !matches!(e, egui::Event::MouseMoved(_)));
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.stop();
        self.save();
    }
}

fn options() -> eframe::NativeOptions {
    let icon = egui::IconData { rgba: include_bytes!("../assets/icon-128.rgba").to_vec(), width: 128, height: 128 };
    #[allow(unused_mut)]
    let mut viewport = egui::ViewportBuilder::default().with_title(APP_NAME).with_icon(std::sync::Arc::new(icon)).with_inner_size([1060.0, 780.0]).with_min_inner_size([560.0, 480.0]);
    // Debug builds only: where the window opens (`x,y`), for testing.
    #[cfg(debug_assertions)]
    if let Some((x, y)) = std::env::var("ERS_LAUNCHER_POS").ok().and_then(|v| {
        let (x, y) = v.split_once(',')?;
        Some((x.trim().parse::<f32>().ok()?, y.trim().parse::<f32>().ok()?))
    }) {
        viewport = viewport.with_position([x, y]);
    }
    eframe::NativeOptions { viewport, ..Default::default() }
}

fn run(options: eframe::NativeOptions) -> eframe::Result<()> {
    eframe::run_native(APP_NAME, options, Box::new(|cc| Ok(Box::new(App::new(cc)))))
}

/// The launcher has no console on Windows, so failures are written next to
/// the exe and shown in a message box instead of vanishing.
fn report(msg: &str) {
    let path = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("launcher-error.log")));
    if let Some(p) = &path {
        let _ = std::fs::write(p, msg);
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
        let w = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
        let (text, title) = (w(msg), w(APP_NAME));
        // SAFETY: both strings are NUL-terminated UTF-16 that outlive the call.
        unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR) };
    }
    #[cfg(not(windows))]
    eprintln!("{msg}");
}

/// DirectX 12 with any adapter that can draw the window: a real GPU first,
/// else WARP (Windows' software renderer) or `only_software`.
#[cfg(windows)]
fn wgpu_options(only_software: bool) -> eframe::NativeOptions {
    use eframe::egui_wgpu::{WgpuConfiguration, WgpuSetup, WgpuSetupCreateNew};
    use eframe::wgpu;
    let mut setup = WgpuSetupCreateNew::default();
    setup.instance_descriptor.backends = wgpu::Backends::DX12;
    setup.native_adapter_selector = Some(std::sync::Arc::new(move |adapters: &[wgpu::Adapter], surface: Option<&wgpu::Surface<'_>>| {
        let usable = |a: &&wgpu::Adapter| surface.is_none_or(|s| a.is_surface_supported(s));
        let software = |a: &&wgpu::Adapter| a.get_info().device_type == wgpu::DeviceType::Cpu;
        let names = || adapters.iter().map(|a| a.get_info().name).collect::<Vec<_>>().join(", ");
        adapters
            .iter()
            .filter(usable)
            .filter(|a| !only_software || software(a))
            .min_by_key(|a| software(a))
            .cloned()
            .ok_or_else(|| format!("no DirectX 12 adapter can draw the window (found: [{}])", names()))
    }));
    eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        wgpu_options: WgpuConfiguration { wgpu_setup: WgpuSetup::CreateNew(setup), ..Default::default() },
        ..options()
    }
}

fn main() {
    std::panic::set_hook(Box::new(|info| report(&format!("The launcher crashed:

{info}"))));
    // ERS_LAUNCHER_RENDERER=directx|software skips the earlier tries (for testing).
    let forced = std::env::var("ERS_LAUNCHER_RENDERER").unwrap_or_default();
    let mut errors = Vec::new();
    if forced.is_empty() {
        match run(eframe::NativeOptions { renderer: eframe::Renderer::Glow, ..options() }) {
            Ok(()) => return,
            Err(e) => errors.push(format!("OpenGL: {e}")),
        }
    }
    #[cfg(windows)]
    match run(wgpu_options(forced == "software")) {
        Ok(()) => return,
        Err(e) => errors.push(format!("DirectX 12: {e}")),
    }
    report(&format!("The launcher window could not start.

{}

Updating the graphics driver usually fixes this.", errors.join("
")));
}

#[cfg(test)]
mod playit_tests {
    use super::*;

    #[test]
    fn guilds_and_allocate_only_reach_the_server() {
        assert_eq!(guild_ids("111, 222,111 x\n333"), vec!["111", "222", "333"]);
        let s = Setup { config_json: "ws://h/serverdb".into(), guilds: "111,222".into(), public_matchmaking: false, ..Setup::default() };
        let a = s.args("ws://h/serverdb", 1);
        let at = a.iter().position(|x| x == "--guilds").expect("--guilds");
        assert_eq!(a[at + 1], "111,222");
        assert!(a.contains(&"--allocate-only".to_string()));
        let a = Setup { config_json: "ws://h/serverdb".into(), ..Setup::default() }.args("ws://h/serverdb", 1);
        assert!(!a.contains(&"--guilds".to_string()) && !a.contains(&"--allocate-only".to_string()));
    }

    #[test]
    fn playit_addresses_become_the_servers_public_addresses() {
        assert_eq!(parse_tunnels("a.gl.at.ply.gg:41234,\n 1.2.3.4:5000-5001").unwrap(), ["a.gl.at.ply.gg:41234", "1.2.3.4:5000", "1.2.3.4:5001"]);
        assert!(parse_tunnels("a.gl.at.ply.gg").is_err());
        assert!(parse_tunnels("a:x").is_err());
        let s = Setup { config_json: "ws://h/serverdb".into(), playit: true, playit_addrs: "a:1, b:2".into(), max_games: 4, ..Setup::default() };
        let args = s.args("ws://h/serverdb", 1);
        let at = |k: &str| args.iter().position(|a| a == k).map(|i| args[i + 1].clone());
        assert_eq!(at("--public-addr").as_deref(), Some("a:1,b:2"));
        assert_eq!(at("--max-instances").as_deref(), Some("2"));
        assert_eq!(at("--min-idle").as_deref(), Some("2"));
        assert!(args.iter().any(|a| a == "--no-upnp") && !args.iter().any(|a| a == "--public-ip"));
        assert!(Setup { playit_addrs: String::new(), ..s }.problems().iter().any(|p| p.contains("playit")));
    }
}
