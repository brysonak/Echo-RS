//! The game-server engine: an all-Rust Echo VR dedicated server.
//!
//! One [`Instance`] owns one UDP port and hosts one lobby or match at a time.
//! It registers with a backend over the fleet protocol (protobuf `Envelope`
//! over websocket: this process's hub, or the EchoRelay/nakama bridge), and
//! runs a single task. While idle the task only waits on its socket and the
//! backend connection, so an idle instance costs no CPU. While a session runs
//! it wakes at 100 Hz for retransmits and at 20 Hz for the server frame.

pub mod announcer;
pub mod arena_checks;
pub mod awards;
pub mod balance;
pub mod body;
pub mod checks;
pub mod combat;
pub mod gear;
pub mod filter;
pub mod god;
pub mod replay;
pub mod goal;
mod link;
pub mod msg;
pub mod props;
pub mod rules;
pub mod session;
pub mod stats;
pub mod target;
pub mod transport;
pub mod veilnet;
pub mod walls;
pub mod xmas;

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use link::Link;
use crate::wire::pb;
use crate::wire::pb::envelope::Message as Em;
use prost::Message as _;
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message as WsMsg;
use tracing::{debug, info, warn};
use uuid::Uuid;

use session::{Session, SessionInfo};

#[derive(Clone, Copy, Debug)]
pub struct EngineConfig {
    /// Arena: players needed on EACH team before the pre-match countdown runs.
    pub arena_min_per_team: usize,
    /// Answer EchoCombat's VeilNet packets.
    pub veilnet: bool,
    /// EchoCombat's MEDIGUN is allowed (only from `echocombat.ini`).
    pub medigun: bool,
    /// What wakes the game server between packets and frames.
    pub drive: Drive,
    /// Event drive: how long relayed player state is held to gather more
    /// before it goes out ahead of the next server frame (0: it waits for
    /// the frame).
    pub relay_hold: Duration,
}

impl EngineConfig {
    /// The session's relay hold: only in event drive.
    fn session_relay_hold(&self) -> Option<Duration> {
        (self.drive == Drive::Event && !self.relay_hold.is_zero()).then_some(self.relay_hold)
    }
}

/// What runs a game server's timed work (resends, gear timers, late
/// balance tables, map switches, the end of a match).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Drive {
    /// A 10 ms service pass, whether or not anything is due.
    #[default]
    Tick,
    /// No service tick: state checks run with each server frame and the
    /// timed work wakes at its own deadline.
    Event,
}

/// How long after a wire frame boundary the frame clock ticks: enough that
/// the frame has begun when the sessions read the clock.
const FRAME_WAKE_MARGIN_US: u64 = 100;

/// Wakes in event drive come at least this far apart, so a deadline that
/// stays in the past cannot spin the loop.
const EVENT_MIN_SLEEP: Duration = Duration::from_millis(1);

/// What each game server is doing (instance -> JSON), for `--status-file`.
pub static LIVE: parking_lot::Mutex<BTreeMap<u32, serde_json::Value>> = parking_lot::const_mutex(BTreeMap::new());

fn publish(idx: u32, port: u16, session: Option<&Session>) {
    // `god_voice`: whether god voice is heard in this game now (`god-target`).
    let god_voice = session.is_some_and(|s| god::target().matches(port, Some(s.info.lobby)));
    let v = serde_json::json!({ "instance": idx, "port": port, "session": session.map(Session::status), "god_voice": god_voice });
    LIVE.lock().insert(idx, v);
}

/// Takes the instance out of [`LIVE`] however its task ends.
struct Unlist(u32);
impl Drop for Unlist {
    fn drop(&mut self) {
        LIVE.lock().remove(&self.0);
    }
}

pub struct Instance {
    pub port: u16,
    pub task: JoinHandle<()>,
    stop: watch::Sender<bool>,
}

impl Instance {
    pub async fn stop(self) {
        self.stop.send_replace(true);
        let mut task = self.task;
        if tokio::time::timeout(Duration::from_secs(5), &mut task).await.is_err() {
            task.abort();
        }
    }
}

pub fn start(idx: u32, socket: UdpSocket, fleet_url: String, cfg: EngineConfig) -> std::io::Result<Instance> {
    let port = socket.local_addr()?.port();
    let (stop, stop_rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        run(idx, socket, fleet_url, stop_rx, cfg).await;
    });
    Ok(Instance { port, task, stop })
}

fn env(m: Em) -> pb::Envelope {
    pb::Envelope { cid: Uuid::new_v4().to_string(), message: Some(m) }
}

fn session_event(lobby: Uuid, code: pb::lobby_session_event_message::Code) -> pb::Envelope {
    env(Em::LobbySessionEvent(pb::LobbySessionEventMessage { lobby_session_id: lobby.to_string(), code: code as i32 }))
}

