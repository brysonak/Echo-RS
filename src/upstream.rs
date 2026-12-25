//! Bridges for embedded game servers that serve an external backend instead
//! of this process's own matchmaker.
//!
//! Each embedded game server connects its fleet client to
//! `ws://127.0.0.1:<port>/upstream/<idx>`; this module opens the matching
//! upstream connection and relays:
//!
//! * **nakama**: nakama's fleet speaks the same protobuf `Envelope` protocol
//!   (bare, or wrapped in an SNS frame, [`PROTOBUF_FRAME`], in legacy
//!   mode). Frames are relayed as-is; only the registration's internal IP is
//!   rewritten from loopback to this host's LAN address.
//! * **EchoRelay**: ServerDB speaks the `ERGameServer*` SNS messages its
//!   `pnsradgameserver.dll` uses. Every message is translated both ways.
//!
//! Both bridges note when an instance is busy, so the pool can scale.

use std::net::{Ipv4Addr, SocketAddr};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use axum::extract::ws::{Message as AxMsg, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::response::{IntoResponse, Response};
use dashmap::DashMap;
use futures_util::{SinkExt, StreamExt};
use crate::wire::pb;
use crate::wire::pb::envelope::Message as Em;
use prost::Message as _;
use tokio_tungstenite::tungstenite::Message as TMsg;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::lobby::{VERSION_LOCK, env_msg};
use crate::services::App;
use crate::sns::{self, Reader, Writer, sym};

/// The SNS message symbol nakama wraps a protobuf `Envelope` in on its
/// legacy socket (and with its registration reply). The value is the wire
/// contract with nakama and must not change.
const PROTOBUF_FRAME: u64 = 0x9ee5_107d_9e29_fd63;
/// nakama's own ServerDB message for a loadout a player saved
/// (`ERGameServerSaveLoadoutRequest`). Not sent: nakama cannot decode it (see
/// [`nakama_save_loadout`]). Kept so frames carrying it are recognised.
#[cfg_attr(not(test), allow(dead_code))]
const NAKAMA_SAVE_LOADOUT: u64 = 0x7777_7777_7777_0B00;
/// atlas's `ERGameServerMuteEntrants`: null-terminated JSON
/// `{"entrant_ids":[..],"muted":bool}`. It goes to the engine as a text frame.
const NAKAMA_MUTE_ENTRANTS: u64 = 0x7777_7777_7777_0C00;
/// atlas's `ERGameServerResumeMatch`: null-terminated JSON
/// `{"lobby_id":..,"entrant_ids":[..]}`, sent before the registration by a
/// game server that still has a match from before it lost its connection.
const NAKAMA_RESUME_MATCH: u64 = 0x7777_7777_7777_0D00;
/// The answer to it: `{"ok":bool,"retry":bool,"reason":".."}`. Before that,
/// `{"ready":true}` answers `resume=1` in the address: this atlas knows
/// `NAKAMA_RESUME_MATCH`. (Not a header: proxies in front of atlas accept
/// the socket themselves and drop those.)
const NAKAMA_RESUME_RESULT: u64 = 0x7777_7777_7777_0E00;
/// A backend that has not said by then that it takes matches back can't.
const RESUME_READY_WAIT: Duration = if cfg!(test) { Duration::from_millis(500) } else { Duration::from_secs(10) };
/// `SNSUserServerProfileUpdateRequest`, sent to EchoRelay's login service.
const PROFILE_UPDATE_REQUEST: u64 = 0xd298_6849_b36b_9c72;
/// `SNSRemoteLogSetv3`: a game's JSON logs to the backend. Native's game
/// server sends one with a `GOAL` log at each arena goal, and Atlas adds those
/// up into the match's score (its sessions list and the website show it).
const REMOTE_LOG_SET: u64 = 0x244b_4768_5187_eae1;

/// Players' platform ids by entrant session, noted by the game servers in
/// this process (the backend messages carry only the session).
static ENTRANTS: LazyLock<DashMap<Uuid, [u64; 2]>> = LazyLock::new(DashMap::new);

pub fn note_entrant(entrant: Uuid, xpid: [u64; 2]) {
    if !entrant.is_nil() {
        ENTRANTS.insert(entrant, xpid);
    }
}

/// Cosmetic and loadout slot names by symbol: EchoRelay stores loadouts by
/// name, while the game sends symbols.
static COSMETIC_NAMES: LazyLock<HashMap<u64, &'static str>> = LazyLock::new(|| {
    const SLOTS: &[&str] = &[
        "unified", "banner", "booster", "bracer", "chassis", "decal", "decal_body", "decalback", "decalborder", "emissive", "emote",
        "secondemote", "goal_fx", "medal", "pattern", "pattern_body", "pip", "tag", "tint", "tint_alignment_a", "tint_alignment_b",
        "tint_body", "title",
    ];
    include_str!("engine/data/cosmetic_names.txt")
        .lines()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .chain(SLOTS.iter().copied())
        .map(|n| (sns::symbol(n), n))
        .collect()
});

/// The name of a cosmetic or loadout slot, by symbol.
pub fn cosmetic_name(symbol: u64) -> Option<&'static str> {
    COSMETIC_NAMES.get(&symbol).copied()
}

#[derive(Clone, Debug)]
pub enum Backend {
    /// This process's own services (instances register on `/fleet`).
    Builtin,
    Nakama { url: String },
    EchoRelay { url: String },
}

#[derive(Default)]
pub struct InstanceState {
    pub busy: AtomicBool,
    pub idle_since_ms: AtomicU64,
}

pub struct Upstreams {
    pub backend: Backend,
    pub lan_ip: Ipv4Addr,
    pub region: u64,
    /// EchoRelay's login service, where loadout changes are saved.
    pub login_url: Option<String>,
    /// Instance index → occupancy.
    pub instances: DashMap<u32, Arc<InstanceState>>,
    /// The registration request's padding after the port: nakama reads 10
    /// bytes, EchoRelay 2. Nakama's layout goes first; a backend that ends the
    /// registration without ever sounding like nakama gets EchoRelay's next.
    wide_registration: AtomicBool,
    registration_confirmed: AtomicBool,
    /// The ServerDB socket has answered with protobuf frames: it is nakama
    /// (Atlas), which also takes the protobuf registration there.
    backend_nakama: AtomicBool,
    /// Registrations that ended unanswered and switched the layout.
    layout_flips: std::sync::atomic::AtomicU32,
    /// The last failure only switched the layout for the first time: the
    /// next try may follow at once.
    layout_quick: AtomicBool,
    /// Paces registrations with the backend.
    pub gate: Gate,
    start: Instant,
    /// Where players reach each game server (`host:port` by instance index)
    /// when that isn't this machine's own address and UDP port: a tunnel
    /// such as playit.gg. Announced with nakama's `serveraddr=`.
    public_addrs: Vec<String>,
    /// A region other than `default`: sent as EchoVRCE's `regions=` URL
    /// parameter (with `default`, to stay in the public pool, unless
    /// allocate-only), not as the registration's region symbol, which
    /// EchoVRCE no longer reads ("The 'serverregion' command line argument
    /// is deprecated").
    regions: Option<String>,
    /// EchoVRCE's `guilds=`: the Discord guilds to host for (none: every
    /// guild where the account has the server host role).
    guilds: Option<String>,
}

/// The region sent when allocate-only and no other region is given:
/// EchoVRCE puts a server that names no region in `default`.
const ALLOCATE_ONLY_REGION: &str = "private";

/// Pure: the `regions=` value for `region`, or none for the default one.
/// One region or several, comma-separated; `default` (the public pool)
/// first, once, unless `allocate_only` (then never, and `private` when
/// nothing else is left).
fn regions_param(region: &str, allocate_only: bool) -> Option<String> {
    let enc = |r: &str| -> String { r.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect() };
    let mut list = if allocate_only { Vec::new() } else { vec!["default".to_string()] };
    for r in region.split(',').map(str::trim).filter(|r| !r.is_empty()) {
        let e = enc(r);
        if (allocate_only && e.eq_ignore_ascii_case("default")) || list.iter().any(|x| x.eq_ignore_ascii_case(&e)) {
            continue;
        }
        list.push(e);
    }
    if allocate_only {
        if list.is_empty() {
            list.push(ALLOCATE_ONLY_REGION.into());
        }
        return Some(list.join(","));
    }
    (list.len() > 1).then(|| list.join(","))
}

