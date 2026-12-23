//! echo-rust-server: a standalone Echo VR server written entirely in Rust.
//!
//! One binary provides
//! * the central services the client talks to (login, config, matching,
//!   transaction, HTTP API), and
//! * a self-scaling pool of game servers running this crate's own engine
//!   (`engine`), so no copy of Echo VR is needed to host matches.
//!
//! The embedded game servers can instead serve an external nakama or EchoRelay
//! backend (`--backend nakama|echorelay --upstream <url>`).

mod account;
mod decap;
mod engine;
mod lobby;
mod pool;
mod probe;
mod services;
#[allow(dead_code, reason = "full protocol surface; not every field is consumed")]
mod sns;
mod store;
mod upnp;
mod upstream;
mod wire;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, ValueEnum};
use tracing::{info, warn};

#[derive(Copy, Clone, Debug, ValueEnum)]
enum BackendKind {
    /// This server's own login/config/matching services.
    Builtin,
    /// Register game servers with a nakama (EchoVRCE) fleet.
    Nakama,
    /// Register game servers with an EchoRelay ServerDB.
    Echorelay,
}

#[derive(Parser, Debug)]
#[command(name = "echo-rust-server", version, about = "Standalone all-Rust Echo VR server (services + game servers)")]
struct Args {
    /// TCP address for the websocket services and HTTP API.
    #[arg(long, env = "ERS_BIND", default_value = "0.0.0.0:7777")]
    bind: SocketAddr,

    /// Directory for accounts and resource overrides.
    #[arg(long, env = "ERS_DATA_DIR", default_value = "server-data")]
    data_dir: PathBuf,

    /// Address clients on the LAN use to reach this machine (auto-detected).
    #[arg(long, env = "ERS_LAN_IP")]
    lan_ip: Option<Ipv4Addr>,

    /// Public address for players on the internet (defaults to the LAN IP).
    #[arg(long, env = "ERS_PUBLIC_IP")]
    public_ip: Option<Ipv4Addr>,

    /// First UDP port for game servers; instance N uses port + N.
    #[arg(long, env = "ERS_UDP_PORT", default_value_t = 6792)]
    udp_port: u16,

    /// Game servers kept idle and ready (Echo needs >= 2: lobby + match).
    #[arg(long, env = "ERS_MIN_IDLE", default_value_t = 2)]
    min_idle: usize,

    /// Upper bound on game server instances (one match or lobby each).
    #[arg(long, env = "ERS_MAX_INSTANCES", default_value_t = 64)]
    max_instances: usize,

    /// Seconds a surplus idle instance lives before it is stopped; 0 (the
    /// default) keeps every started instance registered as an idle server.
    #[arg(long, env = "ERS_IDLE_RETIRE_SECS", default_value_t = 0)]
    idle_retire_secs: u64,

    /// Write every game server's state (mode, score, players, ping, lobby id)
    /// to this JSON file every 2 s, for a remote status page.
    #[arg(long, env = "ERS_STATUS_FILE")]
    status_file: Option<PathBuf>,

    /// Arena: players needed on each team before the 45 s pre-match countdown
    /// starts. 0 (the default, like native public servers) starts it as soon
    /// as anyone joins.
    #[arg(long, env = "ERS_ARENA_MIN_PER_TEAM", default_value_t = 0)]
    arena_min_per_team: usize,

    /// Don't answer EchoCombat's VeilNet packets: players' clients then treat
    /// this as a stock server and hide the mod's new gear.
    #[arg(long, env = "ERS_NO_VEILNET", value_parser = clap::builder::BoolishValueParser::new())]
    no_veilnet: bool,

    /// Checks on what clients claim (damage, fire rate, hit positions, speed,
    /// disc throw speed, and the arena's: grab, stun and arm reach, a disc
    /// steered in flight; those only ever log):
    /// `log` warns per flag; `enforce` also caps impossible damage and drops
    /// shots over the rate and hits far from their victim; `off`.
    #[arg(long, env = "ERS_CHEAT_CHECKS", default_value = "log", value_parser = engine::checks::parse_mode)]
    cheat_checks: engine::checks::Mode,

    /// Where players on the internet reach the game servers when it isn't
    /// this machine's address and UDP ports, such as a playit.gg tunnel:
    /// `host:port`, comma-separated, one per game server; `host:first-last`
    /// stands for one per port. The game servers are capped to the number
    /// given, and UPnP is turned off. Sent to nakama (EchoVRCE) as
    /// `serveraddr=`.
    #[arg(long, env = "ERS_PUBLIC_ADDR", value_delimiter = ',')]
    public_addr: Vec<String>,

    /// Don't ask the router (UPnP) to forward the server's ports.
    #[arg(long, env = "ERS_NO_UPNP", value_parser = clap::builder::BoolishValueParser::new())]
    no_upnp: bool,

    /// Balance changes (the launcher's Settings page): JSON `{"<balance file
    /// name>": {partial values}}`, merged into the settings sent to players.
    #[arg(long, env = "ERS_BALANCE")]
    balance: Option<std::path::PathBuf>,

    /// Who the embedded game servers serve.
    #[arg(long, env = "ERS_BACKEND", value_enum, default_value_t = BackendKind::Builtin)]
    backend: BackendKind,

    /// nakama fleet URL or EchoRelay `serverdb_host` (with `?api_key=` if set).
    #[arg(long, env = "ERS_UPSTREAM")]
    upstream: Option<String>,