/// Mode and level from the backend's session settings.
fn session_info(c: &pb::LobbySessionCreateMessage) -> SessionInfo {
    let lobby = c.lobby_session_id.parse().unwrap_or_else(|_| Uuid::new_v4());
    let settings: serde_json::Value = serde_json::from_str(&c.settings_json).unwrap_or_default();
    let num = |k: &str| {
        settings.get(k).and_then(|v| v.as_i64().map(|n| n as u64).or_else(|| v.as_u64()).or_else(|| v.as_str().map(crate::sns::symbol)))
    };
    let mode = num("gametype").filter(|m| *m != 0).unwrap_or(msg::SOCIAL_MODES[0]);
    let arena_modes = ["echo_arena", "echo_arena_private", "echo_arena_tournament", "echo_arena_public_ai", "mpl_tutorial_arena"];
    let combat_modes = ["echo_combat", "echo_combat_private", "echo_combat_tournament"];
    let combat = combat_modes.iter().any(|m| crate::sns::symbol(m) == mode);
    let level = num("level").filter(|l| *l != 0 && *l != u64::MAX);
    let level = match level {
        // A combat session needs a combat map: EchoRelay's public combat queue
        // sends none (or the social lobby's), which used to land players in the
        // social lobby as combat players. Pick one of the maps this server
        // hosts. Any other level is kept, a custom one included: the session
        // runs it on its game type's usual map's data (SessionInfo::data).
        _ if combat && level.is_none_or(|l| l == msg::LEVEL_SOCIAL) => combat_map(mode),
        Some(l) => l,
        None if arena_modes.iter().any(|m| crate::sns::symbol(m) == mode) => msg::LEVEL_ARENA,
        None => msg::LEVEL_SOCIAL,
    };
    SessionInfo { lobby, mode, level }
}

/// A random combat map this server hosts for `mode` (any, if it hosts none).
fn combat_map(mode: u64) -> u64 {
    let ok: Vec<u64> = combat::LEVELS.iter().copied().filter(|&l| filter::allows(mode, l)).collect();
    let from = if ok.is_empty() { combat::LEVELS.to_vec() } else { ok };
    from[rand::random::<usize>() % from.len()]
}

async fn run(idx: u32, socket: UdpSocket, url: String, mut stop: watch::Receiver<bool>, cfg: EngineConfig) {
    let port = socket.local_addr().map(|a| a.port()).unwrap_or(0);
    let _unlist = Unlist(idx);
    publish(idx, port, None);
    serve(idx, port, &socket, Link::new(url), &mut stop, cfg).await;
}

/// Server frames for every game server, from one thread that sleeps to each
/// frame's own time. A tokio interval lands on whole milliseconds, so 120 Hz
/// frames came 8, 8 and 9 ms apart, and each client saw everyone's states
/// arrive that unevenly. The thread's sleep is a high-resolution timer on
/// Windows and Linux alike; a late frame is skipped, not caught up.
///
/// Each tick lands just after a wire frame boundary (`FRAME_WAKE_MARGIN_US`),
/// so it always finds exactly the next wire frame. Ticking on its own
/// schedule, the thread drifted against the wire clock (8333 µs frames
/// against 8333.3 µs sleeps); around each crossing, for half a minute at a
/// time, ticks fell on both sides of a boundary: one found no new frame and
/// the next sent two, 16.7 ms apart (11% of frames in one 30 s window).
fn frame_ticks() -> watch::Receiver<u64> {
    static TICKS: std::sync::OnceLock<watch::Sender<u64>> = std::sync::OnceLock::new();
    TICKS
        .get_or_init(|| {
            let (tx, _) = watch::channel(0u64);
            let ticker = tx.clone();
            let run = move || {
                // When this tick is due, before snapping to a wire boundary
                // (below 120 Hz a tick spans several wire frames, unevenly).
                let mut ideal = session::wire_boundary_at_or_after(session::clock_now_us());
                loop {
                    ideal += 1_000_000 / session::frame_hz().max(1);
                    let tick = session::wire_tick_us();
                    let now = session::clock_now_us();
                    let mut boundary = session::wire_boundary_at_or_after(ideal.saturating_sub(tick / 4));
                    if boundary + FRAME_WAKE_MARGIN_US <= now {
                        // Late (the thread was not scheduled): on to the next.
                        boundary = session::wire_boundary_at_or_after(now);
                        ideal = boundary;
                    }
                    let wake = boundary + FRAME_WAKE_MARGIN_US;
                    if wake > now {
                        std::thread::sleep(Duration::from_micros(wake - now));
                    }
                    ticker.send_modify(|n| *n = n.wrapping_add(1));
                }
            };
            if let Err(e) = std::thread::Builder::new().name("frame-clock".into()).spawn(run) {
                tracing::error!(error = %e, "frame clock thread did not start");
            }
            tx
        })
        .subscribe()
}

/// What a game server tells the backend it runs. The website shows the number
/// from it, and the whole text when hovered.
pub const SERVER_VERSION: &str = concat!("EchoRustServer ", env!("CARGO_PKG_VERSION"));

