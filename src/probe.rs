//! Headless test client: drives the same websocket flow as the Echo VR
//! client (login → profile → config → documents → matchmaking) against any
//! compatible service (this server, EchoRelay, nakama) and reports the game
//! server it was sent to. Many clients can run at once for load testing.

use std::io::Write;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};
use uuid::Uuid;

use crate::sns::{self, Reader, SessionSuccess, Writer, XpId, sym, symbol};

/// A service socket plus messages already received but not yet consumed
/// (servers batch several messages into one frame).
struct Ws {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    pending: std::collections::VecDeque<(u64, Vec<u8>)>,
    /// Every message type received, for diagnostics.
    seen: Vec<u64>,
}

const VERSION_LOCK: u64 = 0xc62f01d78f77910d;
const APP_ID: &str = "1369078409873402";

#[derive(Clone, Debug)]
pub struct ProbeArgs {
    /// Service base, e.g. `ws://127.0.0.1:7777`.
    pub base: String,
    pub clients: usize,
    /// `social`, `arena` or `combat`.
    pub mode: String,
    pub auth: String,
    /// Keep the sockets (and so the lobby seats) open this long afterwards.
    pub hold: Duration,
    /// Join the game server over UDP and play while holding.
    pub udp: bool,
    /// Arena over UDP: play the disc (see [`ArenaBot`]).
    pub play: bool,
    /// Clients per party (each fills a match of its own); 0: one party.
    pub group: usize,
    /// The simulated network the UDP clients play over.
    pub net: NetSim,
    /// Cosmetics client 0 puts on (`slot=item`); set but empty: only look.
    pub equip: Option<Vec<String>>,
    /// The first client's account number.
    pub account: Option<u64>,
}

/// The cosmetics part of a probe client: what its game would show and send.
#[derive(Clone, Default)]
struct Wardrobe {
    /// The (slot, item) names of its profile at login.
    profile: Vec<(String, String)>,
    /// What it puts on here.
    equip: Vec<(String, String)>,
    /// What to report when done: only those slots.
    on: bool,
}

impl Wardrobe {
    /// `SR15NetCurrentLoadoutResponse`, as the game builds it from its profile.
    fn loadout(&self, slot: u16) -> Vec<u8> {
        let hex = include_str!("engine/data/probe_loadout.hex").trim().as_bytes(); // the stock one
        let mut d: Vec<u8> = hex.chunks_exact(2).map(|h| u8::from_str_radix(std::str::from_utf8(h).expect("hex"), 16).expect("hex")).collect();
        d[0..8].copy_from_slice(&u64::from(slot).to_le_bytes());
        for (s, i) in &self.profile {
            crate::engine::msg::equip_in_loadout(&mut d, symbol(s), symbol(i));
        }
        d
    }

    /// The named items of a loadout message.
    fn named(d: &[u8]) -> Vec<(String, String)> {
        let name = |s: u64| crate::upstream::cosmetic_name(s).map_or_else(|| format!("{s:#018x}"), str::to_owned);
        crate::engine::msg::parse_loadout(d).map_or_else(Vec::new, |l| l.items.iter().map(|i| (name(i.slot_type), name(i.equipped_item))).collect())
    }
}

pub struct Joined {
    pub client: usize,
    pub xpid: XpId,
    pub elapsed: Duration,
    pub success: SessionSuccess,
    pub entrants_reply: bool,
    sockets: Vec<Ws>,
    wardrobe: Wardrobe,
}