    /// The host's EchoVRCE account signed in with Discord (a device code
    /// approved on echovrce.com): a JSON file with its refresh token, which
    /// the server renews and writes back. The game servers then register on
    /// EchoVRCE's token route (`--upstream` default `ws://g.echovrce.com:80/nevr`)
    /// with the account's session instead of a Discord ID and password.
    #[arg(long, env = "ERS_ACCOUNT_FILE")]
    account_file: Option<std::path::PathBuf>,

    /// EchoRelay login service (`loginservice_host`), where players' loadout
    /// changes are saved. Default: the ServerDB host's `/login`.
    #[arg(long, env = "ERS_LOGIN_URL")]
    login_url: Option<String>,

    /// Region(s) to host for, comma-separated (EchoVRCE: sent as `regions=`,
    /// with `default`, the public pool, included unless `--allocate-only`).
    #[arg(long, env = "ERS_REGION", default_value = "default")]
    region: String,

    /// EchoVRCE: host only for these Discord guilds (server IDs,
    /// comma-separated; sent as `guilds=`). None: every guild where the
    /// account has the server host role.
    #[arg(long, env = "ERS_GUILDS", value_delimiter = ',')]
    guilds: Vec<String>,

    /// EchoVRCE: stay out of public matchmaking (the `default` region): the
    /// game servers are used only when someone allocates one (`/allocate`,
    /// `/create`) in a guild they host for.
    #[arg(long, env = "ERS_ALLOCATE_ONLY", value_parser = clap::builder::BoolishValueParser::new())]
    allocate_only: bool,

    /// With `--account-file`: print the guilds the account can host for
    /// (JSON) and exit.
    #[arg(long)]
    list_guilds: bool,

    /// Shared secret game servers on other machines must give to register at
    /// `/fleet` (`?token=` or `Authorization: Bearer`). Without it only game
    /// servers on this machine can register.
    #[arg(long, env = "ERS_FLEET_TOKEN", hide_env_values = true)]
    fleet_token: Option<String>,

    /// Refuse logins without a real password (`auth=` other than CHANGE_ME
    /// in the client's loginservice_host). Without it an account with no
    /// password yet belongs to whoever logs in with its id first.
    #[arg(long, env = "ERS_REQUIRE_PASSWORD", value_parser = clap::builder::BoolishValueParser::new())]
    require_password: bool,

    /// Accounts allowed the moderator team, and `-moderateuser` into private
    /// or locked lobbies (comma-separated, e.g. OVR_ORG-123,DSC-456).
    #[arg(long, env = "ERS_MODERATORS", value_delimiter = ',')]
    moderators: Vec<String>,

    /// Give every account only the default cosmetics instead of all of them.
    #[arg(long, env = "ERS_NO_UNLOCK_ALL", value_parser = clap::builder::BoolishValueParser::new())]
    no_unlock_all: bool,

    /// Allow up to 8 players a team (8v8) instead of 5. Players past the
    /// fifth share their team's five spawn points.
    #[arg(long, env = "ERS_ALLOW_8V8", value_parser = clap::builder::BoolishValueParser::new())]
    allow_8v8: bool,
    /// The christmas lobby (its objects, cube sat and train): `ask`, for the
    /// players whose game has the map and asks for it, beside stock players in
    /// the same lobby; `xmas`, for everyone (games with the map that cannot
    /// ask; stock games see its objects in the wrong places); `none`.
    #[arg(long, env = "ERS_SEASON", default_value = "ask", value_parser = ["none", "ask", "xmas"])]
    season: String,
    /// Players whose voice no one hears, by platform id (`OVR_ORG-123`,
    /// comma-separated). `mute ID` / `unmute ID` on stdin change it live.
    #[arg(long, env = "ERS_MUTED", value_delimiter = ',')]
    muted: Vec<String>,
    /// Players everyone hears even with team-only voice on, by platform id
    /// (`OVR_ORG-123`, comma-separated). `heard ID` / `unheard ID` on stdin
    /// change it live.
    #[arg(long, env = "ERS_HEARD", value_delimiter = ',')]
    heard: Vec<String>,

    /// Game frames per second (replication, the disc, match rules), 10 to
    /// 240. The client's own 120 Hz frame clock is separate and unchanged.
    #[arg(long, env = "ERS_FRAME_HZ", default_value_t = 120, value_parser = clap::value_parser!(u64).range(10..=240))]
    frame_hz: u64,

    /// What runs a game server's timed work. `tick`: a 10 ms service pass.
    /// `event`: no service tick; state checks ride on the server frames and
    /// resends, gear timers and the like wake at their own deadlines.
    #[arg(long, env = "ERS_DRIVE", value_enum, default_value_t = engine::Drive::Tick)]
    drive: engine::Drive,

    /// With `--drive event`: microseconds relayed player state is held to
    /// gather what else arrives before it goes out ahead of the next server
    /// frame (at most one such packet per client frame). 0 keeps it for the
    /// frame.
    #[arg(long, env = "ERS_RELAY_HOLD_US", default_value_t = 500, value_parser = clap::value_parser!(u64).range(0..=20_000))]
    relay_hold_us: u64,

    /// Host only these game modes (comma-separated game-type names, e.g.
    /// echo_arena,echo_arena_private). Empty: every mode.
    #[arg(long, env = "ERS_ONLY_MODES", value_delimiter = ',')]
    only_modes: Vec<String>,