/// Pure: the `guilds=` value: Discord guild IDs (digits), deduplicated.
fn guilds_param(guilds: &[String]) -> Option<String> {
    let mut list: Vec<&str> = Vec::new();
    for g in guilds.iter().flat_map(|g| g.split(',')).map(str::trim) {
        if !g.is_empty() && g.bytes().all(|b| b.is_ascii_digit()) && !list.contains(&g) {
            list.push(g);
        }
    }
    (!list.is_empty()).then(|| list.join(","))
}

impl Upstreams {
    pub fn new(backend: Backend, lan_ip: Ipv4Addr, region: &str, login_url: Option<String>, public_addrs: Vec<String>) -> Arc<Self> {
        Self::hosting(backend, lan_ip, region, &[], false, login_url, public_addrs)
    }
    /// With EchoVRCE's hosting choices: the guilds to host for and whether to
    /// stay out of public matchmaking.
    pub fn hosting(backend: Backend, lan_ip: Ipv4Addr, region: &str, guilds: &[String], allocate_only: bool, login_url: Option<String>, public_addrs: Vec<String>) -> Arc<Self> {
        let login_url = login_url.filter(|u| !u.trim().is_empty()).or_else(|| match &backend {
            Backend::EchoRelay { url } | Backend::Nakama { url } if is_serverdb(url) => Some(login_from_serverdb(url)),
            _ => None,
        });
        let regions = regions_param(region, allocate_only);
        let guilds = guilds_param(guilds);
        let region = if regions.is_some() { sns::symbol("default") } else { sns::symbol(region) };
        Arc::new(Self { backend, lan_ip, region, regions, login_url, instances: DashMap::new(), wide_registration: AtomicBool::new(true), registration_confirmed: AtomicBool::new(false), backend_nakama: AtomicBool::new(false), layout_flips: Default::default(), layout_quick: AtomicBool::new(false), gate: Gate::new(), start: Instant::now(), public_addrs, guilds })
    }
    /// The backend URL for one instance's socket: with its public address
    /// (`serveraddr=`) when it has one. A host name is looked up here, at
    /// each (re)registration, and sent as its IPv4 address: nakama would take
    /// the name's first address, which may be IPv6, and Echo reaches only
    /// IPv4.
    async fn instance_url(&self, idx: u32, url: &str) -> String {
        let mut url = with_features(url);
        if let Some(r) = &self.regions
            && !url.contains("regions=")
        {
            url = format!("{url}&regions={r}");
        }
        if let Some(g) = &self.guilds
            && !url.contains("guilds=")
        {
            url = format!("{url}&guilds={g}");
        }
        let Some(addr) = self.public_addrs.get(idx as usize).filter(|_| !url.contains("serveraddr=")) else { return url };
        let addr = match tokio::net::lookup_host(addr.as_str()).await {
            Ok(mut found) => match found.find(SocketAddr::is_ipv4) {
                Some(v4) => v4.to_string(),
                None => {
                    warn!(instance = idx, %addr, "the public address has no IPv4 address: players can't reach it");
                    addr.clone()
                }
            },
            Err(e) => {
                warn!(instance = idx, %addr, error = %e, "looking up the public address failed; sending the name as it is");
                addr.clone()
            }
        };
        format!("{url}&serveraddr={addr}")
    }
    fn state(&self, idx: u32) -> Arc<InstanceState> {
        self.instances.entry(idx).or_default().clone()
    }
    fn set_busy(&self, idx: u32, busy: bool) {
        let st = self.state(idx);
        st.busy.store(busy, Ordering::Relaxed);
        if !busy {
            st.idle_since_ms.store(self.start.elapsed().as_millis() as u64, Ordering::Relaxed);
        }
    }
    /// Instances idle for at least `min_idle`.
    pub fn idle_instances(&self, min_idle: Duration) -> Vec<u32> {
        let now = self.start.elapsed().as_millis() as u64;
        self.instances
            .iter()
            .filter(|e| !self.in_use(e) && now.saturating_sub(e.idle_since_ms.load(Ordering::Relaxed)) >= min_idle.as_millis() as u64)
            .map(|e| *e.key())
            .collect()
    }
    pub fn busy_ids(&self) -> Vec<u32> {
        self.instances.iter().filter(|e| self.in_use(e)).map(|e| *e.key()).collect()
    }
    /// Busy, or with a session the backend does not know of just now.
    fn in_use(&self, e: &dashmap::mapref::multiple::RefMulti<'_, u32, Arc<InstanceState>>) -> bool {
        e.busy.load(Ordering::Relaxed) || crate::engine::hosting(*e.key())
    }
    pub fn busy_count(&self) -> usize {
        self.instances.iter().filter(|e| self.in_use(e)).count()
    }
}

pub async fn upstream_ws(State(app): State<App>, ConnectInfo(addr): ConnectInfo<SocketAddr>, Path(idx): Path<u32>, Query(q): Query<HashMap<String, String>>, ws: WebSocketUpgrade) -> Response {
    if !addr.ip().to_canonical().is_loopback() {
        return (axum::http::StatusCode::FORBIDDEN, "local game servers only").into_response();
    }
    let up = app.upstreams.clone();
    // The game server still has a match (engine/link.rs).
    let resume = q.contains_key("resume");
    ws.on_upgrade(move |mut s| async move {
        up.set_busy(idx, false);
        if matches!(up.backend, Backend::Builtin) {
            return;
        }
        if !up.gate.enter(idx).await {
            // Refused: the game server stays parked on this socket instead
            // of reconnecting (and registering) over and over.
            while let Some(Ok(_)) = s.recv().await {}
            return;
        }
        let r = match up.backend.clone() {
            Backend::Nakama { url } => bridge_nakama(&up, idx, s, &url, resume).await,
            Backend::EchoRelay { url } => bridge_echorelay(&up, idx, s, &url, resume).await,
            Backend::Builtin => Ok(()),
        };
        up.set_busy(idx, false);
        up.gate.leave(idx, r.is_err(), up.layout_quick.swap(false, Ordering::Relaxed));
        if let Err(e) = r {
            warn!(instance = idx, error = %e, "upstream bridge closed");
        }
    })
    .into_response()
}

// ─── nakama ─────────────────────────────────────────────────────────────────

/// Decode an envelope from either framing.
fn decode_any(data: &[u8]) -> Option<(pb::Envelope, bool)> {
    if data.starts_with(&sns::MARKER) {
        let msgs = sns::split(data).ok()?;
        msgs.into_iter().find(|(s, _)| *s == PROTOBUF_FRAME).and_then(|(_, p)| pb::Envelope::decode(p).ok()).map(|e| (e, true))
    } else {
        pb::Envelope::decode(data).ok().map(|e| (e, false))
    }
}

fn encode_as(env: &pb::Envelope, legacy: bool) -> Vec<u8> {
    let b = env.encode_to_vec();
    if legacy {
        let mut out = Vec::with_capacity(b.len() + 24);
        sns::frame(&mut out, PROTOBUF_FRAME, &b);
        out
    } else {
        b
    }
}

fn observe(up: &Upstreams, idx: u32, env: &pb::Envelope) {
    match &env.message {
        Some(Em::LobbySessionCreate(_)) => up.set_busy(idx, true),
        Some(Em::LobbySessionEvent(e)) if e.code == pb::lobby_session_event_message::Code::Ended as i32 => up.set_busy(idx, false),
        _ => {}
    }
}

/// A nakama `serverdb_host` (`…/serverdb?…`) speaks EchoRelay's ServerDB
/// protocol, the one the game's own server DLL uses, not the protobuf fleet.
fn is_serverdb(url: &str) -> bool {
    url.split('?').next().is_some_and(|p| p.trim_end_matches('/').ends_with("/serverdb"))
}