fn registration(idx: u32, port: u16) -> WsMsg {
    let reg = env(Em::GameServerRegistration(pb::GameServerRegistrationMessage {
        server_id: u64::from(idx) << 16 | u64::from(port),
        internal_ip_address: "127.0.0.1".into(),
        port: u32::from(port),
        time_step_usecs: 1_000_000 / 120,
        version: SERVER_VERSION.into(),
        installed_levels: filter::installed_levels(),
        ..Default::default()
    }));
    WsMsg::Binary(reg.encode_to_vec())
}

/// Runs the instance until it is stopped. Its session does not depend on the
/// backend connection (see `link.rs`).
async fn serve(idx: u32, port: u16, socket: &UdpSocket, mut link: Link, stop: &mut watch::Receiver<bool>, cfg: EngineConfig) {
    let mut session: Option<Session> = None;
    // Players' keys that came just before their session (nakama sends them early).
    let mut early_keys: Vec<pb::SnsLobbySessionSuccessV5Message> = Vec::new();
    let mut veil = veilnet::VeilNet::new(cfg.veilnet, cfg.medigun);
    let mut buf = vec![0u8; 2048];
    // Tick drive: service (flush) every 10 ms. Game frames at `--frame-hz`.
    let mut tick = tokio::time::interval(Duration::from_millis(10));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut frames = frame_ticks();
    let mut god = god::subscribe();
    let mut host_cmds = target::subscribe();
    let mut outbox: Vec<pb::Envelope> = Vec::new();

    let event = cfg.drive == Drive::Event;
    let mut wakes: u64 = 0;
    let mut wakes_logged = Instant::now();
    let mut published = (Instant::now(), false);
    // How often the backend dropped the running match without a kick.
    let mut dropped = 0u32;
    loop {
        if *stop.borrow() && session.is_none() {
            return;
        }
        // The backend no longer has the running match: leave it (after `outbox`).
        let mut detach = false;
        let live = session.is_some();
        // The status snapshot: each second, and at once when a session starts or ends.
        if published.0.elapsed() >= Duration::from_secs(1) || published.1 != session.is_some() {
            publish(idx, port, session.as_ref());
            published = (Instant::now(), session.is_some());
        }
        // Event drive: no server frames while nobody is connected (the
        // session's deadlines still wake it: an empty session's end, a
        // finished match's close). A connecting player's first packet makes
        // a peer, and the frames resume.
        let frames_on = session.as_ref().is_some_and(|s| !event || s.peer_count() > 0);
        // Event drive: sleep to the earliest timed work (or the idle end).
        let now = Instant::now();
        let wake = if event {
            if now.duration_since(wakes_logged) >= Duration::from_secs(30) {
                if wakes > 0 {
                    debug!(instance = idx, wakes_per_s = wakes as f64 / now.duration_since(wakes_logged).as_secs_f64(), "event drive deadline wakes");
                }
                wakes = 0;
                wakes_logged = now;
            }
            let due = session.as_ref().and_then(|s| [s.next_deadline(now), veil.next_due(), idle_end_at(s)].into_iter().flatten().min());
            due.unwrap_or(now + Duration::from_secs(3600)).max(now + EVENT_MIN_SLEEP)
        } else {
            now + Duration::from_secs(3600)
        };
        tokio::select! {
            _ = stop.changed() => {
                if let Some(mut s) = session.take() {
                    s.close();
                    send_udp(socket, &mut s).await;
                    outbox.push(session_event(s.info.lobby, pb::lobby_session_event_message::Code::Ended));
                }
                for e in outbox.drain(..) {
                    link.push(e).await;
                }
                link.close().await;
                return;
            }
            ev = link.next(live) => match ev {
                link::Event::Up => {
                    // With a match running, the bridge asks for it first.
                    if !link.resuming {
                        link.restate(false);
                        link.send_now(registration(idx, port)).await;
                    }
                }
                link::Event::Down => if let Some(s) = session.as_mut() {
                    s.backend_lost();
                    outbox.append(&mut s.fleet_out);
                },
                link::Event::Msg(WsMsg::Binary(d)) => {
                    let Ok(e) = pb::Envelope::decode(d.as_slice()) else { continue };
                    if matches!(e.message, Some(Em::GameServerRegistrationSuccess(_) | Em::LobbySessionCreate(_))) && !link.registered {
                        link.on_registered().await;
                        if let Some(s) = session.as_mut() {
                            info!(instance = idx, lobby = %s.info.lobby, players = s.people(), "the backend is back and has the match again");
                            s.backend_back();
                            outbox.append(&mut s.fleet_out);
                        }
                    }
                    detach = on_fleet(idx, port, e, &mut session, &mut early_keys, &mut outbox, cfg);
                }
                link::Event::Msg(WsMsg::Ping(p)) => link.send_now(WsMsg::Pong(p)).await,
                link::Event::Msg(WsMsg::Text(t)) => match serde_json::from_str::<ResumeWord>(&t) {
                    Ok(w) if w.resume == "send" => {
                        let offer = session.as_ref().map(|s| serde_json::json!({ "lobby_id": s.info.lobby, "entrant_ids": s.entrants() }));
                        link.restate(offer.is_some());
                        link.send_now(WsMsg::Text(serde_json::json!({ "resume": offer }).to_string())).await;
                        link.send_now(registration(idx, port)).await;
                    }
                    Ok(_) => {
                        if let Some(s) = session.as_ref() {
                            info!(instance = idx, lobby = %s.info.lobby, players = s.people(), "the backend cannot take the match back; it goes on without it to its end");
                            link.give_up_resuming();
                        } else {
                            link.hang_up();
                        }
                    }
                    Err(_) => on_mute(idx, &t, session.as_mut()),
                },
                link::Event::Msg(_) => {}
            },
            r = socket.recv_from(&mut buf) => {
                let Ok((n, from)) = r else { continue };
                handle_datagram(socket, &mut session, &mut veil, from, &buf[..n]).await;
                // Drain whatever else is already queued, then answer in one go.
                for _ in 0..256 {
                    match socket.try_recv_from(&mut buf) {
                        Ok((n, from)) => handle_datagram(socket, &mut session, &mut veil, from, &buf[..n]).await,
                        Err(_) => break,
                    }
                }
                if let Some(s) = session.as_mut() {
                    s.flush_reliable();
                    send_udp(socket, s).await;
                    outbox.append(&mut s.fleet_out);
                }
            }
            g = god.recv() => {
                // Lagged: frames dropped for a busy server; carry on.
                if let Ok(f) = g
                    && let Some(s) = session.as_mut()
                    && f.to.matches(port, Some(s.info.lobby))
                {
                    s.god_voice(f.slot, &f.opus);
                    send_udp(socket, s).await;
                }
            }
            c = host_cmds.recv() => {
                if let Ok(c) = c
                    && let Some(s) = session.as_mut()
                    && c.0.matches(port, Some(s.info.lobby))
                {
                    match &c.1 {
                        target::GameCmd::Rule { name, value } => match s.host_rule(name, *value) {
                            Ok(v) => info!(instance = idx, port, lobby = %s.info.lobby, rule = %name, value = v, "game-rule: set by the host"),
                            Err(e) => warn!(instance = idx, port, lobby = %s.info.lobby, rule = %name, "game-rule: {e}"),
                        },
                        target::GameCmd::Balance(m) => {
                            let n = s.host_balance(m.clone());
                            info!(instance = idx, port, lobby = %s.info.lobby, documents = m.len(), players = n, "game-balance: this match's own balance, sent again to its players");
                        }
                        target::GameCmd::OpenDoors => {
                            let n = s.host_open_doors();
                            info!(instance = idx, port, lobby = %s.info.lobby, events = n, "open-doors: the match's reached doors sent again");
                        }
                    }
                    s.flush_reliable();
                    send_udp(socket, s).await;
                }
            }
            _ = frames.changed(), if frames_on => {
                let s = session.as_mut().expect("guarded");
                s.server_frame();
                if event {
                    // No service tick: the state checks ride on the frame.
                    veil_pass(socket, s, &mut veil).await;
                    s.poll();
                    s.flush_reliable();
                }
                send_udp(socket, s).await;
                outbox.append(&mut s.fleet_out);
                if event {
                    end_if_done(idx, socket, &mut session, &mut outbox).await;
                }
            }
            _ = tick.tick(), if session.is_some() && !event => {
                let s = session.as_mut().expect("guarded");
                veil_pass(socket, s, &mut veil).await;
                s.service();
                send_udp(socket, s).await;
                outbox.append(&mut s.fleet_out);
                end_if_done(idx, socket, &mut session, &mut outbox).await;
            }
            _ = tokio::time::sleep_until(wake.into()), if session.is_some() && event => {
                let s = session.as_mut().expect("guarded");
                wakes += 1;
                veil_pass(socket, s, &mut veil).await;
                s.timed();
                send_udp(socket, s).await;
                outbox.append(&mut s.fleet_out);
                end_if_done(idx, socket, &mut session, &mut outbox).await;
            }
        }
        for e in outbox.drain(..) {
            link.push(e).await;
        }
        if live && session.is_none() {
            link.match_over();
            dropped = 0;
        }
        if detach && let Some(s) = session.as_mut() {
            dropped += 1;
            warn!(instance = idx, lobby = %s.info.lobby, players = s.people(), "the backend dropped the match with players still in it; the match goes on");
            if dropped < MAX_DROPPED {
                link.hang_up();
            } else {
                link.give_up_resuming();
            }
            s.backend_lost();
            s.fleet_out.clear();
        }
    }
}