    /// Never host these game modes (comma-separated game-type names).
    #[arg(long, env = "ERS_EXCLUDE_MODES", value_delimiter = ',')]
    exclude_modes: Vec<String>,

    /// Never host these maps (comma-separated level names, e.g.
    /// mpl_combat_gauss).
    #[arg(long, env = "ERS_EXCLUDE_MAPS", value_delimiter = ',')]
    exclude_maps: Vec<String>,

    /// Print the known game-mode and map names (for the filters) and exit.
    #[arg(long)]
    list_modes: bool,

    /// Run the headless test client against a service base URL (e.g.
    /// ws://127.0.0.1:7777) instead of starting a server.
    #[arg(long, value_name = "WS_URL")]
    probe: Option<String>,

    /// Decrypt a `tools/record_native.py` capture directory into
    /// `<DIR>/msgs.csv` (one row per message) and exit.
    #[arg(long, value_name = "DIR")]
    decode_capture: Option<std::path::PathBuf>,

    /// Turn a NetRecorder folder (`part_*.bin`, recorded inside a native
    /// server by EchoBits&Bobs' NetRecorder.dll) into `<DIR>/msgs.csv` and exit.
    #[arg(long, value_name = "DIR")]
    decode_netrec: Option<std::path::PathBuf>,

    /// Probe: number of concurrent clients.
    #[arg(long, default_value_t = 1)]
    probe_clients: usize,

    /// Probe: social, arena or combat.
    #[arg(long, default_value = "social")]
    probe_mode: String,

    /// Probe: the `auth` login parameter (account password).
    #[arg(long, default_value = "probe")]
    probe_auth: String,

    /// Probe: keep the clients connected this many seconds after joining.
    #[arg(long, default_value_t = 0)]
    probe_hold_secs: u64,

    /// Probe: also join the game server over UDP (as the game does) and send
    /// player state 72 times a second while holding, then report what came
    /// back.
    #[arg(long)]
    probe_udp: bool,

    /// Probe UDP: percent of packets lost each way.
    #[arg(long, default_value_t = 0.0)]
    probe_loss_pct: f64,

    /// Probe UDP: delay (ms) on what the clients send, for the round trip.
    #[arg(long, default_value_t = 0)]
    probe_delay_ms: u64,

    /// Probe UDP: random extra delay (ms) on top, 0 to this.
    #[arg(long, default_value_t = 0)]
    probe_jitter_ms: u64,

    /// Probe UDP, arena: play the disc (jousts, carries, passes, shots,
    /// saves, steals) with the real touch and disc messages.
    #[arg(long)]
    probe_play: bool,

    /// Probe: clients per party (each party fills a match of its own; 8 is a
    /// 4v4). 0: all in one party, the first social channel.
    #[arg(long, default_value_t = 0)]
    probe_group: usize,

    /// Probe UDP: client 0 puts these cosmetics on after joining (e.g.
    /// `tint=tint_blue_a_default,emote=emote_clock_a`) and the report says
    /// what its profile held at login, what the server answered and what the
    /// other clients were told. Empty: only report the profile's loadout.
    #[arg(long, value_delimiter = ',')]
    probe_equip: Option<Vec<String>>,

    /// Probe: the first client's account number (the others count up from
    /// it), to come back as the same players. Random when unset.
    #[arg(long)]
    probe_account: Option<u64>,

    /// God voice: a TCP port on 127.0.0.1 where the VM control app (through
    /// its SSH tunnel) sends the host's voice or music, played to every
    /// player of every running session. Off when unset.
    #[arg(long, env = "ERS_GOD_VOICE_PORT")]
    god_voice_port: Option<u16>,

    /// Held-disc gap filling off: while a lossy holder's disc states are
    /// missing, the others see the disc stand still and jump, as before.
    /// (On by default; `disc-fill on|off` changes it live.)
    #[arg(long, env = "ERS_NO_DISC_FILL")]
    no_disc_fill: bool,

    /// Match replays: every arena match is written to this folder as a
    /// `.butter` file (Spark ButterReplays v3) the Demo Viewer opens. Off when unset.
    #[arg(long, env = "ERS_REPLAY_DIR")]
    replay_dir: Option<std::path::PathBuf>,

    /// Replay frames a second (1-240).
    #[arg(long, env = "ERS_REPLAY_HZ", default_value_t = 60)]
    replay_hz: u32,

    /// Which arena matches are recorded: all, public or private.
    #[arg(long, env = "ERS_REPLAY_MATCHES", default_value = "all", value_parser = engine::replay::parse_which)]
    replay_matches: engine::replay::Which,

    /// Matches shorter than this (s) are not kept.
    #[arg(long, env = "ERS_REPLAY_MIN_SECS", default_value_t = 60)]
    replay_min_secs: u32,

    /// Replays older than this many days are deleted (0: kept for good).
    #[arg(long, env = "ERS_REPLAY_KEEP_DAYS", default_value_t = 0)]
    replay_keep_days: u32,

    /// The replay bot's address: each kept replay is uploaded there, and
    /// the bot posts it in its Discord channel. Needs `--replay-key`.
    #[arg(long, env = "ERS_REPLAY_BOT_URL")]
    replay_bot_url: Option<String>,