/// Why a remote socket ended, for the log.
fn ended(m: Option<Result<TMsg, tokio_tungstenite::tungstenite::Error>>) -> String {
    match m {
        None => "connection closed".into(),
        Some(Err(e)) => e.to_string(),
        Some(Ok(TMsg::Close(Some(f)))) => format!("closed by server: {} {}", u16::from(f.code), f.reason),
        Some(Ok(TMsg::Close(None))) => "closed by server".into(),
        Some(Ok(_)) => "ended".into(),
    }
}

/// The bridge's word to its game server that the backend takes a match back,
/// or does not.
fn resume_word(word: &str) -> AxMsg {
    AxMsg::Text(serde_json::json!({ "resume": word }).to_string())
}

#[derive(serde::Deserialize)]
struct ResumeResult {
    #[serde(default)]
    ready: bool,
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    retry: bool,
    #[serde(default)]
    reason: String,
}

/// The backend's next word about the running match.
async fn resume_result<S>(remote: &mut S) -> Result<ResumeResult>
where
    S: futures_util::Sink<TMsg, Error = tokio_tungstenite::tungstenite::Error> + futures_util::Stream<Item = Result<TMsg, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    loop {
        match remote.next().await {
            Some(Ok(TMsg::Binary(d))) => {
                for (symbol, p) in sns::split(&d)? {
                    if symbol == NAKAMA_RESUME_RESULT {
                        return serde_json::from_slice(p.strip_suffix(&[0]).unwrap_or(p)).context("the answer about the match");
                    }
                }
            }
            Some(Ok(TMsg::Ping(p))) => remote.send(TMsg::Pong(p)).await?,
            Some(Ok(m)) if !matches!(m, TMsg::Close(_)) => {}
            other => bail!("{}", ended(other)),
        }
    }
}

/// Offers the game server's running match to the backend. `Some(true)`: it
/// takes it, and the registration (next on `local`) brings it back.
/// `Some(false)`: the match ended meanwhile, a plain registration follows.
/// `None`: the backend can't, and the game server knows. An error: not now.
async fn offer_match<S>(idx: u32, local: &mut WebSocket, remote: &mut S) -> Result<Option<bool>>
where
    S: futures_util::Sink<TMsg, Error = tokio_tungstenite::tungstenite::Error> + futures_util::Stream<Item = Result<TMsg, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let supported = match tokio::time::timeout(RESUME_READY_WAIT, resume_result(remote)).await {
        Ok(r) => r?.ready,
        Err(_) => false,
    };
    if !supported {
        info!(instance = idx, "this backend cannot take a running match back");
        let _ = local.send(resume_word("no")).await;
        return Ok(None);
    }
    local.send(resume_word("send")).await?;
    let offer = loop {
        match tokio::time::timeout(REG_RETRY, local.recv()).await.context("the game server did not say what it is playing")? {
            Some(Ok(AxMsg::Text(t))) => break serde_json::from_str::<serde_json::Value>(&t)?["resume"].take(),
            Some(Ok(AxMsg::Ping(_) | AxMsg::Pong(_))) => {}
            _ => return Ok(None),
        }
    };
    if offer.is_null() {
        return Ok(Some(false));
    }
    let mut json = offer.to_string().into_bytes();
    json.push(0);
    let mut out = Vec::new();
    sns::frame(&mut out, NAKAMA_RESUME_MATCH, &json);
    remote.send(TMsg::Binary(out)).await?;
    let r = tokio::time::timeout(REG_RETRY, resume_result(remote)).await.context("no answer about the running match")??;
    if r.ok {
        return Ok(Some(true));
    }
    if r.retry {
        bail!("the backend cannot take the match back yet: {}", r.reason);
    }
    warn!(instance = idx, reason = %r.reason, "the backend does not take the match back");
    let _ = local.send(resume_word("no")).await;
    Ok(None)
}