/// A match the backend took back and dropped again this often is played to
/// its end without it.
const MAX_DROPPED: u32 = 3;

/// The bridge's word on a running match (see `link.rs`).
#[derive(serde::Deserialize)]
struct ResumeWord {
    resume: String,
}

/// Whether this game server has a session: the backend may think it idle
/// while it is away.
pub fn hosting(idx: u32) -> bool {
    LIVE.lock().get(&idx).is_some_and(has_session)
}

pub fn hosting_any() -> bool {
    LIVE.lock().values().any(has_session)
}

fn has_session(v: &serde_json::Value) -> bool {
    v.get("session").is_some_and(|s| !s.is_null())
}

/// Draining for an update: every running match stops taking players, no new
/// session starts, and each game server stops once its session is over.
static DRAINING: AtomicBool = AtomicBool::new(false);

pub fn set_draining() {
    DRAINING.store(true, Ordering::Relaxed);
}

pub fn draining() -> bool {
    DRAINING.load(Ordering::Relaxed)
}

/// This host's public IPv4 (what players are given), for the Ipv6Bridge
/// plugin's question; 0 until known.
static BRIDGE_IPV4: AtomicU32 = AtomicU32::new(0);

pub fn set_bridge_ipv4(ip: Ipv4Addr) {
    BRIDGE_IPV4.store(u32::from(ip), Ordering::Relaxed);
}