pub async fn run(args: ProbeArgs) -> Result<()> {
    let base_account = args.account.unwrap_or_else(|| 9_000_000_000 + u64::from(rand::random::<u32>() % 1_000_000) * 1000);
    let started = Instant::now();
    let tasks: Vec<_> = (0..args.clients)
        .map(|i| {
            let args = args.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(15 * i as u64)).await;
                let r = client(&args, i, XpId { platform: 7, account: base_account + i as u64 }).await;
                (i, r)
            })
        })
        .collect();
    let mut ok = Vec::new();
    let mut failed = 0;
    for t in tasks {
        match t.await? {
            (_, Ok(j)) => {
                println!(
                    "client {:>3} {}  lobby {}  server {}  team {}  {} ms{}",
                    j.client,
                    j.xpid.token(),
                    j.success.lobby_id,
                    j.success.endpoint_string(),
                    j.success.team,
                    j.elapsed.as_millis(),
                    if j.entrants_reply { "" } else { "  (no player-sessions reply)" }
                );
                ok.push(j);
            }
            (i, Err(e)) => {
                failed += 1;
                println!("client {i:>3} FAILED: {e:#}");
            }
        }
    }
    let mut lobbies: Vec<_> = ok.iter().map(|j| (j.success.lobby_id, j.success.port)).collect();
    lobbies.sort();
    lobbies.dedup();
    println!(
        "\n{} of {} clients placed in {} lobbies in {} ms ({} failed)",
        ok.len(),
        args.clients,
        lobbies.len(),
        started.elapsed().as_millis(),
        failed
    );
    for (id, port) in &lobbies {
        let n = ok.iter().filter(|j| j.success.lobby_id == *id).count();
        println!("  lobby {id} on UDP {port}: {n} players");
    }
    if let Some(j) = ok.first() {
        let s = &j.success;
        let h = hex_encode;
        println!(
            "\nUDP join check (arguments for an external test client):\n  --server {}:{} --server-enc-key {} --server-mac-key {} --server-random-key {} \
             --client-enc-key {} --client-mac-key {} --client-random-key {} --server-seq {} --client-seq {} --requested-team {}",
            s.internal_ip,
            s.port,
            h(&s.server_enc),
            h(&s.server_mac),
            h(&s.server_rnd),
            h(&s.client_enc),
            h(&s.client_mac),
            h(&s.client_rnd),
            // The client uses 63-bit sequence ids; issuers may set the top bit.
            s.server_seq & sns::SEQ_MASK,
            s.client_seq & sns::SEQ_MASK,
            s.team.max(0)
        );
    }
    if args.udp && !ok.is_empty() {
        println!("\njoining over UDP and playing for {} s ...", args.hold.as_secs());
        let plays: Vec<_> = ok
            .iter()
            .map(|j| {
                let (client, s, hold, xpid, net) = (j.client, j.success.clone(), args.hold, j.xpid, args.net);
                let play = args.play && args.mode == "arena";
                let wardrobe = j.wardrobe.clone();
                tokio::spawn(async move { (client, udp_play(&s, xpid, client as u16, hold, net, play, wardrobe).await) })
            })
            .collect();
        let mut all = UdpReport::default();
        let mut played = 0;
        for p in plays {
            match p.await? {
                (i, Ok(r)) => {
                    println!(
                        "client {i:>3} udp: accepted {}  complete {}  rx {:.0} pkt/s  reliable {}  mailbox {} ({} relayed player states)  resends {}",
                        r.accepted,
                        r.complete,
                        r.packets as f64 / r.secs,
                        r.reliable,
                        r.mailbox,
                        r.relayed,
                        r.resends
                    );
                    if !r.complete {
                        failed += 1;
                    }
                    played += 1;
                    all.secs += r.secs;
                    all.packets += r.packets;
                    all.bytes += r.bytes;
                    all.tx_packets += r.tx_packets;
                    all.tx_bytes += r.tx_bytes;
                    all.asked += r.asked;
                    all.granted += r.granted;
                    all.throws += r.throws;
                    all.shots += r.shots;
                    all.lost_tx += r.lost_tx;
                    all.lost_rx += r.lost_rx;
                    all.ages.extend(r.ages);
                    all.gaps.extend(r.gaps);
                }
                (i, Err(e)) => {
                    failed += 1;
                    println!("client {i:>3} udp FAILED: {e:#}");
                }
            }
        }
        if played > 0 {
            udp_summary(played, all);
        }
    } else if !args.hold.is_zero() && !ok.is_empty() {
        println!("\nholding {} sockets for {} s ...", ok.len(), args.hold.as_secs());
        tokio::time::sleep(args.hold).await;
    }
    for j in ok.iter_mut() {
        for ws in j.sockets.iter_mut() {
            let _ = ws.ws.close(None).await;
        }
    }
    if failed > 0 {
        bail!("{failed} probe clients failed");
    }
    Ok(())
}

fn hex_encode(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

async fn connect(base: &str, path: &str) -> Result<Ws> {
    let url = format!("{}/{}", base.trim_end_matches('/'), path);
    let (ws, _) = tokio::time::timeout(Duration::from_secs(10), connect_async(&url))
        .await
        .with_context(|| format!("connecting {url}: timed out"))?
        .with_context(|| format!("connecting {url}"))?;
    Ok(Ws { ws, pending: Default::default(), seen: Vec::new() })
}

async fn send(ws: &mut Ws, w: Writer, symbol: u64) -> Result<()> {
    let mut out = Vec::new();
    w.finish(symbol, &mut out);
    ws.ws.send(Message::Binary(out)).await?;
    Ok(())
}

/// Read until one of `want` arrives; other messages are skipped.
async fn expect(ws: &mut Ws, want: &[u64], secs: u64, what: &str) -> Result<(u64, Vec<u8>)> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(pos) = ws.pending.iter().position(|(s, _)| want.contains(s)) {
            // Messages before the match are ones the caller is not interested in.
            ws.pending.drain(..pos);
            return Ok(ws.pending.pop_front().expect("found"));
        }
        ws.pending.clear();
        let left = deadline.saturating_duration_since(Instant::now());
        let msg = tokio::time::timeout(left, ws.ws.next())
            .await
            .map_err(|_| anyhow::anyhow!("waiting for {what}: timed out; received so far: {}", ws.seen.iter().map(|s| format!("{s:#018x}")).collect::<Vec<_>>().join(" ")))?
            .with_context(|| format!("waiting for {what}: socket closed"))??;
        let data = match msg {
            Message::Binary(b) => b,
            Message::Close(c) => bail!("waiting for {what}: closed by server ({c:?})"),
            _ => continue,
        };
        for (s, p) in sns::split(&data)? {
            ws.seen.push(s);
            ws.pending.push_back((s, p.to_vec()));
        }
    }
}

fn failure_text(p: &[u8], skip: usize) -> String {
    let mut r = Reader::new(p);
    let _ = r.skip(skip);
    r.cstr().unwrap_or_default()
}