    /// This hoster's key from the replay bot (`erk_<id>.<secret>`; the bot
    /// gives it to the server's owner). Keep it in the environment file,
    /// not on the command line.
    #[arg(long, env = "ERS_REPLAY_KEY", hide_env_values = true)]
    replay_key: Option<String>,

    /// Log filter (tracing EnvFilter syntax).
    #[arg(long, env = "ERS_LOG", default_value = "info")]
    log: String,
}

/// The outward-facing address of this host, found by asking the OS which
/// interface routes to a public address (no packet is sent).
/// The services listener. On the unspecified IPv4 address (the default) it
/// is dual-stack `[::]`, so players can reach the hub over IPv6 (through the
/// IPv6 bridge plugin); IPv4 alone where the system has no IPv6.
fn bind_tcp(addr: SocketAddr) -> std::io::Result<tokio::net::TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    let open = |domain: Domain, at: SocketAddr, dual: bool| -> std::io::Result<tokio::net::TcpListener> {
        let s = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
        if dual {
            s.set_only_v6(false)?;
        }
        #[cfg(not(windows))]
        s.set_reuse_address(true)?;
        s.set_nonblocking(true)?;
        s.bind(&at.into())?;
        s.listen(1024)?;
        tokio::net::TcpListener::from_std(s.into())
    };
    if addr.ip() == IpAddr::V4(Ipv4Addr::UNSPECIFIED) {
        let any6 = SocketAddr::new(std::net::Ipv6Addr::UNSPECIFIED.into(), addr.port());
        match open(Domain::IPV6, any6, true) {
            Ok(s) => return Ok(s),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => return Err(e),
            Err(e) => tracing::debug!(%any6, error = %e, "no dual-stack listener; IPv4 only"),
        }
    }
    open(Domain::for_address(addr), addr, false)
}

/// This host's public IPv4 as the internet sees it (behind CGNAT, the shared
/// address the backend hands players), from api.ipify.org over IPv4.
/// `--public-addr` values as one `host:port` per game server; `host:a-b`
/// expands to a..=b.
/// Keeps the account's guild list next to its file, for the launcher's and
/// the VM app's guild pickers.
fn account_write_guilds(account_file: &std::path::Path, g: &[account::Guild]) -> std::io::Result<()> {
    std::fs::write(account::guilds_cache_path(account_file), serde_json::to_vec_pretty(g).unwrap_or_default())
}

fn public_addrs(given: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for g in given.iter().map(|g| g.trim()).filter(|g| !g.is_empty()) {
        let g = g.trim_start_matches("udp://");
        let Some((host, ports)) = g.rsplit_once(':') else { bail!("--public-addr {g:?}: needs host:port") };
        if host.is_empty() || host.contains(['/', ' ', '&', '?', '#']) {
            bail!("--public-addr {g:?}: {host:?} is not a host name or IP address");
        }
        let port = |p: &str| p.trim().parse::<u16>().ok().filter(|&p| p > 0);
        let (a, b) = match ports.split_once('-') {
            Some((a, b)) => (port(a), port(b)),
            None => (port(ports), port(ports)),
        };
        let (Some(a), Some(b)) = (a, b) else { bail!("--public-addr {g:?}: {ports:?} is not a port (1-65535) or range like 41234-41237") };
        if b < a || b - a >= 256 {
            bail!("--public-addr {g:?}: the port range must run upwards and hold at most 256 ports");
        }
        out.extend((a..=b).map(|p| format!("{host}:{p}")));
    }
    Ok(out)
}

fn fetch_public_ipv4() -> Option<Ipv4Addr> {
    use std::io::{Read, Write};
    use std::net::ToSocketAddrs;
    let to = ("api.ipify.org", 80).to_socket_addrs().ok()?.find(SocketAddr::is_ipv4)?;
    let mut s = std::net::TcpStream::connect_timeout(&to, Duration::from_secs(5)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    s.write_all(b"GET / HTTP/1.0\r\nHost: api.ipify.org\r\nConnection: close\r\n\r\n").ok()?;
    // Whatever arrived counts, even if the server keeps the connection open.
    let mut r = Vec::new();
    let _ = s.read_to_end(&mut r);
    let r = String::from_utf8_lossy(&r);
    let (head, body) = r.split_once("\r\n\r\n")?;
    if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") {
        return None;
    }
    body.trim().parse().ok()
}

/// This host's global IPv6 address (the one it would send from), if any.
fn detect_ipv6() -> Option<std::net::Ipv6Addr> {
    let s = std::net::UdpSocket::bind("[::]:0").ok()?;
    s.connect("[2001:4860:4860::8888]:53").ok()?;
    match s.local_addr().ok()?.ip() {
        IpAddr::V6(ip) if (ip.segments()[0] & 0xe000) == 0x2000 => Some(ip),
        _ => None,
    }
}

fn detect_lan_ip() -> Option<Ipv4Addr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    match s.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