/// A dual-stack socket reports IPv4 players as `::ffff:a.b.c.d`: the rest
/// of the server sees them as plain IPv4, as on an IPv4-only socket.
fn canonical(a: SocketAddr) -> SocketAddr {
    SocketAddr::new(a.ip().to_canonical(), a.port())
}

/// Sends to `to`, mapping an IPv4 player into IPv6 form on a dual-stack socket.
async fn send_to(socket: &UdpSocket, v6: bool, d: &[u8], to: SocketAddr) -> std::io::Result<usize> {
    let to = match to {
        SocketAddr::V4(v) if v6 => SocketAddr::new(v.ip().to_ipv6_mapped().into(), v.port()),
        _ => to,
    };
    socket.send_to(d, to).await
}

async fn handle_datagram(socket: &UdpSocket, session: &mut Option<Session>, veil: &mut veilnet::VeilNet, from: SocketAddr, d: &[u8]) {
    let from = canonical(from);
    // Which lobby to load, asked just before a game joins, from a port of its
    // own: one packet back for each, no larger.
    if let Some(p) = veilnet::lobby_answer(d, |want| xmas::on_ask(xmas::season(), want)) {
        info!(%from, wants = d[5], granted = p[5], "lobby ask answered");
        let _ = send_to(socket, is_v6(socket), &p, from).await;
        return;
    }
    // EchoCombat's own packets, on the game's socket (never game traffic).
    if let Some((kind, id)) = veilnet::parse(d) {
        // VeilNet packets carry no MAC. Only a player in this match (an
        // address that proved its session keys) changes rules, relays events
        // or is remembered as a client; anyone else's hello gets one answer
        // back, no more, so the port can't be used to multiply traffic.
        let Some(peer) = session.as_ref().and_then(|s| s.veil_peer(from)) else {
            if kind == b'H'
                && let Some(p) = veil.stranger_answer()
            {
                let _ = send_to(socket, is_v6(socket), &p, from).await;
            }
            return;
        };
        // A game that speaks VeilNet over its game connection: raw packets
        // from it (or spoofed as it) are not taken.
        if session.as_ref().is_some_and(|s| s.veil_over_game(peer)) {
            debug!(%from, "raw VeilNet packet from a game that uses its game connection: dropped");
            return;
        }
        veil.sync_session(session.as_ref().map(|s| (s.info.lobby, s.info.mode, s.info.level)));
        let mut out = veilnet::Out::new();
        // VeilNet's own address: its answers and relays go back there.
        let fresh = veil.handle(from, kind, id, Instant::now(), &mut out);
        if let Some(s) = session.as_mut() {
            if peer != from && veil.is_client(from, Instant::now()) {
                if s.mark_echocombat(peer) {
                    info!(%from, game = %peer, "VeilNet on another port than the game: EchoCombat player");
                }
            }
            if fresh && kind == b'P' {
                s.point_token(peer);
            }
            veil_sync(s, veil, &mut out);
        }
        send_veil(socket, session.as_mut(), out).await;
        return;
    }
    if d.len() == 16 && u64::from_le_bytes(d[..8].try_into().expect("8")) == msg::RAW_PING_REQUEST {
        let mut out = [0u8; 16];
        out[..8].copy_from_slice(&msg::RAW_PING_ACK.to_le_bytes());
        out[8..].copy_from_slice(&d[8..]);
        let _ = send_to(socket, is_v6(socket), &out, from).await;
        return;
    }
    if d.len() == 16 && u64::from_le_bytes(d[..8].try_into().expect("8")) == msg::BRIDGE_QUERY {
        let ip = BRIDGE_IPV4.load(Ordering::Relaxed);
        if ip != 0 {
            let mut out = [0u8; 20];
            out[..8].copy_from_slice(&msg::BRIDGE_ANSWER.to_le_bytes());
            out[8..16].copy_from_slice(&d[8..]);
            out[16..].copy_from_slice(&Ipv4Addr::from(ip).octets());
            let _ = send_to(socket, is_v6(socket), &out, from).await;
            debug!(%from, ipv4 = %Ipv4Addr::from(ip), "ipv6 bridge query answered");
        }
        return;
    }
    if let Some(s) = session.as_mut() {
        s.on_packet(from, d);
        veil_from_games(socket, s, veil).await;
    }
}