async fn client(args: &ProbeArgs, i: usize, xpid: XpId) -> Result<Joined> {
    let t0 = Instant::now();
    let name = format!("Probe{i}");
    let mut login = connect(&args.base, &format!("login?auth={}&displayname={name}", args.auth)).await?;

    // Login.
    let mut w = Writer::new();
    w.guid(Uuid::nil()).xpid(xpid).json_nt(
        &serde_json::to_vec(&json!({
            "accountid": xpid.account, "displayname": name, "bypassauth": false, "access_token": "", "nonce": "",
            "buildversion": 631547, "lobbyversion": 0, "appid": APP_ID.parse::<u64>()?, "publisher_lock": "rad15_live",
            "hmdserialnumber": "PROBE", "desiredclientprofileversion": 0,
            "system_info": {"headset_type": "No VR", "driver_version": "", "network_type": "Unknown", "video_card": "",
                            "cpu": "", "num_physical_cores": 0, "num_logical_cores": 0, "memory_total": 0, "memory_used": 0, "dedicated_gpu_memory": 0}
        }))?,
    );
    send(&mut login, w, sym::LOGIN_REQUEST).await?;
    let (s, p) = expect(&mut login, &[sym::LOGIN_SUCCESS, sym::LOGIN_FAILURE], 10, "login reply").await?;
    if s == sym::LOGIN_FAILURE {
        bail!("login rejected: {}", failure_text(&p, 24));
    }
    let mut r = Reader::new(&p);
    let session = r.guid()?;
    expect(&mut login, &[sym::GAME_SETTINGS], 5, "game settings").await?;

    // Profile.
    let mut w = Writer::new();
    w.guid(session).xpid(xpid).json_nt(br#"{"defaultclientprofileid":"default","defaultserverprofileid":"default","unlocksetids":{"all":"rad15_live"},"statgroupids":{"arena":"rad15_live","combat":"rad15_live"}}"#);
    send(&mut login, w, sym::LOGGED_IN_PROFILE_REQUEST).await?;
    let (s, p) = expect(&mut login, &[sym::LOGGED_IN_PROFILE_SUCCESS, sym::LOGGED_IN_PROFILE_FAILURE], 10, "profile").await?;
    if s != sym::LOGGED_IN_PROFILE_SUCCESS {
        bail!("profile request failed");
    }
    let mut wardrobe = Wardrobe { on: args.equip.is_some(), ..Default::default() };
    if let Some(equip) = &args.equip {
        // [platform][account] then the profiles.
        let v = p.get(16..).and_then(|b| sns::unzstd_json(&mut Reader::new(b)).ok()).unwrap_or_default();
        let slots = v["server"]["loadout"]["instances"]["unified"]["slots"].as_object().cloned().unwrap_or_default();
        wardrobe.profile = slots.iter().filter_map(|(s, i)| Some((s.clone(), i.as_str()?.to_owned()))).collect();
        println!("client {i:>3} profile at login: {}", wardrobe.profile.iter().map(|(s, i)| format!("{s}={i}")).collect::<Vec<_>>().join(" "));
        if i == 0 {
            wardrobe.equip = equip.iter().filter_map(|e| e.split_once('=')).map(|(s, i)| (s.to_owned(), i.to_owned())).collect();
        }
    }

    // Main menu config, EULA, channels (what the client fetches before the menu).
    let mut config = connect(&args.base, "config").await?;
    let mut w = Writer::new();
    w.u8(0).json_nt(br#"{"type":"main_menu","id":"main_menu"}"#);
    send(&mut config, w, sym::CONFIG_REQUEST).await?;
    let (s, _) = expect(&mut config, &[sym::CONFIG_SUCCESS, sym::CONFIG_FAILURE], 10, "main_menu config").await?;
    if s != sym::CONFIG_SUCCESS {
        bail!("main_menu config failed");
    }
    let mut w = Writer::new();
    w.cstr("en").cstr("eula");
    send(&mut login, w, sym::DOCUMENT_REQUEST).await?;
    expect(&mut login, &[sym::DOCUMENT_SUCCESS], 10, "eula document").await?;
    let mut w = Writer::new();
    w.u8(0);
    send(&mut login, w, sym::CHANNEL_INFO_REQUEST).await?;
    let (_, p) = expect(&mut login, &[sym::CHANNEL_INFO_RESPONSE], 10, "channel info").await?;
    // Like the client, matchmake in the first social channel the server lists.
    let channel = sns::unzlib_json(&mut Reader::new(&p))
        .ok()
        .and_then(|v| v["group"][0]["channeluuid"].as_str().and_then(|s| s.parse::<Uuid>().ok()))
        .unwrap_or_else(Uuid::new_v4);
    // A party per `group` clients: a lobby takes only its own party, so each
    // fills a match of its own (8: a 4v4).
    let party = if args.group > 0 { Uuid::from_u64_pair(0x7072_6f62_6570_7479, (xpid.account - i as u64) + (i / args.group) as u64) } else { channel };

    // Matchmaking.
    let (mode, level, team_flag, role) = match args.mode.as_str() {
        "arena" => ("echo_arena", "mpl_arena_a", 1u32, -1i8),
        "combat" => ("echo_combat", "mpl_combat_dyson", 1, -1),
        _ => ("social_2.0", "mpl_lobby_b2", 0, -1),
    };
    let mut matching = connect(&args.base, "matching").await?;
    let mut w = Writer::new();
    w.u64(VERSION_LOCK).u64(symbol(mode)).u64(symbol(level)).u64(symbol("DMO")).guid(session).u8(1).u32(team_flag).zeros(3);
    w.guid(Uuid::nil()).guid(party);
    w.json_nt(&serde_json::to_vec(&json!({"appid": APP_ID, "gametype": symbol(mode) as i64, "level": symbol(level) as i64}))?);
    w.xpid(xpid);
    if team_flag != 0 {
        w.u8(role as u8);
    }
    send(&mut matching, w, sym::FIND_SESSION).await?;
    let (s, p) = loop {
        let (s, p) = expect(
            &mut matching,
            // EchoRelay sends v4 and v5 back to back; the final build reads v5.
            &[sym::SESSION_SUCCESS_V5, sym::SESSION_FAILURE_V4, sym::PING_REQUEST],
            45,
            "lobby session",
        )
        .await?;
        if s != sym::PING_REQUEST {
            break (s, p);
        }
        // EchoRelay asks the client to ping candidate servers first:
        // u16, u16, u32, then [ipv4 BE internal, ipv4 BE external, u16 BE port, 2 pad].
        // Answer u64 count, then [internal, external, u32 ms] per address pair
        // (results carry no port, and EchoRelay keys them by address pair).
        let mut endpoints: Vec<&[u8]> = p.get(8..).unwrap_or_default().chunks_exact(12).map(|e| &e[0..8]).collect();
        endpoints.sort();
        endpoints.dedup();
        let mut w = Writer::new();
        w.u64(endpoints.len() as u64);
        for e in endpoints {
            w.bytes(e).u32(1);
        }
        send(&mut matching, w, sym::PING_RESPONSE).await?;
    };
    match s {
        sym::SESSION_FAILURE_V4 => {
            let mut r = Reader::new(&p);
            r.skip(24)?;
            let code = r.u32()?;
            bail!("matchmaking failed (code {code}): {}", failure_text(&p, 32));
        }
        _ => {}
    }
    let success = sns::decode_session_success_v5(&p)?;
    let elapsed = t0.elapsed();

    // The client asks who is in the lobby right after joining.
    let mut w = Writer::new();
    w.guid(session).xpid(xpid).guid(success.lobby_id).u64(symbol("DMO")).u64(1).xpid(xpid);
    send(&mut matching, w, sym::PLAYER_SESSIONS_REQUEST).await?;
    let entrants_reply = expect(&mut matching, &[sym::ENTRANTS_V3], 5, "entrants").await.is_ok();

    Ok(Joined { client: i, xpid, elapsed, success, entrants_reply, sockets: vec![login, config, matching], wardrobe })
}

/// Simulated network for `--probe-udp`: packets lost each way, and a delay
/// with random jitter on what the clients send (stands for the whole round
/// trip, so the server's ping shows it).
#[derive(Clone, Copy, Debug, Default)]
pub struct NetSim {
    pub loss_pct: f64,
    pub delay: Duration,
    pub jitter: Duration,
}

/// What one probe client saw while playing over UDP.
#[derive(Default)]
struct UdpReport {
    accepted: bool,
    complete: bool,
    secs: f64,
    packets: u64,
    /// UDP payload bytes received (IP and UDP add 28 per packet).
    bytes: u64,
    /// Sent: packets and UDP payload bytes.
    tx_packets: u64,
    tx_bytes: u64,
    /// The arena bot's grabs asked and granted, throws and shots.
    asked: u64,
    granted: u64,
    throws: u64,
    shots: u64,
    reliable: u64,
    mailbox: u64,
    relayed: u64,
    resends: u64,
    /// The simulated network's losses: sent, received.
    lost_tx: u64,
    lost_rx: u64,
    /// How old the other players' states were when they got here (µs since
    /// their client sent them).
    ages: Vec<u32>,
    /// Time between two states from the same player arriving (µs): what
    /// the game smooths their movement over.
    gaps: Vec<u32>,
}

/// Another player's state this long after the last one is a visible hitch:
/// one of their 72 Hz frames (13.9 ms) went missing or came late.
const HITCH_US: u32 = 25_000;

/// One clock for every probe client (they run in this process), so a
/// state's age is exact: client to server to client.
fn stamp_us() -> u64 {
    static BASE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    BASE.get_or_init(Instant::now).elapsed().as_micros() as u64
}

fn pct(v: &[u32], q: usize) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    f64::from(v[(v.len() - 1) * q / 100]) / 1000.0
}

/// Every client's view together: what the players would see.
fn udp_summary(clients: usize, mut all: UdpReport) {
    all.ages.sort_unstable();
    all.gaps.sort_unstable();
    let hitches = all.gaps.iter().filter(|g| **g > HITCH_US).count();
    println!(
        "\nplayers' view ({clients} clients): rx {:.0} pkt/s, {:.1} kbit/s each (with IP and UDP headers), {} states from others",
        all.packets as f64 / all.secs.max(1e-3),
        (all.bytes + 28 * all.packets) as f64 * 8.0 / 1000.0 / all.secs.max(1e-3),
        all.ages.len()
    );
    println!(
        "  state age (sent by a player -> here)  p50 {:.2}  p95 {:.2}  p99 {:.2}  max {:.2} ms",
        pct(&all.ages, 50),
        pct(&all.ages, 95),
        pct(&all.ages, 99),
        pct(&all.ages, 100)
    );
    println!(
        "  gap between one player's states       p50 {:.2}  p95 {:.2}  p99 {:.2}  max {:.2} ms  hitches (> {} ms) {:.2}%",
        pct(&all.gaps, 50),
        pct(&all.gaps, 95),
        pct(&all.gaps, 99),
        pct(&all.gaps, 100),
        HITCH_US / 1000,
        100.0 * hitches as f64 / all.gaps.len().max(1) as f64
    );
    // How unevenly they arrive: the mean distance from the senders' own
    // frame time (13.9 ms at 72 Hz), and from the median gap.
    let mean_off = |c: f64| all.gaps.iter().map(|g| (f64::from(*g) - c).abs()).sum::<f64>() / all.gaps.len().max(1) as f64 / 1000.0;
    println!(
        "  arrival spread: p5 gap {:.2} ms, mean distance from 13.89 ms {:.2} ms",
        pct(&all.gaps, 5),
        mean_off(13_889.0)
    );
    let secs = all.secs.max(1e-3) / clients as f64;
    println!(
        "  totals over {:.0} s: server sent {:.1} MB in {} packets ({:.2} Mbit/s with headers), got {:.1} MB in {} packets ({:.2} Mbit/s)",
        secs,
        all.bytes as f64 / 1e6,
        all.packets,
        (all.bytes + 28 * all.packets) as f64 * 8.0 / 1e6 / secs,
        all.tx_bytes as f64 / 1e6,
        all.tx_packets,
        (all.tx_bytes + 28 * all.tx_packets) as f64 * 8.0 / 1e6 / secs
    );
    if all.asked > 0 {
        println!("  disc: {} grabs asked, {} granted, {} throws, {} shots", all.asked, all.granted, all.throws, all.shots);
    }
        if all.lost_tx + all.lost_rx > 0 {
        println!("  simulated loss: {} sent and {} received packets dropped", all.lost_tx, all.lost_rx);
    }
}

/// Sends through the simulated network: some packets lost, the rest after
/// the delay and jitter.
fn net_send(sock: &std::sync::Arc<tokio::net::UdpSocket>, to: std::net::SocketAddr, pkts: &mut Vec<Vec<u8>>, net: NetSim, r: &mut UdpReport) {
    for p in pkts.drain(..) {
        if net.loss_pct > 0.0 && rand::random::<f64>() * 100.0 < net.loss_pct {
            r.lost_tx += 1;
            continue;
        }
        r.tx_packets += 1;
        r.tx_bytes += p.len() as u64;
        if net.delay.is_zero() && net.jitter.is_zero() {
            let _ = sock.try_send_to(&p, to);
            continue;
        }
        let d = net.delay + net.jitter.mul_f64(rand::random::<f64>());
        let sock = sock.clone();
        tokio::spawn(async move {
            tokio::time::sleep(d).await;
            let _ = sock.send_to(&p, to).await;
        });
    }
}

/// Joins the game server as the game does (connect, `SNSLobbyJoinRequestv4`)
/// and plays for `hold` (at least 5 s): once accepted, its entrant state
/// twice and an equipment update (which spawn it, so the others get its
/// body), then player state every client frame (72 Hz), acks for whatever
/// the server sends, and a disconnect at the end. Each state carries when
/// it was sent and by whom, so the others can tell how old it is.
#[allow(clippy::too_many_arguments)]
async fn udp_play(s: &SessionSuccess, xpid: XpId, id: u16, hold: Duration, net: NetSim, play: bool, wardrobe: Wardrobe) -> Result<UdpReport> {
    use crate::engine::msg::{CONNECT, DISCONNECT, ENTRANT_STATE, EQUIPMENT, JOIN_ACCEPTED, JOIN_COMPLETE, JOIN_REQUEST, PLAYER_STATE, SAVE_LOADOUT_REQUEST};
    let (_, mut t) = crate::decap::transports(&s.to_proto());
    let sock = std::sync::Arc::new(tokio::net::UdpSocket::bind("0.0.0.0:0").await?);
    let server = std::net::SocketAddr::from((s.internal_ip, s.port));
    let mut r = UdpReport::default();
    let mut out = Vec::new();
    t.queue_reliable(CONNECT, &[0; 16]);
    let mut join = [0u8; 64];
    join[17..33].copy_from_slice(Uuid::new_v4().as_bytes());
    join[37..41].copy_from_slice(&(s.team.max(0) as u32).to_le_bytes());
    t.queue_reliable(JOIN_REQUEST, &join);
    t.flush(&mut out);
    net_send(&sock, server, &mut out, net, &mut r);
    let start = Instant::now();
    let mut frame = tokio::time::interval(Duration::from_micros(13_889));
    let mut buf = vec![0u8; 2048];
    let mut seq: u32 = 0;
    let mut last_from: std::collections::HashMap<u16, u64> = std::collections::HashMap::new();
    let mut bot = play.then(|| ArenaBot::new(s.team));
    let mut handle = [0u8; 4]; // our slot and generation
    let mut equips: std::collections::VecDeque<_> = wardrobe.equip.iter().cloned().collect();
    let mut equipped_at = None;
    // ERS_PROBE_DUMP=<dir>: client 0 writes everything the server sends it
    // to <dir>/msgs.csv, in the columns --decode-netrec uses, so
    // tools/timeline.py reads our server's traffic as it reads native's.
    let mut dump = match std::env::var_os("ERS_PROBE_DUMP") {
        Some(dir) if id == 0 => {
            std::fs::create_dir_all(&dir)?;
            let mut f = std::io::BufWriter::new(std::fs::File::create(std::path::Path::new(&dir).join("msgs.csv"))?);
            writeln!(f, "dir,t,channel,type,name,mailbox_key,len,hex,peer")?;
            Some(f)
        }
        _ => None,
    };
    while start.elapsed() < hold.max(Duration::from_secs(5)) {
        tokio::select! {
            got = sock.recv_from(&mut buf) => {
                let Ok((n, _)) = got else { continue };
                if net.loss_pct > 0.0 && rand::random::<f64>() * 100.0 < net.loss_pct {
                    r.lost_rx += 1;
                    continue;
                }
                r.packets += 1;
                r.bytes += n as u64;
                let Some(rx) = t.receive(&buf[..n]) else { continue };
                let now = stamp_us();
                if let Some(f) = dump.as_mut() {
                    let at = start.elapsed().as_secs_f64();
                    for (ch, m) in rx.reliable.iter().map(|m| ("rel", m)).chain(rx.mailbox.iter().map(|m| ("mb", m))) {
                        let name = crate::wire::names::message_name(m.type_).unwrap_or("");
                        writeln!(f, "s2c,{at:.4},{ch},{:016x},{name},{},{},{},0", m.type_, m.mailbox, m.data.len(), hex_encode(&m.data))?;
                    }
                }
                for m in &rx.reliable {
                    r.reliable += 1;
                    if let Some(b) = bot.as_mut() {
                        match m.type_ {
                            JOIN_ACCEPTED => b.on_accepted(&m.data),
                            crate::engine::msg::TOUCH_GRANTED => b.on_granted(&m.data),
                            crate::engine::msg::TOUCH_DECLINED => b.on_declined(),
                            _ => {}
                        }
                    }
                    if wardrobe.on {
                        use crate::engine::msg::{ITEM_EQUIPPED, LOADOUT_REQUEST, LOADOUT_RESPONSE, SAVE_LOADOUT_SUCCESS};
                        let of = m.data.first().copied().unwrap_or(0);
                        let after = |t: Option<Instant>| t.map_or_else(String::new, |t| format!(", {} ms after the equip", t.elapsed().as_millis()));
                        match m.type_ {
                            JOIN_ACCEPTED if m.data.len() >= 17 => {
                                handle = [m.data[1], m.data[2], m.data[9], m.data[10]];
                            }
                            LOADOUT_REQUEST if m.data.len() == 4 && m.data[..2] == handle[..2] => {
                                t.queue_reliable(LOADOUT_RESPONSE, &wardrobe.loadout(u16::from(of)));
                            }
                            ITEM_EQUIPPED if m.data.len() == 32 => {
                                let name = |o: usize| crate::upstream::cosmetic_name(u64::from_le_bytes(m.data[o..o + 8].try_into().expect("8"))).unwrap_or("?");
                                println!("client {id:>3} sees slot {of} put on {}={}", name(16), name(24));
                            }
                            LOADOUT_RESPONSE | SAVE_LOADOUT_SUCCESS => {
                                let what = if m.type_ == LOADOUT_RESPONSE { "is told the loadout" } else { "has its save confirmed: the loadout" };
                                let l = Wardrobe::named(&m.data);
                                println!(
                                    "client {id:>3} {what} of slot {of}{}: {}",
                                    after(equipped_at),
                                    l.iter().filter(|(s, _)| matches!(s.as_str(), "tint" | "emote" | "banner" | "tag")).map(|(s, i)| format!("{s}={i}")).collect::<Vec<_>>().join(" ")
                                );
                            }
                            _ => {}
                        }
                    }
                    if m.type_ == JOIN_ACCEPTED && !r.accepted {
                        r.accepted = true;
                        let mut entrant = [0u8; 0x80];
                        entrant[..8].copy_from_slice(&xpid.platform.to_le_bytes());
                        entrant[8..16].copy_from_slice(&xpid.account.to_le_bytes());
                        t.queue_reliable(ENTRANT_STATE, &entrant);
                        t.queue_reliable(ENTRANT_STATE, &entrant);
                        t.queue_reliable(EQUIPMENT, &[1; 56]);
                    }
                    if m.type_ == JOIN_COMPLETE && !r.complete {
                        // As the game does once loaded: the replicated vars start.
                        t.queue_reliable(crate::engine::msg::REPLICATED_READY, &[0; 16]);
                    }
                    r.complete |= m.type_ == JOIN_COMPLETE;
                }
                for m in &rx.mailbox {
                    r.mailbox += 1;
                    if m.type_ == crate::engine::msg::PHYSICS && let Some(b) = bot.as_mut() {
                        b.on_disc(&m.data);
                    }
                    if m.type_ != PLAYER_STATE || m.data.len() < 14 {
                        continue;
                    }
                    r.relayed += 1;
                    let from = u16::from_le_bytes([m.data[12], m.data[13]]);
                    let sent = u64::from_le_bytes(m.data[4..12].try_into().expect("8 bytes"));
                    if from == id {
                        continue;
                    }
                    r.ages.push(now.saturating_sub(sent).min(u64::from(u32::MAX)) as u32);
                    if let Some(prev) = last_from.insert(from, now) {
                        r.gaps.push(now.saturating_sub(prev).min(u64::from(u32::MAX)) as u32);
                    }
                }
            }
            _ = frame.tick() => {
                if r.accepted {
                    seq = seq.wrapping_add(1);
                    let mut state = [0u8; 64];
                    state[..4].copy_from_slice(&seq.to_le_bytes());
                    state[4..12].copy_from_slice(&stamp_us().to_le_bytes());
                    state[12..14].copy_from_slice(&id.to_le_bytes());
                    t.queue_mailbox(PLAYER_STATE, u64::from(id) + 1, &state);
                    // A loadout save now and then: the server's save waits
                    // on a timer of its own (its event drive's deadline wake).
                    if wardrobe.on {
                        // One cosmetic a second, 2 s in; no save request, as
                        // some games send none.
                        if seq >= 144 && seq.is_multiple_of(72) && let Some((s, i)) = equips.pop_front() {
                            println!("client {id:>3} puts on {s}={i}");
                            let mut d = u32::from_le_bytes(handle).to_le_bytes().to_vec();
                            d.extend_from_slice(&[0; 4]);
                            for v in [crate::engine::msg::LOADOUT_UNIFIED, symbol(&s), symbol(&i)] {
                                d.extend_from_slice(&v.to_le_bytes());
                            }
                            t.queue_reliable(crate::engine::msg::ITEM_EQUIPPED, &d);
                            equipped_at = Some(Instant::now());
                        }
                    } else if seq.is_multiple_of(144) {
                        t.queue_reliable(SAVE_LOADOUT_REQUEST, &[0; 8]);
                    }
                    if r.complete && let Some(b) = bot.as_mut() {
                        b.tick(&mut t);
                    }
                }
                t.flush(&mut out);
                net_send(&sock, server, &mut out, net, &mut r);
            }
        }
    }
    r.secs = start.elapsed().as_secs_f64();
    r.resends = t.stats.resends;
    if let Some(b) = &bot {
        (r.asked, r.granted, r.throws, r.shots) = (b.asked, b.granted, b.throws, b.shots);
    }
    t.queue_reliable(DISCONNECT, &[]);
    t.flush(&mut out);
    net_send(&sock, server, &mut out, NetSim::default(), &mut r);
    Ok(r)
}

/// A probe client playing arena's disc with the game's own messages: a grab
/// is a touch request (`SR15NetTouchOwnershipTransferReliable`), the holder
/// sends the disc's transform (`SR15NetPhysicsSimStateEvent`, held flag 2 in
/// a hand, 0 thrown) and a throw is a release request then free flight.
///
/// It jousts for the server's disc once play is on, carries it toward the
/// other goal, then passes (slow, mid-field) or shoots (mostly on target,
/// some wide, bouncing off the back wall). Defenders grab shots coming at
/// their goal (saves), anyone grabs slow passes (catches, interceptions) and
/// sometimes a carried disc (steals). Goals, resets and the stats all come
/// from the server, as for real players.
pub struct ArenaBot {
    team: i16,
    slot: Option<u16>,
    generation: u16,
    seq: u16,
    /// The disc reset count to send (the server's, from grants and states).
    resets: u8,
    hold: Option<Hold>,
    seen: Option<Seen>,
    /// When the server's own disc was last seen with play on.
    free_at: Option<Instant>,
    /// The server's disc clock and when it was read, for our states' stamps.
    clock: (u64, Instant),
    asked_at: Option<Instant>,
    next_joust: Instant,
    pub asked: u64,
    pub granted: u64,
    pub throws: u64,
    pub shots: u64,
}

struct Hold {
    pos: [f32; 3],
    vel: [f32; 3],
    thrown: bool,
    since: Instant,
    carry_s: f32,
    bounced: bool,
}

struct Seen {
    owner: u16,
    pos: [f32; 3],
    vel: [f32; 3],
    held: bool,
    stamp: u32,
    at: Instant,
}

const FRAME_S: f32 = 1.0 / 72.0;
const NOBODY: u32 = u32::MAX;

fn rnd() -> f32 {
    rand::random::<f32>()
}

impl ArenaBot {
    pub fn new(team: i16) -> Self {
        let now = Instant::now();
        Self {
            team,
            slot: None,
            generation: 0,
            seq: 0,
            resets: 0,
            hold: None,
            seen: None,
            free_at: None,
            clock: (0, now),
            asked_at: None,
            next_joust: now,
            asked: 0,
            granted: 0,
            throws: 0,
            shots: 0,
        }
    }

    /// +1: this team attacks the +z goal (blue); -1 orange.
    fn attack(&self) -> f32 {
        if self.team == 1 { -1.0 } else { 1.0 }
    }

    fn handle(&self) -> u32 {
        (u32::from(self.generation) << 16) | u32::from(self.slot.unwrap_or(0))
    }

    /// `SNSLobbyJoinAcceptedv2`: [1][slot u64][generation u64]...
    pub fn on_accepted(&mut self, d: &[u8]) {
        if d.len() >= 17 {
            self.slot = Some(u64::from_le_bytes(d[1..9].try_into().expect("8")) as u16);
            self.generation = u64::from_le_bytes(d[9..17].try_into().expect("8")) as u16;
        }
    }

    pub fn on_granted(&mut self, d: &[u8]) {
        if d.len() < 0x1a {
            return;
        }
        let owner = u32::from_le_bytes(d[8..12].try_into().expect("4"));
        let flags = u16::from_le_bytes([d[0x18], d[0x19]]);
        self.resets = (flags & 0xf) as u8;
        self.asked_at = None;
        if owner == self.handle() && self.hold.as_ref().is_none_or(|h| h.thrown) {
            self.granted += 1;
            let pos = self.seen.as_ref().map_or([0.0; 3], |s| s.pos);
            self.hold = Some(Hold { pos, vel: [0.0; 3], thrown: false, since: Instant::now(), carry_s: 0.8 + 1.7 * rnd(), bounced: false });
        }
    }

    pub fn on_declined(&mut self) {
        self.asked_at = None;
    }

    /// A disc transform from the server: another player's, or its own.
    pub fn on_disc(&mut self, d: &[u8]) {
        let Some((owner, x, y, z)) = crate::engine::msg::disc_transform(d) else { return };
        let word = u32::from_le_bytes([d[24], d[25], d[26], d[27]]);
        let now = Instant::now();
        self.resets = (word & 0xf) as u8;
        let pos = [x as f32 / 1000.0, y as f32 / 1000.0, z as f32 / 1000.0];
        if owner as usize >= crate::engine::session::MAX_SLOTS {
            // The server's disc: play is on when its high nibble is 2.
            let us = u64::from_le_bytes(d[8..16].try_into().expect("8"));
            self.clock = (us, now);
            self.free_at = ((word >> 4) & 0xf == 2).then_some(now);
            self.hold = None;
            self.seen = Some(Seen { owner, pos, vel: [0.0; 3], held: false, stamp: us as u32, at: now });
            return;
        }
        if Some(owner) == self.slot {
            return;
        }
        // Someone else simulates it now: ours is gone.
        self.hold = None;
        self.free_at = None;
        let vel = match &self.seen {
            Some(s) if s.owner == owner => {
                let dt = now.duration_since(s.at).as_secs_f32().max(1e-3);
                [0, 1, 2].map(|k| (pos[k] - s.pos[k]) / dt)
            }
            _ => [0.0; 3],
        };
        let stamp = u32::from_le_bytes(d[8..12].try_into().expect("4"));
        self.seen = Some(Seen { owner, pos, vel, held: (word >> 8) & 0xf == 2, stamp, at: now });
    }

    fn touch(&mut self, new_owner: u32, believed: u32, stamp: u32, exclusive: bool) -> [u8; 0x30] {
        self.seq = (self.seq % 0xfffe) + 1;
        let mut r = [0u8; 0x30];
        r[0..4].copy_from_slice(&crate::engine::msg::DISC_OBJECT_ID.to_le_bytes());
        r[4..6].copy_from_slice(&self.seq.to_le_bytes());
        r[8..12].copy_from_slice(&self.handle().to_le_bytes());
        r[0x0c..0x10].copy_from_slice(&new_owner.to_le_bytes());
        r[0x10..0x14].copy_from_slice(&believed.to_le_bytes());
        r[0x18..0x20].copy_from_slice(&[0xff; 8]);
        r[0x20..0x24].copy_from_slice(&stamp.to_le_bytes());
        r[0x28] = u8::from(exclusive);
        r
    }

    fn stamp(&self) -> u32 {
        (self.clock.0 + self.clock.1.elapsed().as_micros() as u64) as u32
    }

    /// One client frame: what to send (reliable touch requests, the disc state).
    pub fn tick(&mut self, t: &mut crate::engine::transport::Transport) {
        use crate::engine::msg::{PHYSICS, TOUCH_XFER_RELIABLE};
        let Some(slot) = self.slot else { return };
        let now = Instant::now();
        let me = self.handle();
        let a = self.attack();
        if let Some(mut h) = self.hold.take() {
            let age = h.since.elapsed().as_secs_f32();
            if !h.thrown {
                // A carry: toward the other goal, wobbling with the hand.
                h.pos[2] = (h.pos[2] + a * 3.0 * FRAME_S).clamp(-30.0, 30.0);
                h.pos[0] = 1.2 * (age * 3.1).sin();
                h.pos[1] = 0.6 * (age * 4.7).sin();
                if age >= h.carry_s {
                    let pass = rnd() < 0.25;
                    let (aim, speed) = if pass {
                        ([10.0 * rnd() - 5.0, 6.0 * rnd() - 3.0, h.pos[2] + a * 12.0], 8.0)
                    } else if rnd() < 0.7 {
                        self.shots += 1;
                        ([1.6 * rnd() - 0.8, 1.6 * rnd() - 0.8, a * 38.0], 13.0 + 5.0 * rnd())
                    } else {
                        self.shots += 1;
                        ([if rnd() < 0.5 { -5.0 } else { 5.0 }, 8.0 * rnd() - 4.0, a * 38.0], 13.0 + 5.0 * rnd())
                    };
                    let d = [0, 1, 2].map(|k| aim[k] - h.pos[k]);
                    let n = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt().max(1e-3);
                    h.vel = d.map(|v| v / n * speed);
                    h.thrown = true;
                    h.since = now;
                    self.throws += 1;
                    let r = self.touch(NOBODY, me, self.stamp(), false);
                    t.queue_reliable(TOUCH_XFER_RELIABLE, &r);
                }
            } else {
                for k in 0..3 {
                    h.pos[k] += h.vel[k] * FRAME_S;
                }
                // The back wall past the goal: one bounce.
                if h.pos[2].abs() > 40.0 && !h.bounced {
                    h.vel[2] = -0.7 * h.vel[2];
                    h.bounced = true;
                }
            }
            let mut d = [0u8; 64];
            d[0..2].copy_from_slice(&slot.to_le_bytes());
            d[2..4].copy_from_slice(&self.generation.to_le_bytes());
            d[4..8].copy_from_slice(&crate::engine::msg::DISC_OBJECT_ID.to_le_bytes());
            d[8..12].copy_from_slice(&self.stamp().to_le_bytes());
            let held = if h.thrown { 0u32 } else { 2 };
            d[24..28].copy_from_slice(&((held << 8) | (0x20 | u32::from(self.resets & 0xf))).to_le_bytes());
            crate::engine::msg::write_disc_transform(&mut d, (h.pos[0] * 1000.0) as i32, (h.pos[1] * 1000.0) as i32, (h.pos[2] * 1000.0) as i32);
            t.queue_mailbox(PHYSICS, 0x10 + u64::from(slot), &d);
            // A thrown disc nobody took is left to the server after a while.
            if !(h.thrown && h.since.elapsed() > Duration::from_secs(5)) {
                self.hold = Some(h);
            }
            return;
        }
        if self.asked_at.is_some_and(|at| at.elapsed() < Duration::from_millis(500)) {
            return;
        }
        // The server's disc in play: joust for it.
        if self.free_at.is_some_and(|at| at.elapsed() < Duration::from_millis(300)) {
            if now >= self.next_joust {
                self.next_joust = now + Duration::from_millis(300 + (900.0 * rnd()) as u64);
                let stamp = self.stamp();
                self.ask(t, me, NOBODY, stamp);
            }
            return;
        }
        let Some(s) = &self.seen else { return };
        if s.at.elapsed() > Duration::from_millis(300) || usize::from(s.owner) >= crate::engine::session::MAX_SLOTS {
            return;
        }
        let (owner, stamp) = (u32::from(s.owner), s.stamp);
        let speed = (s.vel[0] * s.vel[0] + s.vel[1] * s.vel[1] + s.vel[2] * s.vel[2]).sqrt();
        // A shot coming at the goal this team defends (at -attack * 36 m).
        let at_my_goal = !s.held && s.vel[2] * a < -5.0 && s.pos[2] * -a > 26.0;
        // Per frame and player: about a third of the shots on goal saved.
        let chance = if at_my_goal {
            0.0025
        } else if !s.held && speed < 10.0 {
            0.02
        } else if s.held {
            0.0015
        } else {
            0.0
        };
        if rnd() < chance {
            self.ask(t, me, owner, stamp);
        }
    }

    fn ask(&mut self, t: &mut crate::engine::transport::Transport, me: u32, believed: u32, stamp: u32) {
        let r = self.touch(me, believed, stamp, true);
        t.queue_reliable(crate::engine::msg::TOUCH_XFER_RELIABLE, &r);
        self.asked += 1;
        self.asked_at = Some(Instant::now());
    }
}