fn client_config(host: Ipv4Addr, port: u16) -> serde_json::Value {
    let base = format!("{host}:{port}");
    serde_json::json!({
        "apiservice_host": format!("http://{base}/api"),
        "configservice_host": format!("ws://{base}/config"),
        "loginservice_host": format!("ws://{base}/login?auth=CHANGE_ME&displayname=CHANGE_ME"),
        "matchingservice_host": format!("ws://{base}/matching"),
        "transactionservice_host": format!("ws://{base}/transaction"),
        "publisher_lock": "rad15_live"
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    // Windows timers tick every 15.6 ms unless asked otherwise: the 120 Hz
    // server frame then ran in uneven bursts whenever few packets came in.
    #[cfg(windows)]
    {
        #[link(name = "winmm")]
        unsafe extern "system" {
            fn timeBeginPeriod(period: u32) -> u32;
        }
        // SAFETY: plain Win32 call, no pointers; the period lasts for the process.
        unsafe { timeBeginPeriod(1) };
    }
    let mut args = Args::parse();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(&args.log)))
        .with_target(false)
        .init();
    engine::checks::set_mode(args.cheat_checks);
    engine::balance::set_base(engine::balance::Base { echocombat: !args.no_veilnet, medigun: engine::veilnet::medigun_from_file(), stock: true });
    if let Some(path) = &args.balance
        && let Err(e) = engine::balance::load(path)
    {
        tracing::warn!(error = %e, "balance changes not loaded; using the stock settings");
    }

    if args.list_modes {
        println!("modes:");
        for (n, label) in engine::filter::MODES {
            println!("  {n:<24} {label}");
        }
        println!("maps:");
        for (n, label) in engine::filter::MAPS {
            println!("  {n:<24} {label}");
        }
        return Ok(());
    }
    engine::session::set_frame_hz(args.frame_hz);
    engine::session::set_allow_8v8(args.allow_8v8);
    engine::xmas::set_season(engine::xmas::season_from(&args.season));
    match engine::xmas::season() {
        engine::xmas::Season::None => {}
        engine::xmas::Season::Ask => info!("season: christmas lobby for the players who ask for it"),
        engine::xmas::Season::All => info!("season: christmas lobby for everyone (every lobby on this server)"),
    }
    for id in args.muted.iter().filter(|s| !s.trim().is_empty()) {
        match engine::session::set_server_mute(id, true) {
            Some(_) => info!(id = id.trim(), "voice muted server-wide"),
            None => warn!(id = id.trim(), "--muted: not a player id (like OVR_ORG-123)"),
        }
    }
    for id in args.heard.iter().filter(|s| !s.trim().is_empty()) {
        match engine::session::set_heard_by_all(id, true) {
            Some(_) => info!(id = id.trim(), "heard by everyone, team-only voice or not"),
            None => warn!(id = id.trim(), "--heard: not a player id (like OVR_ORG-123)"),
        }
    }
    // The launcher changes a running server by writing lines to its stdin:
    // `frame-hz N`, `servers MAX KEPT` (most at once, kept running),
    // `rules-reload [FILE]` (the game rules read again, live),
    // `disc-fill on|off` (held-disc gap filling),
    // `drain` (for an update: lock running matches, stop the idle servers,
    // and exit once every one is empty), `mute ID` / `unmute ID` (a
    // player's voice, for everyone on the server), `game-rule GAMES RULE
    // VALUE` (one arena rule, as named on its RULES screen, for the games
    // named by port or lobby id, or `all`, while they run) and `god-target
    // GAMES` (which games hear god voice; `all` for every one) and
    // `game-balance GAMES {JSON}` (those games' own balance changes, on top
    // of the server's).
    let (limits_tx, mut limits_rx) = tokio::sync::mpsc::unbounded_channel::<(usize, usize)>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines() {
            let Ok(line) = line else { break };
            let mut w = line.split_whitespace();
            if let (Some(cmd @ ("mute" | "unmute")), Some(id)) = (line.split_whitespace().next(), line.split_whitespace().nth(1)) {
                let on = cmd == "mute";
                match engine::session::set_server_mute(id, on) {
                    Some(changed) => tracing::info!(id, muted = on, changed, "server-wide voice mute"),
                    None => tracing::warn!(id, "{cmd}: not a player id (like OVR_ORG-123)"),
                }
                continue;
            }
            // `rules-reload [FILE]`: the host's game rules read again, for
            // every match running and every one after.
            if let (Some("disc-fill"), Some(v @ ("on" | "off"))) = (line.split_whitespace().next(), line.split_whitespace().nth(1)) {
                engine::session::set_disc_fill(v == "on");
                tracing::info!(on = v == "on", "held-disc gap filling");
                continue;
            }
            if line.split_whitespace().next() == Some("game-balance") {
                match engine::target::parse_game_balance(&line) {
                    Some((to, cmd)) => {
                        let n = engine::target::send(to.clone(), cmd);
                        tracing::info!(to = %to, game_servers = n, "game-balance: sent to the running games");
                    }
                    None => tracing::warn!("game-balance: expected `game-balance GAMES {{JSON}}`"),
                }
                continue;
            }
            if let Some((to, cmd)) = engine::target::parse_game_rule(&line) {
                let n = engine::target::send(to.clone(), cmd.clone());
                tracing::info!(to = %to, ?cmd, game_servers = n, "game-rule: sent to the running games");
                continue;
            }
            if line.split_whitespace().next() == Some("open-doors") {
                let to = engine::target::Target::parse(line.split_whitespace().nth(1).unwrap_or("all"));
                let n = engine::target::send(to.clone(), engine::target::GameCmd::OpenDoors);
                tracing::info!(to = %to, game_servers = n, "open-doors: sent to the running games");
                continue;
            }
            if line.split_whitespace().next() == Some("god-target") {
                let rest = line.trim_start().strip_prefix("god-target").unwrap_or_default();
                engine::god::set_target(engine::target::Target::parse(rest));
                continue;
            }
            if line.split_whitespace().next() == Some("rules-reload") {
                let path = line.split_whitespace().nth(1).map(std::path::PathBuf::from);
                match engine::balance::reload(path.as_deref()) {
                    Ok(n) => tracing::info!(values = n, "game rules reloaded: running matches take them now"),
                    Err(e) => tracing::warn!("rules-reload: {e:#}"),
                }
                continue;
            }
            if let (Some(cmd @ ("heard" | "unheard")), Some(id)) = (line.split_whitespace().next(), line.split_whitespace().nth(1)) {
                let on = cmd == "heard";
                match engine::session::set_heard_by_all(id, on) {
                    Some(changed) => tracing::info!(id, heard_by_all = on, changed, "voice heard by everyone"),
                    None => tracing::warn!(id, "{cmd}: not a player id (like OVR_ORG-123)"),
                }
                continue;
            }
            match (w.next(), w.next().and_then(|n| n.parse::<u64>().ok()), w.next().and_then(|n| n.parse::<u64>().ok())) {
                (Some("frame-hz"), Some(n), _) => {
                    let hz = engine::session::set_frame_hz(n);
                    tracing::info!(frame_hz = hz, "frame rate set");
                }
                (Some("servers"), Some(max), Some(kept)) => {
                    let _ = limits_tx.send((max as usize, kept as usize));
                }
                (Some("drain"), _, _) => {
                    if !engine::draining() {
                        engine::set_draining();
                        tracing::info!("draining for an update: running matches take nobody new; the server exits once they are empty");
                    }
                }
                _ => {}
            }
        }
    });
    engine::filter::set(&args.only_modes, &args.exclude_modes, &args.exclude_maps).context("mode/map filter")?;

    if let Some(dir) = &args.decode_capture {
        return decap::run(dir, &dir.join("msgs.csv"));
    }
    if let Some(dir) = &args.decode_netrec {
        return decap::netrec(dir, &dir.join("msgs.csv"));
    }

    if let Some(base) = args.probe.clone() {
        return probe::run(probe::ProbeArgs {
            base,
            clients: args.probe_clients.max(1),
            mode: args.probe_mode.clone(),
            auth: args.probe_auth.clone(),
            hold: Duration::from_secs(args.probe_hold_secs),
            udp: args.probe_udp,
            play: args.probe_play,
            group: args.probe_group,
            equip: args.probe_equip.clone(),
            account: args.probe_account,
            net: probe::NetSim {
                loss_pct: args.probe_loss_pct.clamp(0.0, 100.0),
                delay: Duration::from_millis(args.probe_delay_ms),
                jitter: Duration::from_millis(args.probe_jitter_ms),
            },
        })
        .await;
    }

    let mut upstream_url = args.upstream.clone();
    if let Some(path) = &args.account_file {
        // A refused sign-in exits cleanly: systemd's Restart=on-failure would
        // only ask EchoVRCE again every 5 s, and be refused every time.
        let signed_out = |e: &anyhow::Error| {
            if e.downcast_ref::<account::SignedOut>().is_some() {
                tracing::error!("{e:#}");
                std::process::exit(0);
            }
        };
        let a = account::load(path).inspect_err(signed_out)?;
        info!(discord_id = %a.discord_id, username = %a.username, "the game servers sign in with the Discord-linked account");
        let url = account::route(upstream_url.as_deref());
        info!(route = %url.split('?').next().unwrap_or_default(), "registering on EchoVRCE's token route");
        upstream_url = Some(url);
        // Check the sign-in now, not at the first registration.
        account::bearer().await.inspect_err(signed_out)?;
        if args.list_guilds {
            let g = account::guilds().await?;
            let _ = account_write_guilds(path, &g);
            println!("GUILDS {}", serde_json::to_string(&g)?);
            return Ok(());
        }
        // Which guilds it hosts for, in the log and for the launcher's list.
        let (path, wanted) = (path.clone(), args.guilds.clone());
        tokio::spawn(async move {
            match account::guilds().await {
                Ok(g) => {
                    let _ = account_write_guilds(&path, &g);
                    let hosting: Vec<&account::Guild> = g.iter().filter(|x| x.host && (wanted.is_empty() || wanted.contains(&x.id))).collect();
                    let names = hosting.iter().map(|x| format!("{} ({})", x.name, x.id)).collect::<Vec<_>>().join(", ");
                    if hosting.is_empty() {
                        warn!(chosen = %wanted.join(","), "EchoVRCE will list these game servers in no guild: the account has the server host role in none of the chosen guilds");
                    } else {
                        info!(guilds = %names, "hosting for these guilds (the account has their server host role)");
                    }
                    for id in wanted.iter().filter(|id| !g.iter().any(|x| x.host && &x.id == *id)) {
                        let name = g.iter().find(|x| &x.id == id).map_or("a guild the account isn't in", |x| x.name.as_str());
                        warn!(guild = %id, name, "chosen guild skipped by EchoVRCE: the account doesn't have its server host role");
                    }
                }
                Err(e) => warn!(error = %format!("{e:#}"), "couldn't list the account's guilds"),
            }
        });
    } else if args.list_guilds {
        bail!("--list-guilds needs --account-file");
    }
    let backend = match (args.backend, upstream_url.clone()) {
        (BackendKind::Builtin, _) => upstream::Backend::Builtin,
        (BackendKind::Nakama, Some(url)) => upstream::Backend::Nakama { url },
        (BackendKind::Echorelay, Some(url)) => upstream::Backend::EchoRelay { url },
        (_, None) => bail!("--backend nakama/echorelay needs --upstream <url>"),
    };

    let lan_ip = args.lan_ip.or_else(detect_lan_ip).unwrap_or(Ipv4Addr::LOCALHOST);
    let public_ip = args.public_ip.unwrap_or(lan_ip);

    let mut moderators = std::collections::HashSet::new();
    for m in args.moderators.iter().map(|m| m.trim()).filter(|m| !m.is_empty()) {
        match sns::XpId::parse(m) {
            Some(x) => {
                moderators.insert(x);
            }
            None => bail!("--moderators: {m:?} is not a player id like OVR_ORG-123"),
        }
    }
    let store = store::Store::open(&args.data_dir, !args.no_unlock_all, args.require_password).context("opening data directory")?;
    let hub = lobby::Hub::new(store, lobby::Advertise { lan_ip, public_ip }, moderators);
    let tunnel = public_addrs(&args.public_addr)?;
    if !tunnel.is_empty() {
        if matches!(backend, upstream::Backend::Builtin) {
            bail!("--public-addr is for an EchoVRCE (nakama) backend; with the built-in one use --public-ip");
        }
        tracing::info!(addresses = %tunnel.join(", "), "players reach the game servers through these public addresses (tunnel); UPnP off");
        args.no_upnp = true;
        if args.max_instances > tunnel.len() {
            tracing::info!(max = tunnel.len(), "game servers capped to one per public address");
            args.max_instances = tunnel.len();
        }
        args.min_idle = args.min_idle.min(args.max_instances);
    }
    let upstreams = upstream::Upstreams::hosting(backend.clone(), lan_ip, &args.region, &args.guilds, args.allocate_only, args.login_url.clone(), tunnel);
    let login_url = upstreams.login_url.clone();
    let app = services::App::new(hub.clone(), upstreams.clone(), args.fleet_token.clone());

    let listener = bind_tcp(args.bind).with_context(|| format!("binding {}", args.bind))?;
    let hub_port = listener.local_addr()?.port();
    if !args.no_upnp {
        // The hub's TCP port only matters to players when this server is
        // their login and matchmaking (the built-in backend).
        let hub_too = matches!(backend, upstream::Backend::Builtin);
        upnp::enable();
        std::thread::spawn(move || {
            upnp::start();
            if hub_too {
                upnp::open(upnp::Proto::Tcp, hub_port);
            }
        });
    }
    // IPv6: players with the Ipv6Bridge plugin ask a game port which IPv4
    // they were given for us, then reach us over IPv6 instead.
    match detect_ipv6() {
        Some(ip) => {
            tracing::info!(%ip, "IPv6 reachable: players with the Ipv6Bridge plugin add this address to its hosts=");
            match args.public_ip {
                Some(v4) => engine::set_bridge_ipv4(v4),
                None => {
                    std::thread::spawn(|| {
                        let mut last = None;
                        loop {
                            match fetch_public_ipv4() {
                                Some(v4) => {
                                    if last != Some(v4) {
                                        tracing::info!(ipv4 = %v4, "public IPv4 for Ipv6Bridge players");
                                        last = Some(v4);
                                    }
                                    engine::set_bridge_ipv4(v4);
                                }
                                None => tracing::warn!("public IPv4 lookup failed: Ipv6Bridge players can't find this host yet"),
                            }
                            std::thread::sleep(Duration::from_secs(600));
                        }
                    });
                }
            }
        }
        None => tracing::info!("no global IPv6 address: IPv4 players only"),
    }
    let router = services::router(app).into_make_service_with_connect_info::<SocketAddr>();
    let http = tokio::spawn(async move { axum::serve(listener, router).await });

    let pool = pool::Pool::new(
        pool::PoolConfig {
            bind_ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            first_udp_port: args.udp_port,
            min_idle: args.min_idle,
            max_instances: args.max_instances.max(args.min_idle),
            idle_retire: Duration::from_secs(args.idle_retire_secs),
            engine: engine::EngineConfig { arena_min_per_team: args.arena_min_per_team, veilnet: !args.no_veilnet, medigun: engine::veilnet::medigun_from_file(), drive: args.drive, relay_hold: Duration::from_micros(args.relay_hold_us) },
            hub_port,
        },
        hub.clone(),
        upstreams,
    );
    let (wake_tx, wake_rx) = tokio::sync::mpsc::unbounded_channel();
    *hub.scale_tx.lock() = Some(wake_tx.clone());
    let _ = wake_tx.send(());
    let pool_task = tokio::spawn(pool.clone().run(wake_rx));
    engine::session::set_disc_fill(!args.no_disc_fill);
    if let Some(port) = args.god_voice_port {
        tokio::spawn(engine::god::listen(port));
    }
    if let Some(dir) = args.replay_dir.clone() {
        let upload = match (args.replay_bot_url.as_deref(), args.replay_key.as_deref()) {
            (Some(url), Some(key)) => match (engine::replay::check_url(url), engine::replay::parse_key(key)) {
                (Ok(url), Ok((key_id, secret))) => Some(engine::replay::Upload { url, key_id, secret }),
                (Err(e), _) | (_, Err(e)) => {
                    tracing::warn!("replays: not uploading: {e}");
                    None
                }
            },
            (Some(_), None) | (None, Some(_)) => {
                tracing::warn!("replays: --replay-bot-url and --replay-key go together; not uploading");
                None
            }
            _ => None,
        };
        tracing::info!(dir = %dir.display(), hz = args.replay_hz, matches = ?args.replay_matches, min_secs = args.replay_min_secs, keep_days = args.replay_keep_days, upload = upload.is_some(), "replays on");
        engine::replay::configure(engine::replay::Settings {
            dir,
            hz: args.replay_hz,
            which: args.replay_matches,
            min_secs: args.replay_min_secs,
            keep_days: args.replay_keep_days,
            upload,
        });
    }
    if let Some(path) = args.status_file.clone() {
        tokio::spawn(write_status(path));
    }
    {
        let (pool, wake) = (pool.clone(), wake_tx.clone());
        tokio::spawn(async move {
            while let Some((max, kept)) = limits_rx.recv().await {
                pool.set_limits(max, kept);
                let _ = wake.send(());
            }
        });
    }

    let cfg = client_config(public_ip, hub_port);
    let cfg_text = serde_json::to_string_pretty(&cfg)?;
    let cfg_path = args.data_dir.join("client-config.json");
    if let Err(e) = std::fs::write(&cfg_path, &cfg_text) {
        warn!(error = %e, "could not write client config");
    }
    info!(
        bind = %args.bind, lan_ip = %lan_ip, public_ip = %public_ip, udp_ports = %format!("{}+", args.udp_port),
        backend = ?args.backend, frame_hz = engine::session::frame_hz(), drive = ?args.drive, relay_hold_us = args.relay_hold_us,
        only_modes = ?args.only_modes, exclude_modes = ?args.exclude_modes, exclude_maps = ?args.exclude_maps,
        "echo-rust-server running"
    );
    match &backend {
        upstream::Backend::Builtin => info!(
            "client config (save as ready-at-dawn-echo-arena\\_local\\config.json; also written to {}):\n{cfg_text}",
            cfg_path.display()
        ),
        upstream::Backend::EchoRelay { url } | upstream::Backend::Nakama { url } => {
            // The query holds credentials; log where, not how.
            let host = url.split('?').next().unwrap_or(url);
            info!(serverdb = host, login = login_url.as_deref().map(|u| u.split('?').next().unwrap_or(u)), "game servers will register with the external backend");
        }
    }

    tokio::select! {
        r = http => { r??; }
        _ = pool_task => {}
        _ = tokio::signal::ctrl_c() => info!("shutting down"),
    }
    pool.shutdown().await;
    tokio::task::spawn_blocking(upnp::close_all).await.ok();
    Ok(())
}