/// VeilNet packets that came over game connections (msg::VEILNET): the
/// sender is the session's own authenticated peer.
async fn veil_from_games(socket: &UdpSocket, s: &mut Session, veil: &mut veilnet::VeilNet) {
    if s.veil_inbox.is_empty() {
        return;
    }
    let inbox = std::mem::take(&mut s.veil_inbox);
    veil.sync_session(Some((s.info.lobby, s.info.mode, s.info.level)));
    let mut out = veilnet::Out::new();
    for (from, kind, id) in inbox {
        let fresh = veil.handle(from, kind, id, Instant::now(), &mut out);
        if fresh && kind == b'P' {
            s.point_token(from);
        }
    }
    veil_sync(s, veil, &mut out);
    send_veil(socket, Some(s), out).await;
}

/// EchoCombat's rules both ways: the match's state to VeilNet (may a PAUSE
/// begin, RULES page 1), then VeilNet's rules to the match.
/// VeilNet's share of a service pass: its view of the session, the end of
/// an UNPAUSE countdown, the match state, and what it has to send.
async fn veil_pass(socket: &UdpSocket, s: &mut Session, veil: &mut veilnet::VeilNet) {
    let mut veil_out = veilnet::Out::new();
    veil.sync_session(Some((s.info.lobby, s.info.mode, s.info.level)));
    veil.tick(Instant::now(), &mut veil_out);
    veil_sync(s, veil, &mut veil_out);
    send_veil(socket, Some(s), veil_out).await;
}

/// How long an empty session waits before it ends: briefly once someone had
/// joined, longer for the first player to arrive.
fn idle_limit(s: &Session) -> Duration {
    if s.closing() {
        Duration::ZERO
    } else if s.ever_joined {
        Duration::from_secs(3)
    } else {
        Duration::from_secs(90)
    }
}

/// When an empty session is due to end (event drive's wake for it).
fn idle_end_at(s: &Session) -> Option<Instant> {
    (s.peer_count() == 0).then(|| s.last_activity + idle_limit(s) + Duration::from_millis(1))
}

/// Ends the session once nobody is left, or once a finished match is due to
/// close.
async fn end_if_done(idx: u32, socket: &UdpSocket, session: &mut Option<Session>, outbox: &mut Vec<pb::Envelope>) {
    let Some(s) = session.as_mut() else { return };
    if s.peer_count() == 0 && s.last_activity.elapsed() > idle_limit(s) {
        info!(instance = idx, lobby = %s.info.lobby, frames = s.frames_run(), "session empty; ending");
        if !s.backend_told_ended() {
            outbox.push(session_event(s.info.lobby, pb::lobby_session_event_message::Code::Ended));
        }
        *session = None;
    } else if s.finished() {
        // A public match is over and everyone went back to the lobby, or
        // only spectators are left: idle now, so nobody rejoins the
        // finished game.
        info!(instance = idx, lobby = %s.info.lobby, players = s.peer_count(), frames = s.frames_run(), "match over; ending the session");
        s.close();
        send_udp(socket, s).await;
        // The backend heard Ended when the match ended (`set_closing`).
        if !s.backend_told_ended() {
            outbox.push(session_event(s.info.lobby, pb::lobby_session_event_message::Code::Ended));
        }
        *session = None;
    }
}

fn veil_sync(s: &mut Session, veil: &mut veilnet::VeilNet, out: &mut veilnet::Out) {
    let now = Instant::now();
    for a in s.peer_addrs() {
        if veil.is_client(a, now) {
            let _ = s.mark_echocombat(a);
        }
    }
    let (pause_ok, total) = s.echocombat_state();
    veil.set_match(pause_ok, total, Instant::now(), out);
    s.set_echocombat(veil.rules());
    // A post-match map button: the session reloads on that map, then the
    // EchoCombat clients are told to follow. Only if every player in the
    // match has EchoCombat: anyone else's game would stay on the old map.
    if let Some(k) = veil.take_map_ask() {
        let now = Instant::now();
        let without = s.joined_addrs().into_iter().filter(|a| !veil.is_client(*a, now)).count();
        if without > 0 {
            info!(map = k, without, "map switch refused: players without EchoCombat would stay on the old map");
        } else if s.request_map(k) {
            veil.announce_map(k, now, out);
        }
    }
}

fn is_v6(socket: &UdpSocket) -> bool {
    socket.local_addr().is_ok_and(|l| l.is_ipv6())
}