async fn bridge_nakama(up: &Upstreams, idx: u32, mut local: WebSocket, url: &str, resume: bool) -> Result<()> {
    if is_serverdb(url) {
        return bridge_echorelay(up, idx, local, url, resume).await;
    }
    let mut url = up.instance_url(idx, url).await;
    if resume {
        url.push_str("&resume=1");
    }
    let (mut remote, _) = tokio::time::timeout(REG_RETRY, tokio_tungstenite::connect_async(url.as_str())).await.context("nakama did not answer the connection")?.context("connecting to nakama")?;
    debug!(instance = idx, "bridged to nakama");
    let mut resuming = false;
    if resume {
        match offer_match(idx, &mut local, &mut remote).await? {
            Some(r) => resuming = r,
            None => return Ok(()),
        }
    }
    let (mut rtx, mut rrx) = remote.split();
    let (mut ltx, mut lrx) = local.split();
    let mut registered = false;
    let unanswered = tokio::time::sleep(REG_RETRY);
    tokio::pin!(unanswered);
    loop {
        tokio::select! {
            _ = &mut unanswered, if !registered => bail!("no answer to the registration in {} s", REG_RETRY.as_secs()),
            m = lrx.next() => {
                let Some(Ok(m)) = m else { break };
                let AxMsg::Binary(mut data) = m else { if matches!(m, AxMsg::Close(_)) { break } continue };
                if let Some((mut env, legacy)) = decode_any(&data) {
                    // nakama ignores this one as protobuf: it reads native's
                    // SNSUserServerProfileUpdateRequest into its statistics.
                    if let Some(Em::UserServerProfileUpdateRequest(m)) = &env.message {
                        if let Some(frame) = profile_update_frame(m) {
                            info!(instance = idx, player = ?m.user_id.as_ref().map(|u| &u.id), "sending match stats to nakama");
                            rtx.send(TMsg::Binary(frame.into())).await?;
                        }
                        continue;
                    }
                    if let Some(Em::RemoteLogSetV3(m)) = &env.message {
                        rtx.send(TMsg::Binary(remote_log_frame(m).into())).await?;
                        continue;
                    }
                    if let Some(Em::GameServerRegistration(reg)) = &mut env.message {
                        if reg.internal_ip_address.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback()) {
                            reg.internal_ip_address = up.lan_ip.to_string();
                            data = encode_as(&env, legacy);
                        }
                    }
                    observe(up, idx, &env);
                }
                rtx.send(TMsg::Binary(data)).await?;
            }
            m = rrx.next() => {
                let m = match m { Some(Ok(m)) if !matches!(m, TMsg::Close(_)) => m, other => bail!("{}", ended(other)) };
                match m {
                    TMsg::Binary(data) => {
                        let mutes = mute_texts(&data);
                        if !mutes.is_empty() {
                            for t in mutes {
                                ltx.send(AxMsg::Text(t)).await?;
                            }
                            continue;
                        }
                        if let Some((env, _)) = decode_any(&data) {
                            observe(up, idx, &env);
                            match &env.message {
                                Some(Em::GameServerRegistrationSuccess(_)) => {
                                    registered = true;
                                    up.gate.registered(idx);
                                }
                                Some(Em::Error(e)) if !registered => {
                                    if resuming {
                                        ltx.send(resume_word("no")).await?;
                                    } else {
                                        up.gate.refuse(idx, &e.message);
                                    }
                                    bail!("nakama refused the registration: {}", e.message);
                                }
                                _ => {}
                            }
                        }
                        ltx.send(AxMsg::Binary(data)).await?;
                    }
                    TMsg::Ping(p) => rtx.send(TMsg::Pong(p)).await?,
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

/// The features this game server has, on nakama's URL (`features=`, which the
/// fleet protobuf here has no field for). `save_loadout`: every loadout change
/// goes to nakama as a GameServerSaveLoadout, so it leaves the client's own
/// item_equipped log alone (which knows only the item, not its slot).
/// `server_mute`: it mutes a player's voice when told to
/// (`NAKAMA_MUTE_ENTRANTS`).
/// `resume_match`: its match goes on when the connection is lost, and it
/// comes back with it (`NAKAMA_RESUME_MATCH`).
const FEATURES: &str = "save_loadout,server_mute,resume_match";

/// The JSON of a server mute message, for the engine; None when unreadable.
fn mute_text(payload: &[u8]) -> Option<String> {
    let json = payload.strip_suffix(&[0]).unwrap_or(payload);
    let text = std::str::from_utf8(json).ok()?;
    serde_json::from_str::<crate::engine::MuteEntrants>(text).ok()?;
    Some(text.to_string())
}

/// The server mutes in a frame from nakama, if it is a legacy one holding any.
fn mute_texts(data: &[u8]) -> Vec<String> {
    let Ok(msgs) = sns::split(data) else { return Vec::new() };
    msgs.into_iter().filter(|(s, _)| *s == NAKAMA_MUTE_ENTRANTS).filter_map(|(_, p)| mute_text(p)).collect()
}

fn with_features(url: &str) -> String {
    if url.contains("features=") {
        return url.to_string();
    }
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}features={FEATURES}")
}

// ─── EchoRelay ServerDB ─────────────────────────────────────────────────────

fn er_message(symbol: u64, w: Writer) -> Vec<u8> {
    let mut out = Vec::new();
    w.finish(symbol, &mut out);
    out
}

fn one_byte(symbol: u64) -> Vec<u8> {
    let mut w = Writer::new();
    w.u8(0);
    er_message(symbol, w)
}

/// Whether a registration has something the legacy message cannot carry.
fn needs_protobuf(reg: &pb::GameServerRegistrationMessage) -> bool {
    !reg.version.is_empty() || !reg.installed_levels.is_empty()
}

/// The registration as nakama's protobuf frame, for a ServerDB socket known to
/// be nakama. The legacy registration has no field for the server's version,
/// which nakama puts in the match label (`broadcaster.native_version`), nor for
/// the levels it hosts, without which nakama would offer it matches on maps it
/// refuses. The other fields are the ones nakama reads from the legacy
/// registration, so it registers the server the same way. `login_session_id`
/// stays empty: with one, nakama takes the server for a nEVR one and holds the
/// version to nEVR's minimum.
fn nakama_registration(up: &Upstreams, reg: &pb::GameServerRegistrationMessage, internal: Ipv4Addr) -> Option<Vec<u8>> {
    if !needs_protobuf(reg) || !up.backend_nakama.load(Ordering::Relaxed) {
        return None;
    }
    let env = env_msg(Em::GameServerRegistration(pb::GameServerRegistrationMessage {
        server_id: reg.server_id,
        internal_ip_address: internal.to_string(),
        port: reg.port,
        region: up.region,
        version_lock: VERSION_LOCK,
        version: reg.version.clone(),
        installed_levels: reg.installed_levels.clone(),
        ..Default::default()
    }));
    let mut out = Vec::new();
    sns::frame(&mut out, PROTOBUF_FRAME, &env.encode_to_vec());
    Some(out)
}

/// Our game server's envelope → EchoRelay. `None` means the envelope has no ServerDB equivalent.
fn to_echorelay(up: &Upstreams, idx: u32, env: &pb::Envelope) -> Option<Vec<u8>> {
    Some(match env.message.as_ref()? {
        Em::GameServerRegistration(reg) => {
            let internal = reg.internal_ip_address.parse::<Ipv4Addr>().ok().filter(|ip| !ip.is_loopback()).unwrap_or(up.lan_ip);
            if let Some(out) = nakama_registration(up, reg, internal) {
                return Some(out);
            }
            let mut w = Writer::new();
            let pad = if up.wide_registration.load(Ordering::Relaxed) { 10 } else { 2 };
            w.u64(reg.server_id).ipv4(internal).u16(reg.port as u16).zeros(pad).u64(up.region).u64(VERSION_LOCK);
            er_message(sym::ER_REGISTRATION_REQUEST, w)
        }
        Em::LobbySessionEvent(e) => match pb::lobby_session_event_message::Code::try_from(e.code) {
            Ok(pb::lobby_session_event_message::Code::Started) => one_byte(sym::ER_SESSION_STARTED),
            Ok(pb::lobby_session_event_message::Code::Ended) => {
                up.set_busy(idx, false);
                one_byte(sym::ER_END_SESSION)
            }
            Ok(pb::lobby_session_event_message::Code::Locked) => one_byte(sym::ER_PLAYERS_LOCKED),
            Ok(pb::lobby_session_event_message::Code::Unlocked) => one_byte(sym::ER_PLAYERS_UNLOCKED),
            _ => return None,
        },
        Em::LobbyEntrantConnected(m) => {
            let mut w = Writer::new();
            for id in &m.entrant_ids {
                w.guid(id.parse().ok()?);
            }
            er_message(sym::ER_ACCEPT_PLAYERS, w)
        }
        Em::LobbyEntrantRemoved(m) => {
            let mut w = Writer::new();
            w.guid(m.entrant_id.parse().ok()?);
            er_message(sym::ER_REMOVE_PLAYER, w)
        }
        _ => return None,
    })
}

/// EchoRelay → an envelope for our game server.
fn from_echorelay(up: &Upstreams, idx: u32, symbol: u64, p: &[u8]) -> Result<Option<pb::Envelope>> {
    let mut r = Reader::new(p);
    Ok(Some(match symbol {
        sym::ER_REGISTRATION_SUCCESS => {
            let server_id = r.u64()?;
            let ip = r.ipv4()?;
            debug!(instance = idx, server_id, external_ip = %ip, "registered with ServerDB");
            env_msg(Em::GameServerRegistrationSuccess(pb::GameServerRegistrationSuccessMessage { server_id, external_ip_address: ip.to_string() }))
        }
        sym::ER_REGISTRATION_FAILURE => {
            let code = r.u8().unwrap_or(0);
            bail!("EchoRelay refused registration (code {code}: 0 bad request, 1 kicked/banned, 2 connection test failed, 3 database error, 4 api key/restricted)");
        }
        sym::ER_START_SESSION => {
            let session = r.guid()?;
            let channel = r.guid()?;
            let limit = r.u8()?;
            let _entrant_descriptors = r.u8()?;
            let lobby_type = r.u8()?;
            r.skip(1)?;
            let settings = r.json_nt()?;
            up.set_busy(idx, true);
            info!(instance = idx, lobby = %session, "EchoRelay started a session");
            env_msg(Em::LobbySessionCreate(pb::LobbySessionCreateMessage {
                lobby_session_id: session.to_string(),
                lobby_type: i32::from(lobby_type),
                group_id: channel.to_string(),
                max_entrants: i32::from(limit),
                settings_json: settings.to_string(),
                features: Vec::new(),
                time_step_usecs: 0,
            }))
        }
        sym::SESSION_SUCCESS_V5 => {
            let s = sns::decode_session_success_v5(p)?;
            env_msg(Em::LobbySessionSuccessV5(s.to_proto()))
        }
        sym::ER_PLAYERS_ACCEPTED => {
            r.skip(1)?;
            let mut ids = Vec::new();
            while r.remaining() >= 16 {
                ids.push(r.guid()?.to_string());
            }
            info!(instance = idx, players = ids.len(), "EchoRelay accepted players");
            env_msg(Em::LobbyEntrantsAccept(pb::LobbyEntrantsAcceptMessage { entrant_ids: ids }))
        }
        sym::ER_PLAYERS_REJECTED => {
            let code = r.u8()?;
            let mut ids = Vec::new();
            while r.remaining() >= 16 {
                ids.push(r.guid()?.to_string());
            }
            warn!(instance = idx, players = ids.len(), code, "EchoRelay rejected players");
            env_msg(Em::LobbyEntrantReject(pb::LobbyEntrantsRejectMessage { entrant_ids: ids, code: i32::from(code) }))
        }
        sym::SESSION_SUCCESS_V4 | sym::UNREQUIRE => return Ok(None),
        other => {
            debug!(instance = idx, symbol = format_args!("{other:#018x}"), "unhandled ServerDB message");
            return Ok(None);
        }
    }))
}

/// The ServerDB socket: signed in by the URL's own credentials, or (an
/// account file) with the account's session as `Authorization: Bearer`.
async fn dial_serverdb(url: &str) -> Result<tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut req = url.into_client_request().context("the ServerDB address")?;
    if crate::account::in_use() {
        let token = crate::account::bearer().await.context("signing in to EchoVRCE")?;
        let v = format!("Bearer {token}").parse().context("the session")?;
        req.headers_mut().insert(tokio_tungstenite::tungstenite::http::header::AUTHORIZATION, v);
    }
    match tokio_tungstenite::connect_async(req).await {
        Ok((ws, _)) => Ok(ws),
        Err(tokio_tungstenite::tungstenite::Error::Http(r)) if r.status().as_u16() == 401 && crate::account::in_use() => {
            bail!("EchoVRCE refused the account's session (401): sign in with Discord again")
        }
        Err(e) => Err(e).context("connecting to ServerDB"),
    }
}

async fn bridge_echorelay(up: &Upstreams, idx: u32, mut local: WebSocket, url: &str, resume: bool) -> Result<()> {
    // (nakama behind a /serverdb path reads the features too; EchoRelay
    // ignores query keys it does not know.)
    let mut url = up.instance_url(idx, url).await;
    if resume {
        url.push_str("&resume=1");
    }
    let mut remote = tokio::time::timeout(REG_RETRY, dial_serverdb(&url)).await.context("the ServerDB did not answer the connection")??;
    debug!(instance = idx, "connected to EchoRelay ServerDB");
    let mut resuming = false;
    if resume {
        match offer_match(idx, &mut local, &mut remote).await? {
            Some(r) => resuming = r,
            None => return Ok(()),
        }
        if resuming {
            // Only nakama takes a match back.
            up.backend_nakama.store(true, Ordering::Relaxed);
            up.wide_registration.store(true, Ordering::Relaxed);
            up.registration_confirmed.store(true, Ordering::Relaxed);
        }
    }
    let mut nakama = false;
    let mut registering = false;
    let mut registered = false;
    // This registration went out without the server's version and map list.
    let mut details_unsent = false;
    let unanswered = tokio::time::sleep(REG_RETRY);
    tokio::pin!(unanswered);
    let (mut rtx, mut rrx) = remote.split();
    let (mut ltx, mut lrx) = local.split();
    loop {
        tokio::select! {
            _ = &mut unanswered, if !registered => {
                retry_layout(up, idx, registering, nakama);
                bail!("no answer to the registration in {} s", REG_RETRY.as_secs())
            }
            m = lrx.next() => {
                let Some(Ok(m)) = m else { break };
                let AxMsg::Binary(data) = m else { if matches!(m, AxMsg::Close(_)) { break } continue };
                let Ok(env) = pb::Envelope::decode(data.as_slice()) else { continue };
                if let Some(Em::RemoteLogSetV3(m)) = &env.message {
                    // Atlas reads them on this socket; EchoRelay has no use for them.
                    if nakama {
                        rtx.send(TMsg::Binary(remote_log_frame(m).into())).await?;
                    }
                    continue;
                }
                if let Some(Em::UserServerProfileUpdateRequest(m)) = &env.message {
                    // A combat match's stats and XP for a player: native's
                    // SNSUserServerProfileUpdateRequest. nakama takes it on this
                    // (authenticated) socket and adds it to its statistics;
                    // EchoRelay on its login service.
                    if let Some(frame) = profile_update_frame(m) {
                        if nakama {
                            info!(instance = idx, player = ?m.user_id.as_ref().map(|u| &u.id), "sending match stats to nakama");
                            rtx.send(TMsg::Binary(frame.into())).await?;
                        } else if let Some(login) = up.login_url.clone() {
                            tokio::spawn(async move { echorelay_profile_update(&login, frame).await });
                        } else {
                            warn!(instance = idx, "match stats but no login service to keep them");
                        }
                    }
                    continue;
                }
                if let Some(Em::GameServerSaveLoadout(save)) = &env.message {
                    if nakama {
                        if let Some(out) = nakama_save_loadout(save) {
                            rtx.send(TMsg::Binary(out.into())).await?;
                        }
                    } else if let Some(login) = up.login_url.clone() {
                        let save = save.clone();
                        tokio::spawn(async move { echorelay_save_loadout(&login, &save).await });
                    } else {
                        warn!(instance = idx, "loadout changed but there is no login service to save it to");
                    }
                    continue;
                }
                if let Some(Em::GameServerRegistration(reg)) = &env.message {
                    registering = true;
                    // Before the backend has shown it is nakama, the version and
                    // map list cannot go with the registration (see
                    // `nakama_registration`).
                    details_unsent = needs_protobuf(reg) && !up.backend_nakama.load(Ordering::Relaxed);
                }
                if let Some(out) = to_echorelay(up, idx, &env) {
                    rtx.send(TMsg::Binary(out)).await?;
                }
            }
            m = rrx.next() => {
                let m = match m {
                    Some(Ok(m)) if !matches!(m, TMsg::Close(_)) => m,
                    other => {
                        retry_layout(up, idx, registering, nakama);
                        bail!("{}", ended(other))
                    }
                };
                match m {
                    TMsg::Binary(data) => {
                        for (symbol, payload) in sns::split(&data)? {
                            if symbol == NAKAMA_MUTE_ENTRANTS {
                                match mute_text(payload) {
                                    Some(t) => ltx.send(AxMsg::Text(t)).await?,
                                    None => warn!(instance = idx, "unreadable server mute from nakama"),
                                }
                                continue;
                            }
                            // Only nakama sends protobuf frames on this socket
                            // (with its registration reply).
                            if symbol == PROTOBUF_FRAME {
                                if !nakama {
                                    info!(instance = idx, "backend is nakama");
                                }
                                nakama = true;
                                up.backend_nakama.store(true, Ordering::Relaxed);
                                up.wide_registration.store(true, Ordering::Relaxed);
                                up.registration_confirmed.store(true, Ordering::Relaxed);
                                // nakama explains a refusal here, not in the legacy failure message.
                                if let Ok(env) = pb::Envelope::decode(payload) {
                                    match env.message {
                                        Some(Em::Error(e)) if !registered => {
                                            if resuming {
                                                ltx.send(resume_word("no")).await?;
                                            } else {
                                                up.gate.refuse(idx, &e.message);
                                            }
                                            bail!("nakama refused the registration (code {}): {}", e.code, e.message);
                                        }
                                        Some(Em::Error(e)) => warn!(instance = idx, code = e.code, reason = %e.message, "nakama reported an error"),
                                        Some(Em::GameServerRegistrationSuccess(ok)) => {
                                            registered = true;
                                            up.gate.registered(idx);
                                            info!(instance = idx, server_id = ok.server_id, external_ip = %ok.external_ip_address, "registered with nakama");
                                            if details_unsent {
                                                // Now known to be nakama: register again, this
                                                // time with its version and the maps it hosts.
                                                info!(instance = idx, "registering again so nakama gets this server's version and map list");
                                                return Ok(());
                                            }
                                        }
                                        // nakama has no legacy message for the end of a session.
                                        Some(Em::LobbySessionEvent(e)) if e.code == pb::lobby_session_event_message::Code::Ended as i32 => {
                                            ltx.send(AxMsg::Binary(env_msg(Em::LobbySessionEvent(e)).encode_to_vec())).await?;
                                        }
                                        _ => {}
                                    }
                                }
                                continue;
                            }
                            if symbol == sym::ER_REGISTRATION_SUCCESS {
                                up.registration_confirmed.store(true, Ordering::Relaxed);
                                registered = true;
                                up.gate.registered(idx);
                                // nakama's own reply (protobuf) came first and was logged.
                                if !nakama {
                                    info!(instance = idx, "registered with EchoRelay");
                                }
                            }
                            match from_echorelay(up, idx, symbol, payload) {
                                Ok(Some(env)) => ltx.send(AxMsg::Binary(env.encode_to_vec())).await?,
                                Ok(None) => {}
                                Err(e) => {
                                    // A refusal of the very first layout tried may only
                                    // mean the other layout; any other refusal is final.
                                    let flipped = retry_layout(up, idx, registering, nakama);
                                    if resuming {
                                        ltx.send(resume_word("no")).await?;
                                    } else if symbol == sym::ER_REGISTRATION_FAILURE && flipped != Some(0) {
                                        up.gate.refuse(idx, &e.to_string());
                                    }
                                    error!(instance = idx, error = %e, "ServerDB");
                                    return Err(e);
                                }
                            }
                        }
                    }
                    TMsg::Ping(p) => rtx.send(TMsg::Pong(p)).await?,
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

/// A registration ended without success. Unless the backend has shown it is
/// nakama, or some registration already worked, try the other layout next.
///
/// Returns how many times the layout had been switched before, if it was
/// switched now. The first switch is tried at once; later ones wait their turn.
fn retry_layout(up: &Upstreams, idx: u32, registering: bool, nakama: bool) -> Option<u32> {
    if !registering || nakama || up.registration_confirmed.load(Ordering::Relaxed) {
        return None;
    }
    let wide = !up.wide_registration.load(Ordering::Relaxed);
    up.wide_registration.store(wide, Ordering::Relaxed);
    let before = up.layout_flips.fetch_add(1, Ordering::Relaxed);
    up.layout_quick.store(before == 0, Ordering::Relaxed);
    info!(instance = idx, layout = if wide { "nakama" } else { "EchoRelay" }, "registration was not accepted; trying the other registration layout");
    Some(before)
}

// ─── registration pacing ────────────────────────────────────────────────────

use tokio::time::Instant as TInstant;

/// A registration nobody answered is tried again after this long (doubling
/// up to `REG_RETRY_MAX` while it keeps failing).
const REG_RETRY: Duration = Duration::from_secs(10);
const REG_RETRY_MAX: Duration = Duration::from_secs(300);
/// The same while a match runs: its players should not wait long for the
/// backend to have it again.
const REG_RETRY_MAX_HOSTING: Duration = Duration::from_secs(20);
/// Once one game server has registered, this many register at a time.
const REG_CHUNK: usize = 5;

enum Probe {
    /// Nobody has registered yet (or the backend went away): one game
    /// server tries, the rest wait for it.
    Idle,
    Running(u32),
    Passed,
}

struct GateState {
    probe: Probe,
    /// The next lone try is not before this.
    probe_after: TInstant,
    /// The backend refused the first game server: nobody tries again.
    refused: bool,
    /// Game servers the backend refused after others were accepted.
    gave_up: std::collections::HashSet<u32>,
    fails: HashMap<u32, u32>,
    next_at: HashMap<u32, TInstant>,
    slots: HashMap<u32, tokio::sync::OwnedSemaphorePermit>,
    registered: std::collections::HashSet<u32>,
}

/// Who may talk to the backend, and when. With 128 game servers each one
/// used to reconnect and register again half a second after any failure:
/// a backend that refused them saw thousands of requests in minutes.
///
/// Now one game server registers first. Refused (an error from the backend):
/// nobody tries again until the server is restarted. No answer: the same one
/// tries again after 10 s, then 20 s, 40 s ... Only when one has registered do
/// the others go, five at a time; one refused then gives up on its own.
pub struct Gate {
    st: parking_lot::Mutex<GateState>,
    changed: tokio::sync::Notify,
    chunk: Arc<tokio::sync::Semaphore>,
}

impl Gate {
    fn new() -> Self {
        Self {
            st: parking_lot::Mutex::new(GateState {
                probe: Probe::Idle,
                probe_after: TInstant::now(),
                refused: false,
                gave_up: Default::default(),
                fails: HashMap::new(),
                next_at: HashMap::new(),
                slots: HashMap::new(),
                registered: Default::default(),
            }),
            changed: tokio::sync::Notify::new(),
            chunk: Arc::new(tokio::sync::Semaphore::new(REG_CHUNK)),
        }
    }

    /// Waits for this game server's turn. False: it is not to try at all.
    async fn enter(&self, idx: u32) -> bool {
        enum Step {
            Go,
            GiveUp,
            Until(TInstant),
            Wait,
            Slot,
        }
        loop {
            let step = {
                let mut s = self.st.lock();
                let now = TInstant::now();
                if s.refused || s.gave_up.contains(&idx) {
                    Step::GiveUp
                } else if let Some(t) = s.next_at.get(&idx).copied().filter(|t| *t > now) {
                    Step::Until(t)
                } else {
                    match s.probe {
                        Probe::Passed => Step::Slot,
                        Probe::Running(_) => Step::Wait,
                        Probe::Idle if s.probe_after > now => Step::Until(s.probe_after),
                        Probe::Idle => {
                            s.probe = Probe::Running(idx);
                            Step::Go
                        }
                    }
                }
            };
            match step {
                Step::Go => return true,
                Step::GiveUp => return false,
                Step::Until(t) => tokio::time::sleep(t.saturating_duration_since(TInstant::now())).await,
                Step::Wait => {
                    tokio::select! {
                        _ = self.changed.notified() => {}
                        _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                    }
                }
                Step::Slot => {
                    let Ok(permit) = self.chunk.clone().acquire_owned().await else { return false };
                    let mut s = self.st.lock();
                    if matches!(s.probe, Probe::Passed) && !s.refused {
                        s.slots.insert(idx, permit);
                        return true;
                    }
                }
            }
        }
    }

    /// The backend accepted this game server.
    fn registered(&self, idx: u32) {
        let mut s = self.st.lock();
        s.fails.remove(&idx);
        s.slots.remove(&idx);
        s.registered.insert(idx);
        if matches!(s.probe, Probe::Running(i) if i == idx) {
            s.probe = Probe::Passed;
        }
        drop(s);
        self.changed.notify_waiters();
    }

    /// The backend answered with an error: no more tries.
    fn refuse(&self, idx: u32, reason: &str) {
        let mut s = self.st.lock();
        if matches!(s.probe, Probe::Passed) {
            s.gave_up.insert(idx);
            error!(instance = idx, reason, "the backend refused this game server: it will not try again (restart the server to retry)");
        } else {
            s.refused = true;
            error!(instance = idx, reason, "the backend refused the first game server: none will try again (fix the setup, then restart the server)");
        }
        drop(s);
        self.changed.notify_waiters();
    }

    /// The bridge ended. `failed`: the backend side went away or never
    /// answered (not this process stopping its own game server). `quick`: try
    /// again at once (the other registration layout).
    fn leave(&self, idx: u32, failed: bool, quick: bool) {
        let mut s = self.st.lock();
        s.slots.remove(&idx);
        let was_registered = s.registered.remove(&idx);
        let was_probe = matches!(s.probe, Probe::Running(i) if i == idx);
        if was_probe {
            s.probe = Probe::Idle;
        }
        if failed && !s.refused && !s.gave_up.contains(&idx) {
            let n = if was_registered { 1 } else { s.fails.get(&idx).copied().unwrap_or(0) + 1 };
            s.fails.insert(idx, n);
            let wait = if quick { Duration::from_secs(1) } else { (REG_RETRY * 2u32.saturating_pow((n - 1).min(8))).min(if crate::engine::hosting_any() { REG_RETRY_MAX_HOSTING } else { REG_RETRY_MAX }) };
            let at = TInstant::now() + wait;
            s.next_at.insert(idx, at);
            // The backend is not answering: back to one game server trying.
            if was_probe || !was_registered {
                s.probe = Probe::Idle;
                s.probe_after = at;
            }
            info!(instance = idx, retry_in_secs = wait.as_secs(), "backend connection ended; this game server tries again later");
        }
        drop(s);
        self.changed.notify_waiters();
    }
}

#[cfg(test)]
#[path = "outage_tests.rs"]
mod outage_tests;

#[cfg(test)]
mod gate_tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn one_first_then_five_at_a_time_and_a_refusal_stops_everyone() {
        let g = Arc::new(Gate::new());
        assert!(g.enter(0).await);
        // The others wait for the first.
        let waiting: Vec<_> = (1..9u32).map(|i| { let g = g.clone(); tokio::spawn(async move { g.enter(i).await }) }).collect();
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(waiting.iter().all(|w| !w.is_finished()));
        g.registered(0);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(waiting.iter().filter(|w| w.is_finished()).count(), REG_CHUNK);
        // Each one registered lets the next in.
        for i in 1..9 {
            g.registered(i);
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(waiting.iter().all(|w| w.is_finished()));

        let g = Arc::new(Gate::new());
        assert!(g.enter(0).await);
        let other = { let g = g.clone(); tokio::spawn(async move { g.enter(1).await }) };
        g.refuse(0, "banned");
        g.leave(0, true, false);
        assert!(!other.await.expect("task"));
        assert!(!g.enter(0).await);
    }

    #[tokio::test(start_paused = true)]
    async fn no_answer_is_tried_again_after_ten_seconds_by_one_server() {
        let g = Arc::new(Gate::new());
        assert!(g.enter(0).await);
        let other = { let g = g.clone(); tokio::spawn(async move { g.enter(1).await }) };
        g.leave(0, true, false);
        tokio::time::sleep(Duration::from_secs(9)).await;
        assert!(!other.is_finished());
        // After 10 s exactly one goes; nobody else until it is answered.
        let again = { let g = g.clone(); tokio::spawn(async move { g.enter(0).await }) };
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(usize::from(other.is_finished()) + usize::from(again.is_finished()), 1);
    }
}


// ─── loadout saves ──────────────────────────────────────────────────────────

/// EchoRelay's login service next to its ServerDB: same host, `/login`.
fn login_from_serverdb(url: &str) -> String {
    let base = url.split('?').next().unwrap_or(url).trim_end_matches('/');
    format!("{}/login", base.strip_suffix("/serverdb").unwrap_or(base))
}

/// nakama: the save as its protobuf envelope, in a [`PROTOBUF_FRAME`].
///
/// Not as its `ERGameServerSaveLoadoutRequest` ([`NAKAMA_SAVE_LOADOUT`]):
/// nakama's packet decoder has no entry for that symbol (only its message
/// factory does), so it dropped every one as an "unknown symbol", and only the
/// client's slot-less `item_equipped` log reached the profile (through
/// v3.27.2-evr.347, 2026-11-26). The protobuf save has been handled since
/// evr.301, the release that added the legacy one, and needs no platform id.
fn nakama_save_loadout(m: &pb::GameServerSaveLoadoutMessage) -> Option<Vec<u8>> {
    let entrant: Uuid = m.entrant_id.parse().ok()?;
    let mut m = m.clone();
    // nakama refuses a save whose lobby is not the sender's match; with none
    // it checks only that the entrant is in that match.
    if m.lobby_session_id.parse::<Uuid>().map_or(true, |u| u.is_nil()) {
        m.lobby_session_id.clear();
    }
    info!(%entrant, items = m.loadout_instances.iter().map(|i| i.items.len()).sum::<usize>(), "saving loadout to nakama");
    let mut out = Vec::new();
    sns::frame(&mut out, PROTOBUF_FRAME, &env_msg(Em::GameServerSaveLoadout(m)).encode_to_vec());
    Some(out)
}

/// `SNSUserServerProfileUpdateRequest`: `[platform u64][account u64][payload json]`.
fn profile_update_frame(m: &pb::SnsUserServerProfileUpdateRequestMessage) -> Option<Vec<u8>> {
    let x = sns::XpId::parse(&m.user_id.as_ref()?.id)?;
    let mut w = Writer::new();
    w.u64(x.platform).u64(x.account).json_nt(m.payload.as_bytes());
    Some(er_message(PROFILE_UPDATE_REQUEST, w))
}

/// `SNSRemoteLogSetv3`: `[platform u64][account u64][4 x u64 0][level u64]`,
/// then a string table: `[count u64]`, each later string's offset (`u32`,
/// from the first), and the NUL-terminated strings.
fn remote_log_frame(m: &pb::SnsRemoteLogSetV3Message) -> Vec<u8> {
    let x = m.user_id.as_ref().and_then(|u| sns::XpId::parse(&u.id));
    let mut w = Writer::new();
    w.u64(x.map_or(0, |x| x.platform)).u64(x.map_or(0, |x| x.account));
    w.u64(0).u64(0).u64(0).u64(0).u64(m.log_level).u64(m.logs.len() as u64);
    let mut at = 0u32;
    for l in m.logs.iter().take(m.logs.len().saturating_sub(1)) {
        at += l.len() as u32 + 1;
        w.bytes(&at.to_le_bytes());
    }
    for l in &m.logs {
        w.json_nt(l.as_bytes());
    }
    er_message(REMOTE_LOG_SET, w)
}

async fn echorelay_profile_update(login: &str, frame: Vec<u8>) {
    let r = async {
        let (mut ws, _) = tokio_tungstenite::connect_async(login).await.context("connecting to the login service")?;
        ws.send(TMsg::Binary(frame.into())).await?;
        let _ = tokio::time::timeout(Duration::from_secs(5), ws.next()).await;
        let _ = ws.close(None).await;
        anyhow::Ok(())
    };
    match r.await {
        Ok(()) => info!("sent match stats to EchoRelay"),
        Err(e) => warn!(error = %e, "could not send match stats to EchoRelay"),
    }
}

/// EchoRelay: a server profile update on its login service, as the native
/// game server sends, with the loadout by name.
async fn echorelay_save_loadout(login: &str, m: &pb::GameServerSaveLoadoutMessage) {
    let Ok(entrant) = m.entrant_id.parse::<Uuid>() else { return };
    let Some(xpid) = ENTRANTS.get(&entrant).map(|x| *x) else {
        warn!(%entrant, "loadout changed for a player with no platform id yet; not saved");
        return;
    };
    let mut instances = serde_json::Map::new();
    let mut unknown = 0;
    for i in &m.loadout_instances {
        let mut slots = serde_json::Map::new();
        for it in &i.items {
            match (COSMETIC_NAMES.get(&it.slot_type), COSMETIC_NAMES.get(&it.equipped_item)) {
                (Some(s), Some(v)) => {
                    slots.insert((*s).to_string(), serde_json::Value::String((*v).to_string()));
                }
                _ => unknown += 1,
            }
        }
        let name = COSMETIC_NAMES.get(&i.instance_name).copied().unwrap_or("unified");
        instances.insert(name.to_string(), serde_json::json!({ "slots": slots }));
    }
    if unknown > 0 {
        warn!(%entrant, unknown, "some loadout items have no known name; they keep their saved value");
    }
    let mut loadout = serde_json::json!({ "instances": instances });
    if m.jersey_number > 0 {
        loadout["number"] = serde_json::json!(m.jersey_number);
    }
    let body = serde_json::json!({ "sessionid": m.lobby_session_id, "update": { "loadout": loadout } });
    let mut w = Writer::new();
    w.u64(xpid[0]).u64(xpid[1]).json_nt(body.to_string().as_bytes());
    let frame = er_message(PROFILE_UPDATE_REQUEST, w);

    let r = async {
        let (mut ws, _) = tokio_tungstenite::connect_async(login).await.context("connecting to the login service")?;
        ws.send(TMsg::Binary(frame.into())).await?;
        // EchoRelay answers with UserServerProfileUpdateSuccess; wait briefly for it.
        let _ = tokio::time::timeout(Duration::from_secs(5), ws.next()).await;
        let _ = ws.close(None).await;
        anyhow::Ok(())
    };
    match r.await {
        Ok(()) => info!(%entrant, "saved loadout to EchoRelay"),
        Err(e) => warn!(%entrant, error = %e, "could not save loadout to EchoRelay"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cosmetic_names_hash_like_the_game() {
        // Slot and item symbols from a captured SR15NetCurrentLoadoutResponse.
        assert_eq!(COSMETIC_NAMES.get(&0xc8c3_3e48_2e7a_10a4), Some(&"tint"));
        assert_eq!(COSMETIC_NAMES.get(&0x2fc2_8196_587d_528e), Some(&"unified"));
        assert!(COSMETIC_NAMES.len() > 900);
    }

    #[test]
    fn server_mute_frames_reach_the_engine_as_json() {
        let json = br#"{"entrant_ids":["00000000-0000-0000-0000-000000000001"],"muted":true}"#;
        let mut payload = json.to_vec();
        payload.push(0);
        assert_eq!(mute_text(&payload).as_deref(), Some(std::str::from_utf8(json).unwrap()));
        assert_eq!(mute_text(b"not json "), None);
        let mut frame = Vec::new();
        sns::frame(&mut frame, NAKAMA_MUTE_ENTRANTS, &payload);
        sns::frame(&mut frame, NAKAMA_SAVE_LOADOUT, b"{} ");
        assert_eq!(mute_texts(&frame).len(), 1);
    }

    #[test]
    fn loadout_saves_reach_nakama_as_its_protobuf_save() {
        let entrant = Uuid::new_v4();
        let lobby = Uuid::new_v4();
        let save = pb::GameServerSaveLoadoutMessage {
            lobby_session_id: lobby.to_string(),
            entrant_id: entrant.to_string(),
            loadout_slot: 1,
            jersey_number: -1,
            loadout_instances: vec![pb::LoadoutInstance {
                instance_name: 7,
                items: vec![pb::LoadoutItem { slot_type: 0x1111, equipped_item: 0x2222 }],
            }],
            loadout_entry: None,
        };
        // No platform id is needed (the legacy save was dropped without one).
        let frame = nakama_save_loadout(&save).expect("a frame");
        let msgs = sns::split(&frame).unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].0, PROTOBUF_FRAME);
        let env = pb::Envelope::decode(msgs[0].1).unwrap();
        let Some(Em::GameServerSaveLoadout(got)) = env.message else { panic!("not a save: {env:?}") };
        assert_eq!(got, save);

        // A nil lobby is left out: nakama would refuse it as not the sender's match.
        let nil = pb::GameServerSaveLoadoutMessage { lobby_session_id: Uuid::nil().to_string(), ..save.clone() };
        let msgs_nil = nakama_save_loadout(&nil).unwrap();
        let env = pb::Envelope::decode(sns::split(&msgs_nil).unwrap()[0].1).unwrap();
        let Some(Em::GameServerSaveLoadout(got)) = env.message else { panic!() };
        assert_eq!(got.lobby_session_id, "");

        assert!(nakama_save_loadout(&pb::GameServerSaveLoadoutMessage { entrant_id: "x".into(), ..save }).is_none());
    }

    #[test]
    fn remote_log_set_has_natives_layout() {
        let m = pb::SnsRemoteLogSetV3Message { user_id: None, log_level: 2, logs: vec!["{\"a\":1}".into(), "{}".into()] };
        let f = remote_log_frame(&m);
        let msgs = sns::split(&f).unwrap();
        assert_eq!(msgs.len(), 1);
        let (sym, p) = &msgs[0];
        assert_eq!(*sym, REMOTE_LOG_SET);
        assert_eq!(&p[48..56], &2u64.to_le_bytes());
        assert_eq!(&p[56..64], &2u64.to_le_bytes());
        assert_eq!(&p[64..68], &8u32.to_le_bytes());
        assert_eq!(&p[68..], b"{\"a\":1} {} ");
    }

    #[test]
    fn login_url_sits_beside_serverdb() {
        assert_eq!(login_from_serverdb("ws://127.0.0.1:777/serverdb"), "ws://127.0.0.1:777/login");
        assert_eq!(login_from_serverdb("ws://h:80/serverdb?api_key=x&regions=a"), "ws://h:80/login");
        assert!(is_serverdb("ws://h:80/serverdb?x=1") && !is_serverdb("ws://h:7350/ws/nevr?token=t"));
    }

    #[tokio::test]
    async fn each_instance_announces_its_own_public_address_as_ipv4() {
        let addrs = vec!["localhost:41234".to_string(), "1.2.3.4:5000".to_string()];
        let up = Upstreams::new(Backend::EchoRelay { url: "ws://h:80/serverdb?api_key=x".into() }, Ipv4Addr::new(192, 168, 1, 5), "default", None, addrs);
        assert!(up.instance_url(0, "ws://h:80/serverdb?api_key=x").await.ends_with("&serveraddr=127.0.0.1:41234"));
        assert!(up.instance_url(1, "ws://h:80/serverdb").await.ends_with("&serveraddr=1.2.3.4:5000"));
        assert!(!up.instance_url(2, "ws://h:80/serverdb").await.contains("serveraddr"));
    }

    /// With a version or a map list and a ServerDB socket known to be nakama,
    /// the registration goes as nakama's protobuf frame carrying them;
    /// otherwise as the legacy registration.
    #[test]
    fn version_and_map_list_go_in_the_protobuf_registration() {
        let up = Upstreams::new(Backend::EchoRelay { url: "ws://h:80/serverdb".into() }, Ipv4Addr::new(192, 168, 1, 5), "default", None, Vec::new());
        let levels = vec![sns::symbol("mpl_arena_a"), sns::symbol("mpl_combat_fission")];
        let version = crate::engine::SERVER_VERSION;
        assert_eq!(version, format!("EchoRustServer {}", env!("CARGO_PKG_VERSION")));
        let reg = |version: &str, installed_levels: Vec<u64>| {
            env_msg(Em::GameServerRegistration(pb::GameServerRegistrationMessage {
                server_id: 7,
                internal_ip_address: "127.0.0.1".into(),
                port: 6792,
                version: version.into(),
                installed_levels,
                ..Default::default()
            }))
        };
        let legacy = |b: &[u8]| sns::split(b).unwrap()[0].0 == sym::ER_REGISTRATION_REQUEST;

        // Not yet known to be nakama (or EchoRelay, which never is): legacy.
        assert!(legacy(&to_echorelay(&up, 0, &reg(version, levels.clone())).unwrap()));
        assert!(legacy(&to_echorelay(&up, 0, &reg(version, Vec::new())).unwrap()));
        up.backend_nakama.store(true, Ordering::Relaxed);
        // Nothing the legacy registration lacks: still legacy.
        assert!(legacy(&to_echorelay(&up, 0, &reg("", Vec::new())).unwrap()));

        // The version goes with or without a map list.
        for levels in [levels.clone(), Vec::new()] {
            let out = to_echorelay(&up, 0, &reg(version, levels.clone())).unwrap();
            let msgs = sns::split(&out).unwrap();
            assert_eq!(msgs[0].0, PROTOBUF_FRAME);
            let Some(Em::GameServerRegistration(r)) = pb::Envelope::decode(msgs[0].1).unwrap().message else { panic!("not a registration") };
            assert_eq!(r.version, version);
            assert_eq!(r.installed_levels, levels);
            assert_eq!((r.server_id, r.port, r.internal_ip_address.as_str()), (7, 6792, "192.168.1.5"));
            assert_eq!((r.region, r.version_lock), (sns::symbol("default"), VERSION_LOCK));
            assert_eq!(r.login_session_id, "");
        }

        // nakama's field 8 is `string version`: key 0x42, length, text.
        let body = pb::GameServerRegistrationMessage { version: "EchoRustServer 0.8.4".into(), ..Default::default() }.encode_to_vec();
        assert_eq!(body, [&[0x42, 20][..], b"EchoRustServer 0.8.4"].concat());

        // nakama's field 9 is `repeated fixed64`, packed: key 0x4a, then the
        // byte length and the little-endian words.
        let body = pb::GameServerRegistrationMessage { installed_levels: levels.clone(), ..Default::default() }.encode_to_vec();
        let mut want = vec![0x4a, 16];
        for l in &levels {
            want.extend_from_slice(&l.to_le_bytes());
        }
        assert_eq!(body, want);
    }
}

#[cfg(test)]
#[test]
fn a_region_goes_in_the_url_with_default() {
    assert_eq!(regions_param("default", false), None);
    assert_eq!(regions_param(" ", false), None);
    assert_eq!(regions_param("uk-london", false), Some("default,uk-london".into()));
    assert_eq!(regions_param("my region", false), Some("default,my%20region".into()));
    assert_eq!(regions_param("default,Testrust", false), Some("default,Testrust".into()));
    assert_eq!(regions_param(" uk-london , us-east,default,uk-london", false), Some("default,uk-london,us-east".into()));
    assert_eq!(regions_param("Default, ,", false), None);
    // Allocate only: never `default`; `private` when nothing else is left.
    assert_eq!(regions_param("default", true), Some("private".into()));
    assert_eq!(regions_param("", true), Some("private".into()));
    assert_eq!(regions_param("default,uk-london", true), Some("uk-london".into()));
    assert_eq!(guilds_param(&[]), None);
    assert_eq!(guilds_param(&["111, 222".into(), "111".into(), "x".into()]), Some("111,222".into()));
}

#[cfg(test)]
pub fn with_features_for_test(url: &str) -> String {
    with_features(url)
}