/// `--status-file`: every game server's live state, rewritten every 2 s
/// (through a temporary file, so a reader never sees half of it).
async fn write_status(path: PathBuf) {
    let tmp = path.with_extension("tmp");
    let mut every = tokio::time::interval(Duration::from_secs(2));
    let mut warned = false;
    loop {
        every.tick().await;
        let servers: Vec<serde_json::Value> = engine::LIVE.lock().values().cloned().collect();
        let updated = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let doc = serde_json::json!({ "updated": updated, "version": env!("CARGO_PKG_VERSION"), "servers": servers });
        let text = serde_json::to_string(&doc).expect("json");
        if let Err(e) = std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, &path)) {
            if !warned {
                warn!(error = %e, path = %path.display(), "could not write the status file");
                warned = true;
            }
        } else {
            warned = false;
        }
    }
}

#[cfg(test)]
/// On/off switches read from the environment (BoolishValueParser) take
/// 1/0, true/false, yes/no and on/off, not only true/false.
mod boolish_env_tests {
    use super::Args;
    use clap::Parser;

    #[test]
    fn switches_take_1_0_yes_no_from_the_environment() {
        for (v, want) in [("1", true), ("true", true), ("yes", true), ("on", true), ("0", false), ("false", false), ("no", false), ("off", false)] {
            // SAFETY: only this test reads or writes ERS_ALLOW_8V8.
            unsafe { std::env::set_var("ERS_ALLOW_8V8", v) };
            let a = Args::try_parse_from(["echo-rust-server"]).unwrap_or_else(|e| panic!("ERS_ALLOW_8V8={v}: {e}"));
            assert_eq!(a.allow_8v8, want, "ERS_ALLOW_8V8={v}");
        }
        unsafe { std::env::remove_var("ERS_ALLOW_8V8") };
        assert!(!Args::try_parse_from(["echo-rust-server"]).unwrap().allow_8v8);
        assert!(Args::try_parse_from(["echo-rust-server", "--allow-8v8"]).unwrap().allow_8v8);
    }
}

#[cfg(test)]
mod public_addr_tests {
    use super::public_addrs;

    #[test]
    fn addresses_and_ranges_give_one_per_game_server() {
        let got = public_addrs(&["  a.gl.at.ply.gg:41234 ".into(), "1.2.3.4:5000-5002".into()]).unwrap();
        assert_eq!(got, ["a.gl.at.ply.gg:41234", "1.2.3.4:5000", "1.2.3.4:5001", "1.2.3.4:5002"]);
        assert!(public_addrs(&["nohost".into()]).is_err());
        assert!(public_addrs(&["h:0".into()]).is_err());
        assert!(public_addrs(&["h:9-3".into()]).is_err());
        assert!(public_addrs(&["h:1&x=y".into()]).is_err());
    }
}