/// VeilNet's packets: over the game connection to games that speak it
/// there, as raw packets to the rest.
async fn send_veil(socket: &UdpSocket, mut session: Option<&mut Session>, out: veilnet::Out) {
    let v6 = is_v6(socket);
    for (to, d) in out {
        if let Some(s) = session.as_deref_mut()
            && s.veil_over_game(to)
        {
            s.veil_send(to, &d);
            continue;
        }
        if let Err(e) = send_to(socket, v6, &d, to).await {
            debug!(%to, error = %e, "udp send failed");
        }
    }
}

async fn send_udp(socket: &UdpSocket, s: &mut Session) {
    let v6 = is_v6(socket);
    for (to, d) in s.udp_out.drain(..) {
        if let Err(e) = send_to(socket, v6, &d, to).await {
            debug!(%to, error = %e, "udp send failed");
        }
    }
}

/// atlas's server mute (`ERGameServerMuteEntrants`), which the bridge passes
/// on as a text frame: the fleet protobuf has no message for it.
#[derive(serde::Deserialize)]
pub(crate) struct MuteEntrants {
    pub entrant_ids: Vec<uuid::Uuid>,
    pub muted: bool,
}

fn on_mute(idx: u32, text: &str, session: Option<&mut Session>) {
    let m: MuteEntrants = match serde_json::from_str(text) {
        Ok(m) => m,
        Err(e) => {
            warn!(instance = idx, error = %e, "unreadable mute from the backend");
            return;
        }
    };
    let Some(s) = session else {
        debug!(instance = idx, "mute with no session running; dropped");
        return;
    };
    let changed = s.set_muted(&m.entrant_ids, m.muted);
    info!(instance = idx, lobby = %s.info.lobby, muted = m.muted, entrants = ?m.entrant_ids, changed, "server mute");
}

/// A message from the backend. True: the backend no longer has the running
/// match, though people are playing it.
fn on_fleet(
    idx: u32,
    port: u16,
    e: pb::Envelope,
    session: &mut Option<Session>,
    early_keys: &mut Vec<pb::SnsLobbySessionSuccessV5Message>,
    out: &mut Vec<pb::Envelope>,
    cfg: EngineConfig,
) -> bool {
    let Some(m) = e.message else { return false };
    match m {
        Em::GameServerRegistrationSuccess(r) => {
            debug!(instance = idx, port, server_id = r.server_id, external_ip = %r.external_ip_address, "registered");
        }
        Em::LobbySessionCreate(c) => {
            let info = session_info(&c);
            if let Some(s) = session.as_ref() {
                if s.info.lobby == info.lobby {
                    debug!(instance = idx, lobby = %info.lobby, "session already running");
                    return false;
                }
                // The backend lost its place (it dropped the match, or
                // restarted): nobody is thrown out for another match.
                if s.wanted() {
                    out.push(session_event(info.lobby, pb::lobby_session_event_message::Code::Ended));
                    return true;
                }
            }
            if let Some(mut old) = session.take() {
                old.close();
            }
            if draining() {
                info!(instance = idx, port, lobby = %info.lobby, "session refused: draining for an update");
                out.push(session_event(info.lobby, pb::lobby_session_event_message::Code::Ended));
                return false;
            }
            if !filter::allows(info.mode, info.level) {
                warn!(
                    instance = idx, port, lobby = %info.lobby,
                    mode = %filter::mode_name(info.mode), level = %filter::level_name(info.level),
                    "session refused: mode or map not hosted here"
                );
                out.push(session_event(info.lobby, pb::lobby_session_event_message::Code::Ended));
                return false;
            }
            info!(
                instance = idx, port, lobby = %info.lobby,
                mode = format_args!("{:#018x}", info.mode), level = format_args!("{:#018x}", info.level),
                "session started"
            );
            let lobby = info.lobby;
            let mut sess = Session::new(info, cfg.arena_min_per_team);
            sess.set_relay_hold(cfg.session_relay_hold());
            #[cfg(test)]
            sess.seat_for_test(&c.settings_json);
            for k in early_keys.drain(..) {
                if k.lobby_id.parse::<Uuid>().map_or(true, |l| l == lobby || l.is_nil()) {
                    sess.add_keys(&k);
                }
            }
            *session = Some(sess);
            out.push(session_event(lobby, pb::lobby_session_event_message::Code::Started));
        }
        Em::LobbySessionSuccessV5(s) => match session.as_mut() {
            Some(sess) => sess.add_keys(&s),
            None => {
                // Kept for the session that is about to start.
                if early_keys.len() < 64 {
                    early_keys.push(s);
                }
                debug!(instance = idx, "entrant keys arrived before the session; holding them");
            }
        },
        Em::LobbyEntrantsAccept(a) => {
            if let Some(s) = session.as_mut() {
                s.on_accept(&a.entrant_ids, true, 0);
                out.append(&mut s.fleet_out);
            }
        }
        Em::LobbyEntrantReject(r) => {
            if let Some(s) = session.as_mut() {
                s.on_accept(&r.entrant_ids, false, r.code);
                out.append(&mut s.fleet_out);
            }
        }
        Em::LobbyEntrantRemoved(r) => {
            if let Some(s) = session.as_mut() {
                s.kick(&r.entrant_id);
                s.fleet_out.clear(); // the backend already knows
            }
        }
        Em::LobbySessionEvent(ev) if ev.code == pb::lobby_session_event_message::Code::Ended as i32 => {
            // Not this session's (a parked one the backend gave up).
            if session.as_ref().is_some_and(|s| ev.lobby_session_id.parse::<Uuid>().is_ok_and(|l| l != s.info.lobby)) {
                return false;
            }
            // To end a match the backend removes its players first. Without
            // that, it only lost its own connections to them (their login
            // dropped), and they are still playing.
            if session.as_ref().is_some_and(Session::wanted) {
                return true;
            }
            // On its way out: a finished match, or everyone was just told to
            // go. It closes by itself, once they have heard.
            if session.as_ref().is_some_and(Session::leaving) {
                return false;
            }
            if let Some(mut s) = session.take() {
                info!(instance = idx, lobby = %s.info.lobby, frames = s.frames_run(), "backend ended the session");
                s.close();
                // Datagrams left in s.udp_out are best effort; the peers time out anyway.
            }
        }
        _ => {}
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(settings: &str) -> SessionInfo {
        session_info(&pb::LobbySessionCreateMessage { settings_json: settings.into(), ..Default::default() })
    }

    /// Event drive wakes for an empty session's end: 90 s before anyone
    /// joined, nothing while someone is connected.
    #[test]
    fn idle_end_waits_for_an_empty_session() {
        let s = Session::new(SessionInfo { lobby: Uuid::nil(), mode: 0, level: msg::LEVEL_SOCIAL }, 1);
        let at = idle_end_at(&s).expect("empty");
        assert!(at > s.last_activity + Duration::from_secs(90));
        assert!(at < s.last_activity + Duration::from_secs(91));
    }

    /// A level this server has no data for is hosted on its game type's
    /// usual map's data; clients still load the level asked for.
    #[test]
    fn custom_levels_run_on_their_game_types_map() {
        let arena = crate::sns::symbol("echo_arena_private") as i64;
        let mini = crate::sns::symbol("mpl_arena_mini_test");
        let i = info(&format!(r#"{{"gametype":{arena},"level":{}}}"#, mini as i64));
        assert_eq!(i.level, mini);
        assert_eq!(i.data(), msg::LEVEL_ARENA);
        let combat = crate::sns::symbol("echo_combat") as i64;
        assert_eq!(info(&format!(r#"{{"gametype":{combat},"level":{}}}"#, mini as i64)).data(), combat::LEVELS[0]);
        let social = crate::sns::symbol("social_2.0") as i64;
        assert_eq!(info(&format!(r#"{{"gametype":{social},"level":{}}}"#, mini as i64)).data(), msg::LEVEL_SOCIAL);
        // Known maps run on their own data.
        assert_eq!(info(&format!(r#"{{"gametype":{combat},"level":{}}}"#, combat::LEVEL_GAUSS as i64)).data(), combat::LEVEL_GAUSS);
        // Its ids are the arena's, labelled with the level the client asked for.
        let arena_ids = msg::ids_response(msg::LEVEL_ARENA, msg::LEVEL_ARENA, 0).expect("arena ids");
        assert_eq!(arena_ids[..8], msg::LEVEL_ARENA.to_le_bytes());
        let ids = msg::relabel_level(arena_ids, mini);
        assert_eq!(ids[..8], mini.to_le_bytes());
        assert_eq!(ids[8..], arena_ids[8..]);
        // An arena session on a custom map gets the arena's rules.
        let s = Session::new(i, 1);
        assert!(s.status()["score"]["phase"].is_string(), "{}", s.status());
    }

    #[test]
    fn combat_sessions_get_a_combat_map() {
        let combat = crate::sns::symbol("echo_combat") as i64;
        // EchoRelay's public combat queue: no map, or the social lobby's.
        for s in [format!(r#"{{"gametype":{combat}}}"#), format!(r#"{{"gametype":{combat},"level":{}}}"#, msg::LEVEL_SOCIAL as i64)] {
            assert!(combat::LEVELS.contains(&info(&s).level), "{s}");
        }
        // A combat map asked for is kept, and so is any other level.
        let s = format!(r#"{{"gametype":{combat},"level":{}}}"#, combat::LEVEL_FISSION as i64);
        assert_eq!(info(&s).level, combat::LEVEL_FISSION);
        let custom = crate::sns::symbol("mpl_combat_test_map");
        let s = format!(r#"{{"gametype":{combat},"level":{}}}"#, custom as i64);
        assert_eq!(info(&s).level, custom);
        // Social and arena unchanged.
        assert_eq!(info("{}").level, msg::LEVEL_SOCIAL);
        let arena = crate::sns::symbol("echo_arena") as i64;
        assert_eq!(info(&format!(r#"{{"gametype":{arena}}}"#)).level, msg::LEVEL_ARENA);
    }
}
