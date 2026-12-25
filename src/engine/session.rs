// Contains code modified from nevr-server-rs (Apache-2.0). See NOTICE.

//! One lobby/match: entrants, the join sequence, message relay, replicated
//! game state, real per-peer ping, disc ownership and the arena rules.
//!
//! Everything here is driven by two calls: [`Session::on_packet`] for each
//! datagram and [`Session::server_frame`] at `--frame-hz` (default 120). Player body states and a held
//! disc go out with the next server frame; a disc in flight goes out at once.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use crate::wire::pb;
use crate::wire::pb::envelope::Message as Em;
use crate::wire::codec::DecodedMessage;
use tracing::{debug, info, warn};
use uuid::Uuid;

use super::body::Body;
use super::goal;
use super::msg::{self, *};
use super::rules::{self, RULES, Rules, Target};
use super::stats::{CombatStats, DiscTracker, Stat, Stats};
use super::xmas::Season;
use super::transport::{SessionCrypto, Transport, mac_matches, reliable_batch};

pub const MAX_SLOTS: usize = 16;
/// Server frames per second (frame message, replication, rules): `--frame-hz`
/// at startup, `frame-hz N` on stdin while running. Every timing in the rules
/// is in seconds and converted with this, so any rate runs the same match.
static FRAME_HZ_V: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(120);

pub fn frame_hz() -> u64 {
    FRAME_HZ_V.load(std::sync::atomic::Ordering::Relaxed)
}

/// Players whose voice no one on this server hears, by platform id
/// (`--muted`, and `mute ID` / `unmute ID` while running): every match, every
/// lounge, whichever they join next. Their own hearing is untouched.
static MUTED_IDS: std::sync::RwLock<Option<HashSet<[u64; 2]>>> = std::sync::RwLock::new(None);

/// Mutes or unmutes a player's voice on the whole server by their id
/// (`OVR_ORG-123`). `None`: not an id; else whether it changed anything.
pub fn set_server_mute(id: &str, muted: bool) -> Option<bool> {
    let x = crate::sns::XpId::parse(id.trim())?;
    let mut g = MUTED_IDS.write().expect("muted ids");
    let set = g.get_or_insert_with(HashSet::new);
    Some(if muted { set.insert([x.platform, x.account]) } else { set.remove(&[x.platform, x.account]) })
}

/// Players everyone hears, team-only voice or not, by platform id.
static HEARD_IDS: std::sync::RwLock<Option<HashSet<[u64; 2]>>> = std::sync::RwLock::new(None);

/// Adds or removes a player everyone hears, team-only voice or not
/// (`OVR_ORG-123`). `None`: not an id; else whether it changed anything.
pub fn set_heard_by_all(id: &str, on: bool) -> Option<bool> {
    let x = crate::sns::XpId::parse(id.trim())?;
    let mut g = HEARD_IDS.write().expect("heard ids");
    let set = g.get_or_insert_with(HashSet::new);
    Some(if on { set.insert([x.platform, x.account]) } else { set.remove(&[x.platform, x.account]) })
}

fn heard_by_all(xpid: Option<[u64; 2]>) -> bool {
    let Some(x) = xpid else { return false };
    HEARD_IDS.read().expect("heard ids").as_ref().is_some_and(|s| s.contains(&x))
}

fn server_muted(xpid: Option<[u64; 2]>) -> bool {
    let Some(x) = xpid else { return false };
    MUTED_IDS.read().expect("muted ids").as_ref().is_some_and(|s| s.contains(&x))
}

/// Players a team may have: 5 (native's 5v5), or 8 with `--allow-8v8`.
static MAX_PER_TEAM_V: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(5);
/// Spawn points each team has in the level: players past them share these.
const TEAM_SPAWNS: u16 = 5;

/// God voice speaks as a server-made spectator (put at each listener's head)
/// instead of from the team players' seats. Off: a running game made no
/// voice source for it, nor for any spectator (2026-12-12; only blue and
/// orange players get one), so it was never heard. Kept for reference.
const GOD_AS_SPECTATOR: bool = false;
/// The god voice spectator leaves this long after its last voice packet.
/// Players' own voice stays held back this long after god voice's last packet.
const GOD_HOLD: Duration = Duration::from_millis(300);

/// Whether a player's voice reaches everyone, from their entrant JSON: not
/// muted by themselves, and their voice channels not narrowed to one team.
fn heard_by_everyone(entrant: Option<&[u8]>) -> bool {
    let Some(json) = entrant.and_then(|e| e.get(ENTRANT_HEADER..)) else { return true };
    let end = json.iter().position(|&b| b == 0).unwrap_or(json.len());
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&json[..end]) else { return true };
    let voip = &v["voip"];
    voip["muted"].as_bool() != Some(true) && voip["channelmask"].as_u64().is_none_or(|m| m & 0b11 == 0b11)
}

/// How long after a goal client disc states are logged.
const GOAL_WATCH: Duration = Duration::from_secs(15);
const GOD_IDLE: Duration = Duration::from_secs(3);
/// Mailbox key of the god voice spectator's state (one per slot).
const GOD_STATE_KEY: u64 = 0x7000;

/// The spectator god voice speaks as.
struct GodSpectator {
    slot: usize,
    generation: u16,
    team: u8,
    /// Its `SNSLobbyEntrantStatev2`, as a joiner's batch restates it.
    entrant: Vec<u8>,
    heard: Instant,
}

/// How long a changed arena var keeps going out with every frame.
const VAR_REPEAT: Duration = Duration::from_millis(250);

/// The god voice entrant's team: spectator, unless `/run/echo/god_team`
/// holds another (read each time it joins, for trying which team a game
/// gives a voice source: it gave none to spectators, 2026-12-12).
fn god_team() -> u8 {
    std::fs::read_to_string("/run/echo/god_team").ok().and_then(|s| s.trim().parse().ok()).filter(|t| *t <= TEAM_MODERATOR).unwrap_or(TEAM_SPECTATOR)
}

/// A `SNSLobbyEntrantStatev2` for the god voice spectator, laid out as a
/// game's own (native capture 2026-11-15): platform u64, account u64, 8
/// bytes, the id text at 0x18, the name at 0x3c, then [flags u16][slot u16]
/// [generation u16][ffff] and the entrant JSON.
fn god_entrant(slot: u16, generation: u16) -> Vec<u8> {
    let mut h = vec![0u8; ENTRANT_HEADER];
    h[0..8].copy_from_slice(&4u64.to_le_bytes());
    h[8..16].copy_from_slice(&1u64.to_le_bytes());
    let id = b"OVR-ORG|0000000000000001";
    h[0x18..0x18 + id.len()].copy_from_slice(id);
    h[0x3c..0x3c + 6].copy_from_slice(b"SERVER");
    h[0x60..0x62].copy_from_slice(&1u16.to_le_bytes());
    h[0x62..0x64].copy_from_slice(&slot.to_le_bytes());
    h[0x64..0x66].copy_from_slice(&generation.to_le_bytes());
    h[0x66..0x68].copy_from_slice(&[0xff, 0xff]);
    h.extend_from_slice(br#"{"invr":true,"bodytype":0,"partyid":0,"voip":{"muted":false,"deafened":false,"channelmask":4294967295},"teamname":"","purchasedcombat":true}"#);
    h.push(0);
    h
}

/// Refused or dropped grabs in a row from one player before it is logged.
const GRABS_REFUSED_LOG: u32 = 3;
/// How long other players may be refused a disc whose holder has it out of
/// hand, while they see a different holder, before the next asker gets it.
const STUCK_DISC: Duration = Duration::from_secs(1);

pub fn max_per_team() -> usize {
    MAX_PER_TEAM_V.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn set_allow_8v8(on: bool) {
    MAX_PER_TEAM_V.store(if on { 8 } else { 5 }, std::sync::atomic::Ordering::Relaxed);
}

pub const MIN_FRAME_HZ: u64 = 10;
pub const MAX_FRAME_HZ: u64 = 240;
/// Native public servers' wire rate; comp servers run 180. Below this the
/// wire clock still ticks at 120 Hz (every frame message is sent).
pub const BASE_WIRE_HZ: u64 = 120;

/// The wire clock: (frame at the last rate change, its server µs, µs per
/// frame). Frames count on from there at the current rate, so a change in
/// a running process never repeats or skips a frame number.
static WIRE: std::sync::Mutex<Option<(u64, u64, u64)>> = std::sync::Mutex::new(None);

fn wire_tick_for(hz: u64) -> u64 {
    1_000_000 / hz.max(BASE_WIRE_HZ)
}

/// Sets the rate (clamped to 10..=240); safe while games run. Returns the
/// rate in force.
pub fn set_frame_hz(hz: u64) -> u64 {
    let hz = hz.clamp(MIN_FRAME_HZ, MAX_FRAME_HZ);
    FRAME_HZ_V.store(hz, std::sync::atomic::Ordering::Relaxed);
    let tick = wire_tick_for(hz);
    let mut w = WIRE.lock().expect("wire clock");
    let now = clock_us();
    *w = Some(match *w {
        // Start on a 240 Hz scale of uptime: whatever rate an earlier run of
        // this machine used, its frames stayed below that, so a restart at a
        // lower rate never goes backwards for a client that remembers them.
        None => (now * MAX_FRAME_HZ / 1_000_000, now, tick),
        Some(c) if c.2 == tick => c,
        Some((f0, t0, old)) => {
            let f = f0 + now.saturating_sub(t0) / old;
            (f + 1, t0 + (f + 1 - f0) * old, tick)
        }
    });
    hz
}

fn wire_state() -> (u64, u64, u64) {
    let w = *WIRE.lock().expect("wire clock");
    w.unwrap_or_else(|| {
        set_frame_hz(frame_hz());
        WIRE.lock().expect("wire clock").expect("set")
    })
}

/// Server µs of wire frame `n`.
fn wire_time(n: u64) -> u64 {
    let (f0, t0, tick) = wire_state();
    if n >= f0 { t0 + (n - f0) * tick } else { t0.saturating_sub((f0 - n) * tick) }
}

/// Server µs now (the wire clock's time base).
pub fn clock_now_us() -> u64 {
    clock_us()
}

/// Server µs of the first wire frame boundary at or after `t`: the frame
/// clock wakes just after one, so each tick finds the next wire frame.
pub fn wire_boundary_at_or_after(t: u64) -> u64 {
    let (_, t0, tick) = wire_state();
    if t <= t0 {
        return t0 - (t0 - t) / tick * tick;
    }
    t0 + (t - t0).div_ceil(tick) * tick
}

/// µs per wire frame now.
pub fn wire_tick_us() -> u64 {
    wire_state().2
}
/// Public arena: no new players in the last minute of the match.
const JOIN_LOCK_SECS: f32 = 60.0;
const PEER_TIMEOUT: Duration = Duration::from_secs(12);
/// The arena disc's reset count (low nibble of its state word, and the touch
/// grant's generation) runs 0..=0xe and wraps to 0: native, public match
/// 2026-11-16, never sent 0xf in 260k disc states or 70 grants. At 0xf the
/// clients, which wrap at 0xe themselves, no longer matched the server.
const DISC_COUNTS: u32 = 15;
/// How far (m) a game may report the goal-pinned disc from its pin before
/// the server makes that game snap back to it.
const PIN_SLIP_M: f32 = 0.05;
/// The least time between two such snaps.
const PIN_REBUMP: Duration = Duration::from_millis(500);
/// The holder's states in a row with its count ahead of the server's before
/// the server moves past it (one can race a grant; a run of them cannot).
const HOLDER_AHEAD_STATES: u8 = 6;
const ENTRANT_HEADER: usize = 0x68;

const TEAM_BLUE: u8 = 0;
const TEAM_ORANGE: u8 = 1;
const TEAM_SPECTATOR: u8 = 2;
const TEAM_SOCIAL: u8 = 3;
const TEAM_MODERATOR: u8 = 4;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stage {
    Handshake,
    AwaitingAccept,
    Joined,
}

/// A match replay being written: see `tape_frame`.
struct TapeRec {
    rec: super::replay::Recorder,
    /// Rules frames since it began.
    n: u32,
    /// The match's latest goal (each frame carries it, as the API does).
    last_score: Option<super::replay::LastScore>,
    score: (u32, u32),
    over_at: Option<Instant>,
    /// For the post: the match so far.
    summary: super::replay::Summary,
}

impl Drop for TapeRec {
    /// The file and its post get the match as it stands.
    fn drop(&mut self) {
        let mut sum = std::mem::take(&mut self.summary);
        sum.blue = self.score.0;
        sum.orange = self.score.1;
        if sum.ended.is_empty() {
            sum.ended = "the lobby closed".into();
        }
        self.rec.set_summary(sum);
    }
}

/// After someone else pushes a player, how long their speed doesn't count
/// toward SPEEDSTER.
const PUSH_TAINT: Duration = Duration::from_secs(4);

/// How long the replay runs on after the match ends (the awards).
const TAPE_AFTER_MATCH: Duration = Duration::from_secs(12);

fn peer_name(p: &Peer) -> String {
    let name = p.entrant_header.as_deref().and_then(|h| h.get(60..96)).map(|n| n.split(|&b| b == 0).next().unwrap_or(&[])).unwrap_or(&[]);
    String::from_utf8_lossy(name).into_owned()
}

/// Who a player is in the replay: their account number, or (no account
/// known) a number from their slot and name, below zero so it never
/// matches an account. The viewer follows players by it.
fn replay_id(slot: u16, p: &Peer) -> i64 {
    if let Some([_, id]) = p.xpid
        && id != 0
    {
        return id as i64;
    }
    let h = peer_name(p).bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3));
    -(((h & 0x7fff_ffff_ffff) << 8 | u64::from(slot & 0xff)) as i64) - 1
}

/// The game's own name for a goal type (its HUD and the backend's GOAL log).
fn goal_type_name(t: u16, points: u32) -> &'static str {
    use super::stats::*;
    match t {
        GOAL_SLAM_DUNK => "SLAM DUNK",
        GOAL_INSIDE_SHOT => "INSIDE SHOT",
        GOAL_LONG_SHOT => "LONG SHOT",
        GOAL_BOUNCE_SHOT => "BOUNCE SHOT",
        GOAL_LONG_BOUNCE_SHOT => "LONG BOUNCE SHOT",
        GOAL_HEADBUTT => "HEADBUTT",
        GOAL_LONG_HEADBUTT => "LONG HEADBUTT",
        GOAL_BUMPER_SHOT => "BUMPER SHOT",
        GOAL_LONG_BUMPER_SHOT => "LONG BUMPER SHOT",
        GOAL_SELF => "SELF GOAL",
        _ => if points >= 3 { "LONG SHOT" } else { "INSIDE SHOT" },
    }
}

/// Butter's goal type from the game's (long headbutts and bumper shots
/// have none of their own there).
fn replay_goal_type(t: u16) -> u8 {
    use super::replay::goal;
    use super::stats::*;
    match t {
        GOAL_SLAM_DUNK => goal::SLAM_DUNK,
        GOAL_INSIDE_SHOT => goal::INSIDE_SHOT,
        GOAL_LONG_SHOT => goal::LONG_SHOT,
        GOAL_BOUNCE_SHOT => goal::BOUNCE_SHOT,
        GOAL_LONG_BOUNCE_SHOT => goal::LONG_BOUNCE_SHOT,
        GOAL_HEADBUTT | GOAL_LONG_HEADBUTT => goal::HEADBUTT,
        GOAL_BUMPER_SHOT | GOAL_LONG_BUMPER_SHOT => goal::BUMPER_SHOT,
        GOAL_SELF => goal::SELF_GOAL,
        _ => 0,
    }
}

struct Peer {
    t: Transport,
    stage: Stage,
    /// In the christmas lobby (`xmas.rs`)?
    xmas: bool,
    /// Its game said which lobby it is in (`veilnet::LOBBY_IN`).
    lobby_said: bool,
    last_seen: Instant,
    slot: Option<usize>,
    genidx: u16,
    team: u8,
    team_slot: u16,
    entrant_id: Uuid,
    session_raw: [u8; 16],
    requested_team: Option<u8>,
    /// The player's latest state (`SR15NetPlayerStateMsg`): restated as the
    /// god voice spectator's, to put it at this player's own head.
    last_state: Option<Vec<u8>>,
    /// For the match replay: the player's last player state and body record.
    tape_pose: Option<Vec<u8>>,
    tape_body: Option<Vec<u8>>,
    /// Disc grabs in a row this player was refused or whose request was
    /// dropped (out of order): logged at 3, to catch a disc only one
    /// player can take.
    grabs_refused: u32,
    entrant_header: Option<Vec<u8>>,
    entrant_latest: Option<Vec<u8>>,
    entrant_states: u32,
    /// This entrant's lobby data as everyone gets it (key, server -> client body).
    entrant_data: Vec<(u64, Vec<u8>)>,
    loadout: Option<Vec<u8>>,
    /// The player's platform id (platform, account), from their entrant state.
    xpid: Option<[u64; 2]>,
    /// Jersey number, from their loadout number notifications.
    jersey: Option<u32>,
    /// When to report a changed loadout to the backend (changes come in bursts).
    loadout_save_at: Option<Instant>,
    /// Event drive: when relayed state last went to this player ahead of a
    /// server frame (the pacing cap), and how many such sends and held-back
    /// ones since the last link log.
    relay_sent_at: Option<Instant>,
    relay_early: u32,
    relay_paced: u32,
    /// The player changed their loadout here: it is saved once more as they leave.
    loadout_changed: bool,
    /// What they changed here: each slot's symbol and its latest item. Only
    /// this is saved. The rest of the loadout is what their game came in
    /// with, which can be older than what the backend has.
    loadout_edits: Vec<(u64, u64)>,
    /// They changed their jersey number here (else a save leaves it alone).
    jersey_edited: bool,
    /// A loadout we could not read was logged (once per player).
    loadout_unreadable_logged: bool,
    /// When the player last edited their loadout, and how many of the
    /// [`LOADOUT_RESAVES`] after it are still to go.
    loadout_edited_at: Option<Instant>,
    loadout_resaves_left: usize,
    /// When the player last changed team (the team orbs in the lobby's combat
    /// area): the client sends a new loadout number for it.
    team_changed_at: Option<Instant>,
    /// Per-slot generation the client stamps on its own transforms.
    generation: Option<u16>,
    deferred: Vec<(u32, u64, Vec<u8>)>,
    join_tail_in: Option<u32>,
    owner_resend_in: Option<u32>,
    join_complete: bool,
    rep_ready: bool,
    rep_sent: bool,
    /// Full sets of replicated vars sent and not confirmed yet, as (stream,
    /// sequence). Confirming any copy of a stream's set clears the stream.
    rep_waiting: Vec<(u32, u32)>,
    /// The frame they last went out.
    rep_full_at: u64,
    rep_seq: u64,
    ping_token: u64,
    ping_dirty: bool,
    /// Ages (µs) of the server frames this client echoed, when the echo came
    /// back: what native's ping estimate is built from.
    echo_ages: VecDeque<u32>,
    echo_logged: Instant,
    disc_seen: u32,
    disc_max_depth: i32,
    /// (type, reliable, len, object id) -> count, logged and cleared every 2 s.
    seen_types: HashMap<(u64, bool, usize, u32), u32>,
    /// Running match totals (native sends totals, never deltas).
    stats: Stats,
    /// Arena counts only the awards use.
    extra: super::stats::ArenaExtra,
    /// Pushed by someone else until then: their speed isn't SPEEDSTER's.
    pushed_until: Option<Instant>,
    /// Resends to this player at the last check, and until when their link
    /// counts as losing packets (they get the other players' states twice,
    /// see `echo_bodies`).
    resends_seen: u64,
    lossy_until: Option<Instant>,
    /// When the player's own pose (`PLAYER_STATE`) last came in: the held
    /// disc is only filled while it still does (`fill_disc_gap`).
    pose_at: Option<Instant>,
    /// The player's own poses (`PLAYER_STATE`) taken in, those exactly the
    /// same as the one before (past the header: the game sent no new pose,
    /// its own frame stalled), the last one, and both counts at the last
    /// 30 s link line.
    poses: u64,
    poses_same: u64,
    pose_prev: Option<Vec<u8>>,
    poses_logged: (u64, u64),
    /// This player's state frames waiting to go to the others, evenly
    /// spaced (`pace_mailbox`). And when the last one went.
    paced: VecDeque<PacedFrame>,
    paced_last: Option<Instant>,
    /// When their last pose arrived, and the last gaps between two (µs).
    pose_in: Option<Instant>,
    pose_gaps: VecDeque<u32>,
    /// What their last pose had them doing ([`pose_act`]): the last that
    /// arrived, and the last passed on.
    act_in: Option<u128>,
    act_out: Option<u128>,
    /// Frames that waited, and how long in all (ms), since the last link line.
    paced_n: u64,
    paced_ms: u64,
    /// Combat match totals.
    cstats: CombatStats,
    /// A hand on the payload (the client's touch state).
    on_payload: bool,
    /// When this peer last sent a stun (one credit per stun burst).
    last_stun: Option<Instant>,
    /// Lobby: the cease fire last sent to this player (true = lifted).
    fight_sent: Option<bool>,
    /// Lobby: every entrant's cease fire var as last sent to this player.
    holds_sent: Option<Vec<(u64, u64)>>,
    /// This player's latest `SR15NetPlayerEquipmentUpdate` (guns, tac mod,
    /// ordnance, weapon arm), for players who join later.
    equipment: Option<Vec<u8>>,
    /// When the player joined: other players' bodies wait for its spawn.
    joined_at: Option<Instant>,
    /// Replicated-var acks logged so far (join trace).
    acks_logged: u32,
    /// Slots of entrants this player's game has not been told of yet
    /// (`JOIN_ROSTER_MAX`), in the order they will be: nothing from or about
    /// them goes to it until then.
    unseen: Vec<usize>,
    /// When the server first saw this player's game in the match.
    in_match_at: Option<Instant>,
    /// When the next unseen entrant is introduced.
    reveal_at: Option<Instant>,
    /// When the game confirmed the match's vars (its loading screen's last wait).
    loaded_at: Option<Instant>,
}

/// A joust: the first grab after a centre launch, within this far of the
/// centre along the arena's length (mm) and this soon after play began.
const JOUST_ZONE_MM: i32 = 6_000;
const JOUST_WINDOW: Duration = Duration::from_secs(8);

/// Held-disc gap filling (`fill_disc_gap`): once the holder's disc states
/// stop for this long, the others get a predicted one every `FILL_EVERY`,
/// for at most `FILL_MAX` after the last real one.
const FILL_AFTER: Duration = Duration::from_millis(40);
const FILL_EVERY: Duration = Duration::from_millis(11);
const FILL_MAX: Duration = Duration::from_millis(250);
/// A hand moves no faster than this (mm/ms = m/s) in a prediction.
const FILL_MAX_SPEED: f32 = 12.0;

/// The last two disc states the holder sent with the disc in a hand.
struct DiscFill {
    from: SocketAddr,
    key: u64,
    state: Vec<u8>,
    at: Instant,
    /// Velocity (mm per µs of the holder's own clock) from the two last.
    vel: [f32; 3],
    sent_at: Option<Instant>,
    /// The hand holding it (right: true) and where the disc sat from that
    /// hand (m), from the holder's pose at the time: a fill keeps it there.
    grip: Option<(bool, [f32; 3])>,
}

/// Where a player's hands are (m), from their last body record and pose.
fn hand_positions(body: Option<&Vec<u8>>, pose: Option<&Vec<u8>>) -> Option<([f32; 3], [f32; 3])> {
    let b = super::replay::decode_body(body?)?;
    let p = super::replay::decode_pose(pose?)?;
    let at = |o: [f32; 3]| [b.pos[0] + o[0], b.pos[1] + o[1], b.pos[2] + o[2]];
    Some((at(p.l_off), at(p.r_off)))
}

/// In-flight gap filling (`fill_flight_gap`): the thrower's states missing
/// this long are filled with the server's physics, for at most this long
/// after the last real one (a flight is straight lines and fixed bounces, so
/// it predicts well much further than a hand).
const FLIGHT_FILL_MAX: Duration = Duration::from_millis(500);
/// A player the server resent to counts as on a lossy link this long.
const LOSSY_HOLD: Duration = Duration::from_secs(5);
/// A `PLAYER_STATE`'s pose starts here, past its slot, object and stamp
/// (`replay::decode_pose` reads from bit 128).
const POSE_FROM: usize = 16;
/// A player's state frames go to the others at most this fraction of their
/// usual frame gap apart: frames that came in a clump go out spaced, as
/// they were sent, instead of all at once after a freeze. A player whose
/// frames come steadily is never held (their gaps are the usual one).
const PACE_FRACTION: f32 = 0.8;
/// Only a frame that came this fraction of the usual gap or less after the
/// last one is a clump and held: a steady player's frames, whose gaps vary
/// a little, are never held.
const CLUMP_FRACTION: f32 = 0.3;
/// Frames held longer than this are let go at once (the player has stalled
/// so long that catching up beats being behind).
const PACE_MAX: Duration = Duration::from_millis(100);
/// Where a `PLAYER_STATE` has its 28 flags, then the player each hand holds
/// on to (`[slot u16][generation u16]`, ff for none; EchoDecomp's
/// `PlayerState`), and the flags that are an act: stunned (0), invulnerable
/// (3), either hand attached (5, 6), grabbing (7), blocking with the head or
/// a hand (12-14).
const ACT_AT: usize = 260;
const ACT_FLAGS: u128 = 0b0111_0000_1110_1001;
const ACT_HOLDS: u128 = (u64::MAX as u128) << 28;

/// What a pose has the player doing to others: blocking, stunned, hands on
/// something or someone. A change goes to everyone at once: a block a moment
/// late is a stun, and a pull on someone a moment late does nothing. In the
/// recordings it changes 1-2 times a second a player.
fn pose_act(d: &[u8]) -> Option<u128> {
    if d.len() != 64 {
        return None;
    }
    let bits = u128::from_le_bytes(d[ACT_AT / 8..ACT_AT / 8 + 16].try_into().expect("16")) >> (ACT_AT % 8);
    Some(bits & (ACT_FLAGS | ACT_HOLDS))
}

/// Gaps between a player's poses kept for their usual one, and how many it
/// takes to know it.
const POSE_GAPS: usize = 32;
const POSE_GAPS_MIN: usize = 8;

/// One of a player's packets held by `pace_mailbox`.
struct PacedFrame {
    /// When it goes on, and when it came.
    at: Instant,
    came: Instant,
    msgs: Vec<DecodedMessage>,
}

/// Percent of a player's poses that repeat the one before, from `same`
/// of `all`.
fn same_pct(same: u64, all: u64) -> f32 {
    if all == 0 { 0.0 } else { same as f32 * 100.0 / all as f32 }
}

/// The last disc state the thrower sent with the disc flying, and the
/// server's own flight on from it while their states are missing.
struct FlightFill {
    from: SocketAddr,
    key: u64,
    state: [u8; 64],
    at: Instant,
    /// The predicted disc (m, m/s) and how far past `at` it stands.
    b: Body,
    ahead: Duration,
    sent_at: Option<Instant>,
}

/// The latest disc state forwarded, sent again with the next server frame
/// (`echo_disc`): one lost packet no longer loses it.
struct DiscEcho {
    from: SocketAddr,
    key: u64,
    state: Vec<u8>,
    frame: u64,
}

static DISC_FILL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Held-disc gap filling on or off (`--no-disc-fill`, `disc-fill on|off`).
pub fn set_disc_fill(on: bool) {
    DISC_FILL.store(on, std::sync::atomic::Ordering::Relaxed);
}

const SPAWN_WAIT_MAX: Duration = Duration::from_secs(45);

/// The most other entrants a game is told of before it is in the match
/// (arena and combat; the rest are introduced once it is, `reveal_unseen`).
///
/// A game entering a match starts every known entrant's scripts in its first
/// frame in the level, and the engine's deferred call queue holds 960 calls
/// ("CDeferredMethodQueue buffer has exceeded max number of calls (960)",
/// then the game crashes). Client logs of an 8v8 (2026-12-18): entering with
/// 10 others known was fine; with 11, three of five were gone within 20 s;
/// with 12 or more every one was (14 joins of 14, and the one whose own log
/// we have crashed as above), while a game already in the match took
/// entrants added one at a time, up to 15 present, without trouble. Native
/// never had more than 9 other players to tell a joiner of (5v5), so 9 it is.
const JOIN_ROSTER_MAX: usize = 9;
/// Once a game is in the match (its spawn), how long until the first entrant
/// it was not told of is introduced, and how long between them: each one's
/// scripts then start in a frame of their own, as for a player joining later.
const REVEAL_AFTER_SPAWN: Duration = Duration::from_millis(500);
const REVEAL_EVERY: Duration = Duration::from_millis(150);
/// A game that never spawns (a spectator's sends no equipment update) counts
/// as in the match this long after it confirmed the match's vars, the last
/// thing a game waits for on its loading screen (it is in under a second on).
const REVEAL_LOADED_WAIT: Duration = Duration::from_secs(4);

/// The object a mailbox state is of, if it is one of the lobby objects that
/// differ between the stock and christmas lobbies.
fn is_seasonal(ty: u64, object: u32) -> bool {
    ty == PHYSICS && object == super::props::FURY_SET
}

/// The other players' body traffic, held back until a newcomer spawns.
fn is_body_state(ty: u64) -> bool {
    ty == PHYSICS || ty == PLAYER_STATE || ty == super::combat::TOUCH_STATE
}

impl Peer {
    /// The player edited their loadout (or jersey) at `now`: saved at once,
    /// again at each of [`LOADOUT_RESAVES`] after it, and as they leave. A
    /// save already due keeps its time, so a run of edits is saved as it goes.
    fn loadout_edited(&mut self, now: Instant) {
        self.loadout_save_at.get_or_insert(now + LOADOUT_SAVE_DELAY);
        self.loadout_changed = true;
        self.loadout_edited_at = Some(now);
        self.loadout_resaves_left = LOADOUT_RESAVES.len();
    }

    /// The player put `item` in `slot_type`.
    fn equipped(&mut self, slot_type: u64, item: u64, now: Instant) {
        match self.loadout_edits.iter_mut().find(|(s, _)| *s == slot_type) {
            Some(e) => e.1 = item,
            None => self.loadout_edits.push((slot_type, item)),
        }
        self.loadout_edited(now);
    }

    /// When the next re-save of an edited loadout is due.
    fn next_resave_at(&self) -> Option<Instant> {
        let at = LOADOUT_RESAVES.get(LOADOUT_RESAVES.len().checked_sub(self.loadout_resaves_left)?)?;
        Some(self.loadout_edited_at? + *at)
    }

    /// Native (netrec-lobby-native-20261118, a late joiner): no other
    /// player's equipment, physics, state or touch reaches a newcomer before
    /// its own first equipment update (its spawn); they start 50-150 ms
    /// after. Ours sent them from the join, before its own body existed, and
    /// a late joiner's client then let it stun and block anywhere in the
    /// lobby and during arena goals. A client that never sends one (a
    /// spectator, if any) gets them after `SPAWN_WAIT_MAX`.
    fn spawned(&self) -> bool {
        self.equipment.is_some() || self.joined_at.is_some_and(|t| t.elapsed() > SPAWN_WAIT_MAX)
    }

    /// Whether it is settled which lobby this player is in: their game said,
    /// or is in the level by now and would have. Until then the objects that
    /// differ are not sent: a christmas player was given the stock ones for
    /// as long as the level took to load.
    fn season_known(&self) -> bool {
        self.lobby_said || self.spawned()
    }

    /// Whether this player's game has not been told of the entrant in `slot`
    /// yet (`JOIN_ROSTER_MAX`): nothing from or about it goes there.
    fn hides(&self, slot: Option<usize>) -> bool {
        !self.unseen.is_empty() && slot.is_some_and(|s| self.unseen.contains(&s))
    }

    /// Whether the game is in the match by now, its first frames in the
    /// level behind it: a player's has spawned; one watching (it never
    /// spawns) confirmed the match's vars `REVEAL_LOADED_WAIT` ago.
    fn in_match(&self) -> bool {
        let watching = matches!(self.team, TEAM_SPECTATOR | TEAM_MODERATOR);
        self.spawned() || (watching && self.loaded_at.is_some_and(|t| t.elapsed() >= REVEAL_LOADED_WAIT))
    }

    fn new(t: Transport) -> Self {
        Self {
            t,
            stage: Stage::Handshake,
            xmas: false,
            lobby_said: false,
            last_seen: Instant::now(),
            slot: None,
            genidx: 0,
            team: TEAM_BLUE,
            team_slot: 0,
            grabs_refused: 0,
            last_state: None,
            tape_pose: None,
            tape_body: None,
            entrant_id: Uuid::nil(),
            session_raw: [0; 16],
            requested_team: None,
            entrant_header: None,
            entrant_latest: None,
            entrant_states: 0,
            entrant_data: Vec::new(),
            loadout: None,
            xpid: None,
            jersey: None,
            loadout_save_at: None,
            relay_sent_at: None,
            relay_early: 0,
            relay_paced: 0,
            loadout_changed: false,
            loadout_edits: Vec::new(),
            jersey_edited: false,
            loadout_unreadable_logged: false,
            loadout_edited_at: None,
            loadout_resaves_left: 0,
            team_changed_at: None,
            generation: None,
            deferred: Vec::new(),
            join_tail_in: None,
            owner_resend_in: None,
            join_complete: false,
            rep_ready: false,
            rep_sent: false,
            rep_waiting: Vec::new(),
            rep_full_at: 0,
            rep_seq: 0,
            ping_token: 0,
            stats: Stats::default(),
            extra: super::stats::ArenaExtra::default(),
            pushed_until: None,
            resends_seen: 0,
            lossy_until: None,
            pose_at: None,
            poses: 0,
            poses_same: 0,
            pose_prev: None,
            poses_logged: (0, 0),
            paced: VecDeque::new(),
            paced_last: None,
            pose_in: None,
            pose_gaps: VecDeque::new(),
            act_in: None,
            act_out: None,
            paced_n: 0,
            paced_ms: 0,
            cstats: CombatStats::default(),
            on_payload: false,
            last_stun: None,
            fight_sent: None,
            holds_sent: None,
            equipment: None,
            joined_at: None,
            acks_logged: 0,
            unseen: Vec::new(),
            in_match_at: None,
            reveal_at: None,
            loaded_at: None,
            ping_dirty: false,
            echo_ages: VecDeque::with_capacity(ECHO_SAMPLES),
            echo_logged: Instant::now(),
            disc_seen: 0,
            disc_max_depth: 0,
            seen_types: HashMap::new(),
        }
    }

    /// Network round trip in µs, measured by the transport from mailbox acks.
    fn rtt_us(&self) -> Option<u32> {
        self.t.rtt_us()
    }

    /// The estimate native publishes for a player (`SR15NetUserPingEstMsg`):
    /// how old the server frame a client echoes is when the echo arrives,
    /// averaged (native keeps 450 samples; `CR15NetGame::ClientPingResponseCB`
    /// stores `server time - echoed time`). Two frames on a LAN.
    fn echo_est_us(&self) -> Option<f32> {
        if self.echo_ages.is_empty() {
            return None;
        }
        Some(self.echo_ages.iter().map(|a| f64::from(*a)).sum::<f64>() as f32 / self.echo_ages.len() as f32)
    }
}

struct PendingKeys {
    crypto: SessionCrypto,
    created: Instant,
}

/// The full id a touch reply names, from the low half a request carries
/// (native's grants: `d09afd15b1c75c04` for the lobby, `6daa00a6d33d44b7`).
fn touch_object(low: u32, level: u64) -> u64 {
    const KNOWN: [u64; 3] = [0x6daa_00a6_d33d_44b7, 0xcb99_77f7_fc2b_4526, msg::LEVEL_SOCIAL];
    if level as u32 == low {
        return level;
    }
    KNOWN.into_iter().find(|k| *k as u32 == low).unwrap_or(level)
}

#[derive(Clone, Copy, Default)]
struct TouchEntry {
    owner: u32,
    stamp: u64,
    generation: u8,
    /// The owner has it in hand (an exclusive grab), not merely thrown.
    held: bool,
    /// When it last went to someone else, or back to the server.
    changed: Option<Instant>,
}

/// A request for a lobby object that names the wrong owner is declined for
/// this long after the object last changed hands: its player's game had not
/// heard of that yet. Every one was granted here, so an object two games
/// touched at once (thrown among players, or hit by the Fury) went from one to
/// the other and back, and everyone saw it in two or three places. Native
/// declines them (`captures/netrec-info-20261118`: 3 of 38 requests, 0.05 and
/// 0.07 s after the grant before). Longer after, the asker is right: an owner
/// may have left the object without a word.
const TOUCH_SETTLE: Duration = Duration::from_secs(1);

// The server clock every session publishes (`wire_clock`), built like
// native's from machine uptime: small numbers (native's are ~4e6 frames)
// that never go backwards when this process restarts, which matters because
// the client drops any frame not above the last one it saw. The frame word
// ticks at the frame rate (at least 120 Hz) and the client's own match timers
// (the tube countdown, the doors) run on this clock.
/// Goalie ping advantage: how far out from their goal's plane a defender's
/// grab counts as the goalie's (mm).
const GOALIE_ZONE_MM: i32 = 5_000;
/// Echo ages kept per player for the ping estimate (native keeps 450).
const ECHO_SAMPLES: usize = 450;

/// Public arena: a lead this large ends the match (the mercy rule); the
/// host can change it (mp_arena_rules).
fn public_mercy_margin() -> u32 {
    super::msg::arena_public().mercy_margin
}

/// `sudden_death_active` (the arena mode graph's overtime var; low byte 0/1).
/// Native's arena baseline has it at 0. `VAR_OVERTIME` is combat's.
const VAR_SUDDEN_DEATH: u64 = 0xee2e_44f7_38a3_0c35;
/// The arena graph's sudden death states (CSymbol64 of the state names, as
/// every other `game_state`): `pre_sudden_death_enter/_update`,
/// `sudden_death_new_round_enter/_update`, `post_sudden_death_enter/_update`.
const ST_PRE_SUDDEN_DEATH: [u64; 2] = [0xe1c6_8408_2c60_875c, 0xfc23_4970_54cb_cbcf];
const ST_SD_NEW_ROUND: [u64; 2] = [0xb0e1_b685_58db_a498, 0x9393_13b4_1be2_7085];
const ST_POST_SUDDEN_DEATH: [u64; 2] = [0x9d35_6995_6c5e_79a0, 0xf09c_446f_72b8_6057];
/// Match events native sends at a tied time up (names unknown;
/// captures/netrec-pub-ot-20261119): two with round_over_enter, one with
/// pre_sudden_death_enter, one after the draw call.
const EV_SD_ROUND_OVER: [u64; 2] = [0x086e_4889_749a_9aa4, 0x46dd_ece9_1562_f5d4];
const EV_SD_ENTER: u64 = 0xe283_ccf7_d47e_142b;
const EV_SD_CALLED: u64 = 0x0ae9_dc18_2d5a_c591;
/// The overtime round being played (1, 2, ...; 0 outside overtime), set
/// with sudden_death_new_round_enter (native private 2026-12-08).
const VAR_OT_ROUND: u64 = 0x06cb_b12f_de97_0676;
/// Native sits in sudden_death_new_round this long before the team-room walk.
const SD_NEW_ROUND_SECS: f32 = 5.0;
/// From a public match's return to lobby to the session's end, when
/// everyone has gone by then.
/// Players joining a public arena match within this of each other, for the
/// same team, are taken for one party: the team cap lets them stay together.
const PARTY_WINDOW: Duration = Duration::from_secs(15);
/// Seconds before the end of the personal stats count that a public
/// arena match sends everyone back to the lobby.
const RETURN_EARLY: u64 = 1;
const PUBLIC_END_GRACE: Duration = Duration::from_secs(5);
/// After `PUBLIC_END_GRACE`, how long players still connected get to leave on
/// their own before the session ends on them. Native never disconnects them:
/// their games go black, show the menu and load the lobby. Ours ended the
/// session 5 s after the match whoever was still there (VM, 2026-12-13: 1
/// or 2 players in every public match end), and a game still on its way
/// out got "disconnected from server" mid-load and stayed black until
/// restarted.
const LEAVE_WAIT: Duration = Duration::from_secs(30);
/// How long a finished public match waits for someone who joined after it
/// ended to load in and be sent back to the lobby.
const LATE_JOIN_GRACE: Duration = Duration::from_secs(20);
/// A match with only spectators in it, before any player has joined a team,
/// ends after this long (the host, 2026-11-20). Once players have been in it,
/// it ends as soon as only spectators are left.
const SPECTATORS_ONLY_GRACE: Duration = Duration::from_secs(30);

/// How far the server's disc timestamp runs ahead of session time (the
/// clients' clocks start within a few seconds of it).
const DISC_STAMP_LEAD_US: u64 = 60_000_000;

/// In play, a holder that has sent no disc state for this long has lost the
/// disc: the server takes it and holds it where it last was. Disc states are
/// unreliable and never resent, and nobody else simulates the holder's disc,
/// so without this every client flew its own copy until the next grab (up
/// to the 12 s peer timeout). Native holders never paused over 0.2 s
/// (two-player capture).
const DISC_SILENCE: Duration = Duration::from_millis(1000);

/// After a player takes the disc from another (a catch, a save, a steal),
/// the previous holder's states that arrive this long after the grant are
/// still checked against the goals (see [`Takeover`]).
const TAKEOVER_WINDOW: Duration = Duration::from_millis(200);
/// Round trips above this are taken as this much when ordering a catch
/// against the previous holder's disc (an outlier sample, a stalled link).
const TAKEOVER_MAX_RTT_US: u32 = 400_000;

/// A grant that took the disc from another player while it was in play.
///
/// The previous holder's client flies the disc, so the server only learns
/// where it was half that player's round trip later; the catcher's grab
/// likewise arrives half the catcher's round trip after the catcher touched
/// it. Arbitrated in arrival order, a low-ping goalie's save of a high-ping
/// shooter's shot was granted before the shooter's states that put the disc
/// in the goal had arrived, and those were then dropped as a stale holder's:
/// the goal never counted, and everyone who had watched the disc go in saw
/// it jump back to the goalie's hand. Each of the previous holder's states
/// that arrives in [`TAKEOVER_WINDOW`] is instead placed on the server's
/// clock (arrival less half its sender's round trip); one from before the
/// catch is used as if it had come in before the grant, so the disc that
/// went in first scores.
#[derive(Clone, Copy, Debug)]
struct Takeover {
    /// The previous holder's handle.
    from: u32,
    /// The catcher's handle.
    to: u32,
    /// The reset count the catcher was granted.
    generation: u32,
    /// When the catcher touched the disc, on the server's clock.
    touched_at: Instant,
    /// Past this the previous holder's states are only dropped again.
    until: Instant,
}

/// Count `a` is ahead of count `b` as clients read it (by 1 to 7 of the 15).
fn resets_ahead(a: u32, b: u32) -> bool {
    (1..8).contains(&((a % DISC_COUNTS + DISC_COUNTS - b % DISC_COUNTS) % DISC_COUNTS))
}

fn clock_us() -> u64 {
    use std::sync::OnceLock;
    static BASE: OnceLock<(Instant, u64)> = OnceLock::new();
    let (at, base) = *BASE.get_or_init(|| (Instant::now(), system_uptime_us()));
    base + at.elapsed().as_micros() as u64
}

#[cfg(windows)]
fn system_uptime_us() -> u64 {
    // SAFETY: no arguments, no preconditions.
    unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() * 1000 }
}

#[cfg(not(windows))]
fn system_uptime_us() -> u64 {
    std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next().and_then(|v| v.parse::<f64>().ok()))
        .map(|secs| (secs * 1e6) as u64)
        .unwrap_or(0)
}

/// Current wire frame word and its server time.
fn wire_clock() -> (u64, u64) {
    let (f0, t0, tick) = wire_state();
    let frame = f0 + clock_us().saturating_sub(t0) / tick;
    (frame, t0 + (frame - f0) * tick)
}

/// The wire's server time as an `Instant`.
fn wire_instant(us: u64) -> Instant {
    static BASE: std::sync::OnceLock<(Instant, u64)> = std::sync::OnceLock::new();
    let &(at, base) = BASE.get_or_init(|| (Instant::now(), us));
    if us >= base { at + Duration::from_micros(us - base) } else { at.checked_sub(Duration::from_micros(base - us)).unwrap_or(at) }
}

/// Goal-cycle graph states the fresh round start reuses (the arena's goal
/// state graph, `ARENA_GOAL_STATES`).
const ST_PRE_LAUNCH_ENTER: u64 = ST_GOAL[8];

// ── Arena rules ────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    /// pre_match, waiting for `min_per_team` on each team (0: the first join).
    Waiting,
    /// pre_match countdown running; launch follows.
    Countdown,
    /// round_start: the launch.
    Launch,
    Playing,
    Goal,
    Over,
}

#[derive(Clone, Copy, Debug)]
enum Act {
    State(u64),
    Event(u64, u64, u16),
    Countdown(f32),
    Phase(Phase),
    /// Play begins: the disc state word goes live (a player may take it).
    Live,
    ArmGoals,
    /// Per-frame disc reset + light/FX during the launch count (None: off).
    LaunchFx(Option<(u64, u64)>),
    /// Set the low byte of a baseline flag var.
    Flag(u64, u8),
    /// Override a stream-0 var relative to its baseline value.
    Var(u64, Val),
    /// Private restart: every var back to the baseline; the rules too
    /// unless the flag is set (Rematch keeps them).
    Reset(bool),
    /// Round over (mercy, or an overtime goal), after the goal celebration.
    EndRound,
    /// The next round of a private match begins: scores and clock reset.
    NewRound,
}

// Public timings: the mp_arena_rules clients get (the host can change them).
fn pre_match_secs() -> f32 {
    super::msg::arena_public().pre_match_secs
}
fn launch_secs() -> f32 {
    super::msg::arena_public().launch_secs
}
/// The count native runs between round_start and pre_launch.
const HOLD_SECS: f32 = 4.5;
fn round_secs() -> f32 {
    super::msg::arena_public().round_secs
}
/// Private: the round_over count before the next round's walk.
const ROUND_OVER_SECS: f32 = 10.0;

/// A disc the server flies after its thrower's game went silent or left:
/// what it needs to score should the disc go into a goal.
struct FlownShot {
    /// Who had it last, and the throw, as the tracker had them.
    tracker: DiscTracker,
    /// The player handle the disc was with.
    handle: u32,
}

struct Arena {
    /// A public match's values with its own `game-balance` changes on top
    /// (`mp_arena_rules`, this server's scoring keys too); None: the
    /// server's. Ours sent the changes to the games but scored, timed and
    /// ran the mercy rule from the server's alone (a 4-point long shot
    /// stayed 3, VM 2026-12-19).
    own_public: Option<super::balance::ArenaPublic>,
    phase: Phase,
    state: u64,
    blue: u32,
    red: u32,
    clock: f32,
    countdown: f32,
    countdown_running: bool,
    disc_owner: u32,
    /// The server owns the disc and publishes it. Native stops as soon as a
    /// player holds it and takes it back on a goal.
    server_disc: bool,
    /// After the launch: the disc state word's high nibble reads 2.
    disc_live: bool,
    /// The disc was just launched: the first grab wins the joust.
    joust_open: bool,
    /// Last trusted disc position, for the goal-plane crossing.
    last_disc: Option<(i32, i32, i32)>,
    /// The disc's last reported position, in play too (mm: x, y, depth).
    disc_at: Option<[i32; 3]>,
    /// When the disc's current holder was granted it.
    granted_at: Instant,
    /// The first refusal of a grab because the asker's view of the holder
    /// was not the server's, while the holder had the disc out of hand:
    /// see `STUCK_DISC`.
    stuck_since: Option<(u32, Instant)>,
    /// Where the disc stopped in the goal; the server holds it there until
    /// the relaunch park.
    frozen: Option<(i32, i32, i32)>,
    /// Where the server holds the disc in play after its holder went silent
    /// or left (else its spawn). Unlike `frozen`, a player may take it.
    parked: Option<(i32, i32, i32)>,
    /// When the holder's last disc state (or its grant) came in.
    disc_heard: Instant,
    /// A parked disc still moving: the server simulates it (position m,
    /// velocity m/s; see `body`), and when it last stepped it.
    sim: Option<Body>,
    /// Whose disc `sim` is (none once it is at rest or taken).
    shot: Option<FlownShot>,
    /// How a parked disc is turned, and its spin.
    parked_turn: Option<([f32; 4], [f32; 3])>,
    sim_at: Instant,
    /// Match over: send the top awards on the next tick.
    awards_due: bool,
    /// Frames until the stats go out again, out of their 3 s cadence (0:
    /// none due). A pause and an unpause's round restart clear the clients'
    /// scoreboards, and the rules clock that paces the stats stands still
    /// until the resume count is over.
    stats_soon: u32,
    /// Low nibble of the disc state word. Clients count it up themselves
    /// (grabs, throws) and snap to the server's disc only when the server's
    /// count is ahead of theirs, so native publishes the holder's count + 1.
    disc_resets: u32,
    /// The disc holder's own reset count, from its last transform.
    client_resets: Option<u32>,
    /// Holder states in a row whose own count was ahead of the server's
    /// (`HOLDER_AHEAD_STATES`).
    holder_ahead: u8,
    /// When a game last had to be snapped back to the goal-pinned disc.
    pin_bumped: Option<Instant>,
    /// The last player the server granted the disc to (handle).
    granted: u32,
    /// The holder's last forwarded disc state (64 bytes, still moving).
    holder_state: Option<Vec<u8>>,
    /// The holder's disc in a hand, for filling gaps in it: see `fill_disc_gap`.
    disc_fill: Option<DiscFill>,
    /// The thrown disc, for filling the thrower's gaps: see `fill_flight_gap`.
    flight_fill: Option<FlightFill>,
    /// The last forwarded disc state, to send once more: see `echo_disc`.
    disc_echo: Option<DiscEcho>,
    /// The last grant that took the disc from another player, while that
    /// player's late states are still ordered against it.
    takeover: Option<Takeover>,
    /// Frames left in which the server publishes `holder_state` (owner
    /// none, new count) instead of the pinned disc, right after a goal.
    goal_flight: u32,
    /// After a goal, until then: every client disc state is logged (the
    /// disc snapped back and forth after a bumper shot, 2026-12-12, with
    /// nothing in the logs to say who moved it), and how many so far.
    goal_watch: Option<(Instant, u32)>,
    goals_armed: bool,
    schedule: Vec<(u64, Act)>,
    min_per_team: usize,
    disc_us: u64,
    launch_fx: Option<(u64, u64)>,
    /// Flag vars changed from the baseline: (hash, low byte).
    flags: Vec<(u64, u8)>,
    /// Possession, throws and shots, for the player stats.
    tracker: DiscTracker,
    /// Game clock when this round's play began (the score message reports
    /// seconds of play since then, as native does).
    round_clock: f32,
    /// Private match (echo_arena_private): terminal rules, Start, pause.
    private: bool,
    /// Rules clock: the schedule runs on it; it stops while paused.
    tick: u64,
    /// When play last began (the launch ended).
    play_began: Option<Instant>,
    /// Stream-0 / stream-1 vars changed from the baseline.
    vars: Vec<(u64, Val)>,
    vars1: Vec<(u64, Val)>,
    /// Send stream-1 deltas up to this server frame (after a rules change).
    s1_until: u64,
    rules: Rules,
    total_rounds: u32,
    blue_rounds: u32,
    red_rounds: u32,
    paused: bool,
    /// Seconds paused (counts up), and the post-unpause count (14.5 -> 0).
    pause_time: f32,
    resume: f32,
    /// Flags as they were when the pause began, restored at unpause.
    pre_pause_flags: Vec<(u64, u8)>,
    /// Acts for the next frame, run even while paused.
    soon: Vec<Act>,
    /// Our own announcer calls (`announcer`): the next goal's call, when a
    /// shot's call is due unless something else happened first, the last
    /// call's frame, recent stuns and the end of a rampage's quiet.
    next_goal_call: Option<u64>,
    shot_due: Option<u64>,
    last_call: u64,
    /// Announcer lines sent, with the frame each last went out.
    said: Vec<(u64, u64)>,
    /// The frame the last announcer line went out.
    last_said: Option<u64>,
    stun_frames: VecDeque<u64>,
    rampage_until: u64,
    /// No pass call before this tick.
    pass_quiet_until: u64,
    clear_quiet_until: u64,
    /// No punch call before this tick (`PUNCH_COOLDOWN_S`).
    punch_until: u64,
    /// Team requests from the terminal: [blue, orange].
    ready: [bool; 2],
    restart_req: [bool; 2],
    /// The round is under way (from the first launch to its end): the clock
    /// may run.
    round_live: bool,
    /// Tied at time up with overtime on: the next goal ends the round.
    overtime: bool,
    /// Overtime rounds so far (the announcer's "overtime round N").
    ot_rounds: u32,
    /// Time ran out with the disc out of the goals: it stays in play (thrown,
    /// held, grabbed) until the next round's walk or the end of the match.
    disc_loose: bool,
    rounds_played: u32,
    /// The disc's last move touched each goal box ([blue goal, orange
    /// goal]); a goal is the move that starts touching it.
    goal_touch: [bool; 2],
}

impl Arena {
    /// The public values this match follows (see `own_public`).
    fn public(&self) -> super::balance::ArenaPublic {
        self.own_public.unwrap_or_else(super::msg::arena_public)
    }

    fn new(min_per_team: usize, private: bool) -> Self {
        let rules = if private { super::msg::arena_private_rules() } else { Rules::default() };
        let clock = if private { rules.round_secs() } else { round_secs() };
        let mut a = Self {
            own_public: None,
            phase: Phase::Waiting,
            state: ST_PRE_MATCH,
            blue: 0,
            red: 0,
            clock,
            countdown: if private { 0.0 } else { pre_match_secs() },
            countdown_running: false,
            disc_owner: u32::MAX,
            // Private: the disc is free to play with until the match starts.
            server_disc: !private,
            disc_live: false,
            last_disc: None,
            frozen: None,
            parked: None,
            disc_heard: Instant::now(),
            sim: None,
            shot: None,
            sim_at: Instant::now(),
            awards_due: false,
            stats_soon: 0,
            disc_resets: 0,
            granted: u32::MAX,
            holder_state: None,
            parked_turn: None,
            disc_fill: None,
            flight_fill: None,
            disc_echo: None,
            takeover: None,
            goal_flight: 0,
            goal_watch: None,
            client_resets: None,
            holder_ahead: 0,
            pin_bumped: None,
            goals_armed: false,
            schedule: Vec::new(),
            min_per_team,
            disc_us: 0,
            launch_fx: None,
            flags: Vec::new(),
            tracker: DiscTracker::new(),
            round_clock: clock,
            private,
            tick: 0,
            play_began: None,
            vars: Vec::new(),
            vars1: Vec::new(),
            s1_until: 0,
            total_rounds: if private { rules.v[8] as u32 } else { 1 },
            rules,
            blue_rounds: 0,
            red_rounds: 0,
            paused: false,
            pause_time: 0.0,
            resume: 0.0,
            pre_pause_flags: Vec::new(),
            soon: Vec::new(),
            next_goal_call: None,
            shot_due: None,
            last_call: 0,
            said: Vec::new(),
            last_said: None,
            stun_frames: VecDeque::new(),
            rampage_until: 0,
            pass_quiet_until: 0,
            clear_quiet_until: 0,
            punch_until: 0,
            ready: [false; 2],
            restart_req: [false; 2],
            round_live: false,
            overtime: false,
            ot_rounds: 0,
            disc_loose: false,
            rounds_played: 0,
            goal_touch: [false; 2],
            disc_at: None,
            granted_at: Instant::now(),
            stuck_since: None,
            joust_open: false,
        };
        if private {
            // The host's private values: published like a RULES screen change.
            for (i, r) in RULES.iter().enumerate() {
                if a.rules.v[i] != r.default {
                    a.set_var1(r.var, a.rules.s1_value(i));
                    for (h, v) in a.rules.s0_values(i) {
                        a.set_var(h, v);
                    }
                }
            }
        }
        a
    }

    fn at(&mut self, frame: u64, act: Act) {
        self.schedule.push((frame, act));
    }

    /// The stock announcer's call for a save, interception or steal, as
    /// `mp_announcer_server_state` answers the engine's event (see
    /// `announcer`): a save at once; an interception 0.75 s later from the
    /// interceptor's team's table; a steal's `steal_sound` at once and its
    /// call 0.75 s later.
    fn announce_stat(&mut self, stat: Stat, team: u8) {
        use super::announcer as an;
        let say = |s| Act::Event(s, MOD_ANNOUNCER, FILTER_ALL_ALT);
        let later = self.tick + (an::CALL_DELAY_S * frame_hz() as f32).round() as u64;
        if matches!(stat, Stat::Saves | Stat::Interceptions | Stat::Steals | Stat::Passes) {
            self.shot_due = None; // the shot's flight ended in someone's hands
        }
        if stat != Stat::ShotsOnGoal && stat != Stat::Catches {
            self.last_call = self.tick;
        }
        match stat {
            Stat::ShotsOnGoal => self.shot_due = Some(self.tick + (an::SHOT_WAIT_S * frame_hz() as f32) as u64),
            Stat::Saves => {
                let c = self.fresh(an::save);
                self.soon.push(say(c));
            }
            Stat::Interceptions => {
                let table: &[u64] = match team {
                    TEAM_BLUE => &an::INTERCEPTION_BLUE,
                    TEAM_ORANGE => &an::INTERCEPTION_ORANGE,
                    _ => return,
                };
                let c = self.fresh(|| an::pick(table));
                self.at(later, say(c));
            }
            Stat::Steals => {
                self.soon.push(say(an::STEAL_SOUND));
                let c = self.fresh(|| an::pick(&an::STEAL));
                self.at(later, say(c));
            }
            _ => {}
        }
    }

    /// A call that gives way to the others (clears, possession, misses,
    /// jousts, punches): none within `MINOR_GAP_S` of another, and only in
    /// play.
    /// Whether it was called.
    fn minor_call(&mut self, delay_s: f32, call: impl Fn() -> u64) -> bool {
        let gap = (super::announcer::MINOR_GAP_S * frame_hz() as f32) as u64;
        if self.phase != Phase::Playing || (self.last_call > 0 && self.tick < self.last_call + gap) {
            return false;
        }
        let call = self.fresh(call);
        if self.said_lately(call, self.tick) {
            return false;
        }
        self.last_call = self.tick;
        let at = self.tick + (delay_s * frame_hz() as f32).round() as u64;
        self.at(at, Act::Event(call, MOD_ANNOUNCER, FILTER_ALL_ALT));
        true
    }

    /// Whether `call` went out within `REPEAT_S` before frame `at`.
    fn said_lately(&self, call: u64, at: u64) -> bool {
        let window = (super::announcer::REPEAT_S * frame_hz() as f32) as u64;
        self.said.iter().any(|(c, t)| *c == call && at < t + window)
    }

    /// A line from `pick` not said in the last `REPEAT_S`: other lines go
    /// first. With every line said lately, the one said longest ago (the
    /// send then drops it if that is still too recent).
    fn fresh(&self, pick: impl Fn() -> u64) -> u64 {
        let when = |c: u64| self.said.iter().find(|(x, _)| *x == c).map_or(0, |e| e.1);
        let mut best = pick();
        for _ in 0..32 {
            if !self.said_lately(best, self.tick) {
                return best;
            }
            let c = pick();
            if when(c) < when(best) {
                best = c;
            }
        }
        best
    }

    /// A long pass caught: one of the pass lines, unless one was said in the
    /// last `PASS_COOLDOWN_S` or another call is too close.
    fn announce_pass(&mut self) {
        use super::announcer as an;
        if self.tick < self.pass_quiet_until {
            return;
        }
        if self.minor_call(0.0, || an::pick_cue(&[&an::PASS])) {
            self.pass_quiet_until = self.tick + (an::PASS_COOLDOWN_S * frame_hz() as f32) as u64;
        }
    }

    /// A stun: a punch call, or a rampage call once
    /// `RAMPAGE_STUNS` land within `RAMPAGE_WINDOW_S` (then quiet for
    /// `RAMPAGE_COOLDOWN_S`).
    fn announce_stun(&mut self) {
        use super::announcer as an;
        let hz = frame_hz() as f32;
        let t = self.tick;
        let window = (an::RAMPAGE_WINDOW_S * hz) as u64;
        self.stun_frames.push_back(t);
        while self.stun_frames.front().is_some_and(|&s| s + window < t) {
            self.stun_frames.pop_front();
        }
        if t < self.rampage_until {
            return;
        }
        if self.stun_frames.len() >= an::RAMPAGE_STUNS && self.phase == Phase::Playing {
            self.stun_frames.clear();
            self.rampage_until = t + (an::RAMPAGE_COOLDOWN_S * hz) as u64;
            self.last_call = t;
            let c = self.fresh(|| an::pick_cue(&[&an::RAMPAGE]));
            self.at(t + (an::PUNCH_DELAY_S * hz).round() as u64, Act::Event(c, MOD_ANNOUNCER, FILTER_ALL_ALT));
        } else if t >= self.punch_until && self.minor_call(an::PUNCH_DELAY_S, an::punch) {
            self.punch_until = t + (an::PUNCH_COOLDOWN_S * hz) as u64;
        }
    }

    /// Players may take the disc: in play, and in a private match before
    /// Start (the disc is free to play with until the match starts).
    /// Where the server holds the disc while it publishes it.
    fn server_disc_pos(&self) -> (i32, i32, i32) {
        self.frozen.or(self.parked).unwrap_or_else(|| disc_spawn_pos(self.flag(VAR_DISC_SPAWN).unwrap_or(2)))
    }

    fn disc_free(&self) -> bool {
        self.phase == Phase::Playing || (self.private && self.phase == Phase::Waiting) || self.disc_loose
    }

    /// A round or match ended: after a goal the disc stays pinned in the
    /// goal; at time up it stays free (user, 2026-11-19: native lets it fly
    /// on, and players can still grab and throw it).
    fn end_disc(&mut self) {
        if self.frozen.is_some() {
            self.pin_disc();
        } else {
            // A disc the server holds stays where it is: the match end sets
            // the spawn flag to the middle (for a restart), and the held
            // disc followed it there from a team's spawn.
            if self.server_disc && self.parked.is_none() {
                self.parked = Some(self.server_disc_pos());
            }
            self.disc_loose = true;
        }
    }

    /// Paused, or counting back in after an unpause.
    fn time_frozen(&self) -> bool {
        self.paused || self.resume > 0.0
    }

    fn flag(&self, h: u64) -> Option<u8> {
        self.flags.iter().find(|(k, _)| *k == h).map(|e| e.1)
    }

    fn set_var(&mut self, h: u64, v: Val) {
        match self.vars.iter_mut().find(|(k, _)| *k == h) {
            Some(e) => e.1 = v,
            None => self.vars.push((h, v)),
        }
    }

    fn set_var1(&mut self, h: u64, v: Val) {
        match self.vars1.iter_mut().find(|(k, _)| *k == h) {
            Some(e) => e.1 = v,
            None => self.vars1.push((h, v)),
        }
    }

    /// Private Start: native's sequence after the terminal's Start button.
    /// What follows the start count reaching 0 is unrecorded; it continues
    /// the way a public round does (round_start walk, then the launch).
    fn private_start(&mut self, f: u64) {
        let ev = |s, m| Act::Event(s, m, FILTER_ALL);
        self.phase = Phase::Countdown;
        // Round spawn from the rules (a rematch left it at the centre).
        self.set_flag(VAR_DISC_SPAWN, rules::disc_spawn(self.rules.v[rules::ROW_DISC_SPAWN]));
        self.take_disc();
        self.at(f, ev(EV_ROUND_RESTART, MOD_MATCH));
        self.at(f, ev(EV_REALLY_RESTART, u64::MAX));
        let l = f + 4 * frame_hz();
        self.at(l, ev(EV_START_LAUNCH, MOD_MATCH));
        self.at(l, Act::Var(VAR_START_LAUNCHED, Val::Lo8(1)));
        self.at(l, ev(EV_DISABLE_LOCAL_DISC, MOD_MATCH));
        self.at(l, ev(EV_ROUND_START, MOD_MATCH));
        self.at(l + 1, Act::State(ST_GOAL[4]));
        self.at(l + 1, Act::Flag(VAR_ROUND_BEGUN, 0));
        self.at(l + 1, Act::Flag(VAR_LAUNCH_GATES, 0));
        self.at(l + 2, Act::State(ST_GOAL[5]));
        // Round 1: Start was the teams saying they are ready, so no ROUND
        // WAIT TIME (59 s by default) here, only the short round_start count
        // a public round has. The rounds after it wait the rule's time.
        let secs = HOLD_SECS;
        self.at(l + 2, Act::Countdown(secs));
        let e = l + 2 + (secs * frame_hz() as f32) as u64;
        // Start cleared round_begun (and shut the gates); public sets the
        // doors and round_begun at this point, and the tubes stay shut
        // without them.
        self.at(e, Act::Phase(Phase::Launch));
        self.at(e, Act::State(ST_GOAL[6]));
        self.at(e, Act::Flag(VAR_TUNNEL_DOORS, 1));
        self.at(e + 1, Act::State(ST_GOAL[7]));
        self.at(e + 1, Act::Flag(VAR_ROUND_BEGUN, 1));
        self.at(e + 2, Act::State(ST_PRE_LAUNCH_ENTER));
        self.at(e + 2, ev(EV_RESTART_DISC, MOD_MATCH));
        let fx = self.first_launch_fx();
        self.schedule_launch(e + 3, fx);
    }

    /// The disc's light for a match's first launch: the DISC LOCATION rule's
    /// side. Native (private, 2026-12-08, DISC LOCATION set to orange's
    /// side): orange light with blue's effect, and players saw a blue disc.
    /// The blue side is taken as its mirror (an orange disc).
    fn first_launch_fx(&self) -> (u64, u64) {
        match self.flag(VAR_DISC_SPAWN) {
            Some(1) => (EV_LIGHT_ORANGE, EV_FX_BLUE),
            Some(0) => (EV_LIGHT_BLUE, EV_FX_ORANGE),
            _ => (EV_LIGHT_WHITE, EV_FX_WHITE),
        }
    }

    /// Private restart button, as native sequenced it.
    fn private_restart(&mut self, f: u64, keep_rules: bool) {
        let ev = |s| Act::Event(s, MOD_MATCH, FILTER_ALL);
        self.schedule.clear();
        self.goals_armed = false;
        for i in 0..2 {
            if i == 1 {
                self.at(f + i, ev(EV_ENABLE_SCORING));
            }
            for s in [EV_RESTART_A, EV_ROUND_RESTART, EV_RESTART_B, EV_RESTART_C] {
                self.at(f + i, ev(s));
            }
        }
        self.at(f + 2, Act::Reset(keep_rules));
        self.at(f + 2, Act::State(ST_RESTART_A));
        self.at(f + 2, ev(EV_ENABLE_SCORING));
        self.at(f + 2, Act::Event(EV_REALLY_RESTART, u64::MAX, FILTER_ALL));
        for s in [EV_RESTART_CELEBRATION, EV_RESTART_GOALS, EV_MATCH_NOT_READY] {
            self.at(f + 3, ev(s));
        }
        self.at(f + 3, Act::Event(EV_REALLY_RESTART, u64::MAX, FILTER_ALL));
        self.at(f + 4, Act::State(ST_RESTART_B));
        self.at(f + 5, Act::State(ST_PRE_MATCH));
        // The disc back to the middle of the arena, free to grab.
        self.at(f + 5, Act::Flag(VAR_DISC_SPAWN, 2));
        self.at(f + 6, ev(EV_RESTART_DISC));
        self.at(f + 6, Act::Event(EV_LIGHT_WHITE, MOD_DISC_FX, FILTER_ALL));
        self.at(f + 6, Act::Event(EV_FX_WHITE, MOD_DISC_FX, FILTER_ALL));
        self.at(f + 5 + 3 * frame_hz(), Act::Event(EV_REALLY_RESTART, u64::MAX, FILTER_ALL));
    }

    /// The server holds the disc where it is: on the goal plane after a
    /// goal, else where a player last had it (spawn if never touched).
    fn pin_disc(&mut self) {
        if self.frozen.is_none() {
            self.frozen = self.last_disc.or(self.parked);
        }
        // A player's client was simulating the disc (time up mid-play): move
        // the reset count past theirs so every client, the holder too, snaps
        // to the pinned disc. Without it the holder kept flying its own copy
        // while everyone else saw the pin, frozen in the air.
        if !self.server_disc {
            self.bump_resets();
            self.disc_owner = u32::MAX;
            self.holder_state = None;
            self.tracker.reset();
        }
        self.parked = None;
        self.server_disc = true;
        self.disc_live = false;
        self.last_disc = None;
    }

    /// The server takes the disc back to its spawn; the reset count bump
    /// makes clients snap their copy to it.
    fn take_disc(&mut self) {
        self.disc_loose = false;
        self.server_disc = true;
        self.disc_live = false;
        self.frozen = None;
        self.parked = None;
        self.last_disc = None;
        self.bump_resets();
    }

    /// The holder went silent or left in play: the server takes the disc
    /// and holds it where the holder last had it, free to grab. The reset
    /// count moves past the holder's, so every client snaps to that place.
    /// The server takes the disc where it was last seen. Still moving, it
    /// flies on there in the server's own physics (`body`), from the
    /// holder's last state (stepped from when that state came in).
    fn park_disc(&mut self) {
        if let Some(p) = self.last_disc.take() {
            self.parked = Some(p);
        }
        let speed = |v: &[f32; 3]| v.iter().map(|x| x * x).sum::<f32>().sqrt();
        // A disc in a hand reports no velocity of its own: the hand's, as
        // measured from the holder's last states (mm/µs), lets it drift on
        // from the hand as native's does, not hang where it was let go.
        let hand = self.disc_fill.as_ref().filter(|f| f.at.elapsed() < Duration::from_secs(1)).map(|f| f.vel.map(|x| x * 1000.0));
        let moving = self
            .holder_state
            .as_deref()
            .and_then(msg::disc_velocity)
            .filter(|v| speed(v) >= super::body::STILL)
            .or(hand)
            .filter(|v| speed(v) >= super::body::STILL);
        self.parked_turn = self.holder_state.as_deref().and_then(msg::disc_turn);
        let (q, w) = self.parked_turn.unwrap_or(([0.0, 0.0, 0.0, 1.0], [0.0; 3]));
        self.sim = match (self.parked, moving) {
            (Some((x, y, z)), Some(v)) => Some(Body { p: [x as f32 / 1000.0, y as f32 / 1000.0, z as f32 / 1000.0], v, q, w }),
            _ => None,
        };
        self.sim_at = self.disc_heard;
        let handle = if self.granted != u32::MAX { self.granted } else { self.disc_owner };
        let tracker = std::mem::take(&mut self.tracker);
        self.shot = self.sim.is_some().then_some(FlownShot { tracker, handle });
        self.server_disc = true;
        self.bump_resets();
        self.disc_owner = u32::MAX;
        self.holder_state = None;
    }

    /// The game's goal test (see goal.rs): the disc's move from `a` to `b`
    /// (mm) against each goal's trigger box, counted on the move that starts
    /// touching it. Which goal (0 blue's, 1 orange's), and where it went in.
    fn enters_goal(&mut self, a: Option<(i32, i32, i32)>, b: (i32, i32, i32)) -> Option<(usize, [i32; 3])> {
        let m = |(x, y, z): (i32, i32, i32)| [x, y, z].map(|v| v as f32 / 1000.0);
        let mut entered = None;
        for (i, g) in [&goal::BLUE_GOAL, &goal::ORANGE_GOAL].into_iter().enumerate() {
            let hit = a.and_then(|a| g.hit(m(a), m(b)));
            if !self.goal_touch[i] && entered.is_none() {
                entered = hit.map(|h| (i, h.map(|c| (c * 1000.0).round() as i32)));
            }
            self.goal_touch[i] = hit.is_some();
        }
        entered
    }

    /// Move the reset count past every client's, so they snap to the
    /// server's disc. Native goals: client at 2 -> server 3, client at 5 ->
    /// server 6. Without a client count, +3 as before.
    /// Never backwards: when the server's own count is already ahead of the
    /// holder's (a grant or a re-stamp since that state), holder + 1 would
    /// fall behind what the other games hold, and they would ignore the
    /// server's disc (a goal's pin): their copy stayed loose.
    fn bump_resets(&mut self) {
        self.disc_resets = match self.client_resets.take() {
            Some(c) if resets_ahead(self.disc_resets, c) => self.disc_resets + 1,
            Some(c) => c + 1,
            None => self.disc_resets + 3,
        } % DISC_COUNTS;
    }

    fn clock_runs(&self) -> bool {
        matches!(self.state, ST_PLAYING | ST_MAIN_LOOP_ENTER)
    }

    /// Both teams populated: run pre_match countdown → launch → play.
    fn start_round(&mut self, f: u64) {
        let ev = |s, m, fl| Act::Event(s, m, fl);
        self.phase = Phase::Countdown;
        self.at(f, ev(EV_ENABLE_SCORING, MOD_MATCH, FILTER_ALL));
        for s in [EV_RESTART_CELEBRATION, EV_RESTART_GOALS, EV_MATCH_NOT_READY, EV_RESTART_DISC] {
            self.at(f + 1, ev(s, MOD_MATCH, FILTER_ALL));
        }
        self.at(f + 4, ev(EV_LIGHT_WHITE, MOD_DISC_FX, FILTER_ALL));
        self.at(f + 4, ev(EV_FX_WHITE, MOD_DISC_FX, FILTER_ALL));
        self.at(f, Act::Countdown(self.public().pre_match_secs));
        // When the pre-match count hits 0 (recorded native game): the
        // pre-match-done state with the round-start events, the tunnel doors
        // open, the graph walks round_start into a 4.5 s count, then
        // pre_launch runs the 15 s count in the tubes.
        let r = f + (self.public().pre_match_secs as u64) * frame_hz();
        self.at(r, Act::Phase(Phase::Launch));
        self.at(r, Act::State(ST_PRE_MATCH_DONE));
        self.at(r, ev(EV_DISABLE_LOCAL_DISC, MOD_MATCH, FILTER_ALL));
        self.at(r, ev(EV_ROUND_START, MOD_MATCH, FILTER_ALL));
        self.at(r + 1, Act::State(ST_GOAL[4]));
        self.at(r + 1, Act::Flag(VAR_TUNNEL_DOORS, 1));
        self.at(r + 2, Act::State(ST_GOAL[5]));
        self.at(r + 2, Act::Flag(VAR_ROUND_BEGUN, 1));
        self.at(r + 3, Act::State(ST_GOAL[6]));
        self.at(r + 4, Act::State(ST_GOAL[7]));
        self.at(r + 4, Act::Countdown(HOLD_SECS));
        let e = r + 4 + (HOLD_SECS * frame_hz() as f32) as u64;
        self.at(e, Act::State(ST_PRE_LAUNCH_ENTER));
        self.at(e, ev(EV_RESTART_DISC, MOD_MATCH, FILTER_ALL));
        self.schedule_launch(e + 1, (EV_LIGHT_WHITE, EV_FX_WHITE));
    }

    /// pre_launch: the 15 s count in the tubes (round_start events already
    /// sent by the caller), then play. Native restates the disc reset and its
    /// white FX every frame of this window, which holds the disc in place.
    fn schedule_launch(&mut self, l: u64, fx: (u64, u64)) {
        let ev = |s, m, fl| Act::Event(s, m, fl);
        self.at(l, Act::Phase(Phase::Launch));
        self.at(l, Act::State(ST_ROUND_START));
        let secs = if self.private { self.rules.catapult_secs() } else { self.public().launch_secs };
        self.at(l, Act::Countdown(secs));
        self.at(l, Act::LaunchFx(Some(fx)));
        // Count over: scoring on, launch gates open, main loop, play.
        let p = l + (secs * frame_hz() as f32) as u64;
        self.at(p, Act::LaunchFx(None));
        self.at(p, Act::Live);
        self.at(p, ev(EV_ENABLE_SCORING, MOD_MATCH, FILTER_ALL));
        self.at(p + 1, Act::Flag(VAR_LAUNCH_GATES, 1));
        self.at(p + 1, ev(EV_NEW_ROUND_STARTED, MOD_MATCH, FILTER_ALL));
        self.at(p + 2, Act::State(ST_MAIN_LOOP_ENTER));
        self.at(p + 2, Act::Flag(VAR_NOT_PLAYING, 0));
        self.at(p + 2, Act::Phase(Phase::Playing));
        self.at(p + 3, Act::State(ST_PLAYING));
        self.at(p + 3, Act::ArmGoals);
        // Native: "Teams have cleared the launchers!" 2 s into play.
        self.at(p + 2 + 2 * frame_hz(), ev(EV_ANNOUNCER_LAUNCHERS_CLEARED, MOD_ANNOUNCER, FILTER_ALL_ALT));
    }

    /// A goal, as the recorded native game sequenced it: score events and
    /// point_score with the gates shut, a 15 s celebration, then the same
    /// round_start walk and 4.5 s count as a fresh round, then relaunch.
    fn goal(&mut self, g: u64, blue_scored: bool, points: u32) {
        let ev = |s| Act::Event(s, MOD_MATCH, FILTER_ALL);
        let ev13 = |s, m| Act::Event(s, m, FILTER_ALL_ALT);
        self.goals_armed = false;
        self.phase = Phase::Goal;
        if blue_scored {
            self.blue += points;
        } else {
            self.red += points;
        }
        // Native: the first event names the scoring team (it picks the
        // celebration); ours always sent blue's, so orange got blue's.
        let goal_a = if blue_scored { EV_GOAL_A } else { EV_GOAL_A_ORANGE };
        for _ in 0..2 {
            self.at(g, ev13(goal_a, MOD_MATCH));
            self.at(g, ev13(EV_GOAL_B, MOD_MATCH));
        }
        self.at(g, ev(EV_GAME_SCORE));
        self.at(g, Act::State(ST_GOAL[0]));
        self.at(g, Act::Flag(VAR_LAUNCH_GATES, 0));
        self.at(g + 1, Act::State(ST_GOAL[1]));
        self.at(g + 1, Act::Flag(VAR_HOLD, 1));
        let celebrate = self.celebration_secs();
        self.at(g + 1, Act::Countdown(celebrate));
        // Native (mp_announcer_server_state, nevt_game_score): one line at
        // random from the points' table.
        let call = match self.next_goal_call.take() {
            Some(c) if !self.said_lately(c, self.tick) => c,
            _ => self.fresh(|| super::announcer::pick(super::announcer::goal_table(points))),
        };
        self.shot_due = None;
        self.last_call = g;
        self.at(g + 1, ev13(call, MOD_ANNOUNCER));
        let c = g + 1 + (celebrate * frame_hz() as f32) as u64;
        self.at(c, Act::State(ST_GOAL[2]));
        self.at(c, ev(EV_ROUND_RESTART));
        self.at(c + 1, Act::State(ST_GOAL[3]));
        self.at(c + 1, ev(EV_DISABLE_LOCAL_DISC));
        self.at(c + 1, ev(EV_ROUND_START));
        self.at(c + 2, Act::State(ST_GOAL[4]));
        self.at(c + 2, Act::Event(EV_REALLY_RESTART, u64::MAX, FILTER_ALL));
        self.at(c + 3, Act::State(ST_GOAL[5]));
        self.at(c + 4, Act::State(ST_GOAL[6]));
        self.at(c + 4, Act::Flag(VAR_DISC_SPAWN, if blue_scored { 1 } else { 0 }));
        self.at(c + 5, Act::State(ST_GOAL[7]));
        self.at(c + 5, Act::Countdown(HOLD_SECS));
        let e = c + 5 + (HOLD_SECS * frame_hz() as f32) as u64;
        self.at(e - frame_hz() / 2, Act::Flag(VAR_HOLD, 0));
        self.at(e, Act::State(ST_PRE_LAUNCH_ENTER));
        self.at(e, ev(EV_RESTART_DISC));
        // The disc goes to the team that conceded, lit in its colour
        // (native: orange after blue scored, blue after orange scored).
        let fx = if blue_scored { (EV_LIGHT_ORANGE, EV_FX_ORANGE) } else { (EV_LIGHT_BLUE, EV_FX_BLUE) };
        self.schedule_launch(e + 1, fx);
    }

    /// After a goal: the score celebration before the team-room walk. In a
    /// private match it is the respawn time rule.
    fn celebration_secs(&self) -> f32 {
        if self.private { self.rules.respawn_secs().max(1.0) } else { self.public().launch_secs }
    }

    /// The round counter var (the HUD shows it + 1): the rounds played.
    /// Overtime leaves it alone, public and private (native 2026-12-08/09:
    /// 0 through OT 2); the overtime round is its own var, `VAR_OT_ROUND`.
    fn round_counter(&self) -> u32 {
        self.rounds_played
    }

    /// Frame a goal scheduled at `g` hands over to the team-room walk.
    fn celebration_end(&self, g: u64) -> u64 {
        g + 1 + (self.celebration_secs() * frame_hz() as f32) as u64
    }

    /// Time up, tied, with overtime on: sudden death, as native sequenced
    /// it in a public match (captures/netrec-pub-ot-20261119, t = time up):
    ///   0      round_over_enter, not playing, disc spawn centre, two match events
    ///   +1 fr  pre_sudden_death_enter, sudden_death_active 1, hold
    ///   +2 fr  pre_sudden_death_update, "draw" (MP_ANNOUNCER_0100?_DRAW),
    ///          clock to 2:00 (stopped)
    ///   +3 fr  sudden_death_new_round_enter, +4 fr its update, 5 s
    ///          (native public 2026-12-09 and private 2026-12-08 alike; the
    ///          launch gates stay open until the walk)
    ///   +5 s   round restart + round start, gates shut, transition_to_launch
    ///          (team-room cue, again 3 s later), 4.5 s count, hold off at 4 s
    ///   +9.5 s pre_launch, "overtime round N" (MP_ANNOUNCER_OT_ROUND_N)
    ///   +10.5 s disc restart, round_start, the usual 15 s launch, play.
    /// The next goal wins (`end_round` then goes through post_sudden_death).
    /// A scoreless overtime round (its own 2:00 clock, private too) goes
    /// again (native private 2026-12-08, t = time up): round_over_enter,
    /// not playing, the sudden death call; +1 fr sudden_death_new_round with
    /// the overtime round var, hold; +2 fr its update, the clock back to
    /// 2:00, 5 s; then the same walk and "overtime round N". No
    /// pre_sudden_death or draw the second time. The overtime round var
    /// is 1, 2, ... from sudden_death_new_round_enter, 0 again after.
    fn start_sudden_death(&mut self, f: u64) {
        let rules = self.public();
        let ev = |s| Act::Event(s, MOD_MATCH, FILTER_ALL);
        let say = |s| Act::Event(s, MOD_ANNOUNCER, FILTER_ALL_ALT);
        self.schedule.clear();
        self.soon.clear();
        let again = std::mem::replace(&mut self.overtime, true);
        self.ot_rounds += 1;
        self.round_live = true;
        self.goals_armed = false;
        self.phase = Phase::Goal;
        // Whoever holds the disc drops it; the server brings it to centre.
        self.take_disc();
        self.disc_owner = u32::MAX;
        self.holder_state = None;
        self.tracker.reset();
        // The clock shows 2:00 (stopped) until the overtime round's launch.
        self.clock = rules.sd_round_secs;
        self.round_clock = self.clock;
        self.at(f, Act::State(ST_MATCH_END[0]));
        self.at(f, Act::Flag(VAR_NOT_PLAYING, 1));
        // The disc spawns at centre; the walk below takes it there.
        self.at(f, Act::Flag(VAR_DISC_SPAWN, 2));
        let n = if again {
            self.at(f, ev(EV_SD_CALLED));
            f
        } else {
            for e in EV_SD_ROUND_OVER {
                self.at(f, ev(e));
            }
            self.at(f + 1, Act::State(ST_PRE_SUDDEN_DEATH[0]));
            self.at(f + 1, Act::Flag(VAR_SUDDEN_DEATH, 1));
            self.at(f + 1, Act::Flag(VAR_HOLD, 1));
            self.at(f + 1, ev(EV_SD_ENTER));
            self.at(f + 2, Act::State(ST_PRE_SUDDEN_DEATH[1]));
            let draw = ["A", "B", "C", "D", "E", "F"][rand::random::<usize>() % 6];
            self.at(f + 2, say(crate::sns::symbol(&format!("MP_ANNOUNCER_0100{draw}_DRAW"))));
            self.at(f + 2, ev(EV_SD_CALLED));
            f + 2
        };
        self.at(n + 1, Act::State(ST_SD_NEW_ROUND[0]));
        self.at(n + 1, Act::Var(VAR_OT_ROUND, Val::Lo32(self.ot_rounds)));
        if again {
            self.at(n + 1, Act::Flag(VAR_HOLD, 1));
        }
        self.at(n + 2, Act::State(ST_SD_NEW_ROUND[1]));
        self.at(n + 2, Act::Countdown(SD_NEW_ROUND_SECS));
        // Then everyone goes back to the launchers, as after a goal.
        let c = n + 2 + (SD_NEW_ROUND_SECS * frame_hz() as f32) as u64;
        self.at(c, ev(EV_ROUND_RESTART));
        self.at(c, ev(EV_ROUND_START));
        self.at(c + 1, Act::Flag(VAR_LAUNCH_GATES, 0));
        self.at(c + 2, Act::State(ST_GOAL[6])); // transition_to_launch_enter
        self.at(c + 2, Act::Event(EV_REALLY_RESTART, u64::MAX, FILTER_ALL));
        // A frame later, or clients only ever see the update (native too).
        self.at(c + 3, Act::State(ST_GOAL[7])); // transition_to_launch_update
        self.at(c + 3, Act::Countdown(HOLD_SECS));
        self.at(c + 2 + 3 * frame_hz(), Act::Event(EV_REALLY_RESTART, u64::MAX, FILTER_ALL));
        let e = c + 2 + (HOLD_SECS * frame_hz() as f32) as u64;
        self.at(e - frame_hz() / 2, Act::Flag(VAR_HOLD, 0));
        self.at(e, Act::State(ST_PRE_LAUNCH_ENTER));
        let n = self.ot_rounds.clamp(1, 15);
        self.at(e, say(crate::sns::symbol(&format!("MP_ANNOUNCER_OT_ROUND_{n}"))));
        let l = e + frame_hz();
        self.at(l, ev(EV_RESTART_DISC));
        self.schedule_launch(l, (EV_LIGHT_WHITE, EV_FX_WHITE));
    }

    /// After the overtime goal's celebration: native's goal tail
    /// (states 2-3, restart B), then post_sudden_death with
    /// sudden_death_active off, then whatever ends the round. Returns the
    /// frame that comes next.
    fn leave_sudden_death(&mut self, f: u64) -> u64 {
        self.at(f, Act::State(ST_GOAL[2]));
        self.at(f, Act::State(ST_GOAL[3]));
        self.at(f, Act::Event(EV_RESTART_B, MOD_MATCH, FILTER_ALL));
        self.at(f + 1, Act::State(ST_POST_SUDDEN_DEATH[0]));
        self.at(f + 2, Act::State(ST_POST_SUDDEN_DEATH[1]));
        self.at(f + 2, Act::Flag(VAR_SUDDEN_DEATH, 0));
        self.at(f + 2, Act::Var(VAR_OT_ROUND, Val::Lo32(0)));
        f + 3
    }

    /// A private round ended (time up, mercy or an overtime goal): credit the
    /// winner, then the next round, or the match end once it is decided.
    fn end_round(&mut self, f: u64, mercy: bool) {
        self.round_live = false;
        let was_overtime = std::mem::replace(&mut self.overtime, false);
        self.ot_rounds = 0;
        if !was_overtime {
            self.set_flag(VAR_SUDDEN_DEATH, 0);
        }
        match self.blue.cmp(&self.red) {
            std::cmp::Ordering::Greater => self.blue_rounds += 1,
            std::cmp::Ordering::Less => self.red_rounds += 1,
            std::cmp::Ordering::Equal => {}
        }
        // Native: with a round count of 2, one round won ended the match.
        let need = self.total_rounds.div_ceil(2).max(1);
        let majority = self.rules.best_of() && (self.blue_rounds >= need || self.red_rounds >= need);
        let decided = majority || self.rounds_played + 1 >= self.total_rounds;
        self.set_flag(VAR_MERCY_WIN, u8::from(mercy));
        // Out of overtime: native's post_sudden_death comes first.
        let start = if was_overtime { f + 3 } else { f };
        if decided {
            // The round counter (the HUD shows it + 1) stays on the last
            // round: "round 2 of 2", not "3 of 2".
            self.end_match(start);
        } else {
            self.rounds_played += 1;
            self.next_round(start);
        }
        if was_overtime {
            self.leave_sudden_death(f);
        }
    }

    /// Between rounds: round_over, then the same team-room walk a goal uses,
    /// with the disc on the spawn the rules give, and a fresh launch.
    fn next_round(&mut self, f: u64) {
        let ev = |s| Act::Event(s, MOD_MATCH, FILTER_ALL);
        self.schedule.clear();
        self.goals_armed = false;
        self.phase = Phase::Goal;
        // The disc stays where the round ended (in the goal after a mercy
        // or overtime goal; free at time up) until the next round's walk
        // takes it to spawn.
        self.end_disc();
        self.at(f, Act::State(ST_MATCH_END[0]));
        self.at(f, ev(EV_ROUND_OVER));
        self.at(f, Act::Flag(VAR_LAUNCH_GATES, 0));
        self.announce_result(f, self.blue.cmp(&self.red), false);
        self.at(f + 1, Act::State(ST_MATCH_END[1]));
        self.at(f + 1, Act::Flag(VAR_HOLD, 1));
        self.at(f + 1, Act::Countdown(ROUND_OVER_SECS));
        let r = f + 1 + (ROUND_OVER_SECS as u64) * frame_hz();
        // Back to the team rooms with the tunnel doors shut, then the same
        // start sequence the match began with: start_launch, round_begun
        // cleared, the ROUND WAIT TIME count, doors open, pre_launch.
        self.at(r, Act::NewRound);
        self.at(r, Act::Flag(VAR_TUNNEL_DOORS, 0));
        self.at(r, Act::Var(VAR_START_LAUNCHED, Val::Lo8(0)));
        self.at(r, Act::Flag(VAR_DISC_SPAWN, rules::disc_spawn(self.rules.v[rules::ROW_DISC_SPAWN])));
        for s in [EV_ROUND_RESTART, EV_RESTART_GOALS] {
            self.at(r, ev(s));
        }
        self.at(r, Act::Event(EV_REALLY_RESTART, u64::MAX, FILTER_ALL));
        self.at(r + 1, Act::Flag(VAR_HOLD, 0));
        let l = r + 1;
        self.at(l, ev(EV_START_LAUNCH));
        self.at(l, Act::Var(VAR_START_LAUNCHED, Val::Lo8(1)));
        self.at(l, ev(EV_DISABLE_LOCAL_DISC));
        self.at(l, ev(EV_ROUND_START));
        self.at(l + 1, Act::State(ST_GOAL[4]));
        self.at(l + 1, Act::Flag(VAR_ROUND_BEGUN, 0));
        self.at(l + 1, Act::Flag(VAR_LAUNCH_GATES, 0));
        self.at(l + 2, Act::State(ST_GOAL[5]));
        // ROUND WAIT TIME: the count in the team rooms before the launch.
        let secs = self.rules.start_count();
        self.at(l + 2, Act::Countdown(secs));
        let e = l + 2 + (secs * frame_hz() as f32) as u64;
        self.at(e, Act::Phase(Phase::Launch));
        self.at(e, Act::State(ST_GOAL[6]));
        self.at(e, Act::Flag(VAR_TUNNEL_DOORS, 1));
        self.at(e + 1, Act::State(ST_GOAL[7]));
        self.at(e + 1, Act::Flag(VAR_ROUND_BEGUN, 1));
        self.at(e + 2, Act::State(ST_PRE_LAUNCH_ENTER));
        self.at(e + 2, ev(EV_RESTART_DISC));
        self.schedule_launch(e + 3, (EV_LIGHT_WHITE, EV_FX_WHITE));
    }

    /// Native, after round_over_enter: "That wraps up the round..." at
    /// 2.5 s, then the winner (or a draw) at 4.5 s. The match's end (mercy
    /// too) has a match-over line in the first's place; the winner's line is
    /// any of the team's.
    fn announce_result(&mut self, f: u64, blue_vs_orange: std::cmp::Ordering, match_over: bool) {
        use super::announcer as an;
        let say = |s| Act::Event(s, MOD_ANNOUNCER, FILTER_ALL_ALT);
        let first = if match_over { an::pick_cue(&[&an::MATCH_OVER]) } else { EV_ANNOUNCER_ROUND_OVER };
        self.at(f + frame_hz() * 5 / 2, say(first));
        self.at(f + frame_hz() * 9 / 2, say(an::result(blue_vs_orange)));
    }

    fn end_match(&mut self, f: u64) {
        self.schedule.clear();
        self.goals_armed = false;
        self.round_live = false;
        self.phase = Phase::Over;
        self.awards_due = true;
        // The disc stays where the match ended (in the goal after the
        // deciding goal; free at time up); the spawn flag below only matters
        // for a restart.
        self.end_disc();
        let ev = |s| Act::Event(s, MOD_MATCH, FILTER_ALL);
        let hold = 15 * frame_hz();
        let steps = [0, 1, hold, hold + 3 * frame_hz(), hold + 13 * frame_hz(), hold + 13 * frame_hz() + 1, hold + 28 * frame_hz()];
        let winner = if self.blue >= self.red { VAR_BLUE_ROUND_SCORE } else { VAR_RED_ROUND_SCORE };
        let result = if self.private && self.blue_rounds != self.red_rounds {
            self.blue_rounds.cmp(&self.red_rounds)
        } else {
            self.blue.cmp(&self.red)
        };
        self.announce_result(f, result, true);
        self.at(f, Act::Flag(VAR_END_DOORS, 1));
        self.at(f, Act::Flag(VAR_DISC_SPAWN, 2));
        self.at(f, Act::Flag(VAR_NOT_PLAYING, 1));
        self.at(f, Act::Flag(winner, 1));
        self.at(f, Act::Flag(VAR_LAUNCH_GATES, 0));
        self.at(f + 1, Act::Flag(VAR_HOLD, 1));
        self.at(f + 1, Act::Countdown(15.0));
        self.at(f + hold, Act::Flag(VAR_CELEBRATION, 1));
        self.at(f + hold + 3 * frame_hz(), Act::Countdown(10.0));
        self.at(f + hold + 3 * frame_hz() + 3, Act::Flag(VAR_POST_MATCH, 1));
        self.at(f + hold + 13 * frame_hz() + 1, Act::Countdown(15.0));
        for (i, (at, st)) in steps.iter().zip(ST_MATCH_END).enumerate() {
            // A private match stays in personal stats (its podium up, the
            // count running on below zero) until Lobby is pressed (native
            // 2026-12-08: 40 s on); ours moved on at 43 s and the podium went.
            if i == 6 && self.private {
                break;
            }
            self.at(f + at, Act::State(st));
            if i == 6 {
                self.at(f + at, Act::Flag(VAR_POST_MATCH, 0));
            }
            let e = match i {
                0 => Some(EV_MATCH_OVER),
                2 => Some(EV_TELEPORT_CELEBRATION),
                4 => Some(EV_PERSONAL_STATS),
                // Private matches stay until Rematch or Lobby is pressed.
                6 if !self.private => Some(EV_RETURN_TO_LOBBY),
                _ => None,
            };
            if let Some(e) = e {
                // The return to the lobby goes a second before the count
                // ends (42 s on, not 43 s): the games start back sooner.
                let at = if e == EV_RETURN_TO_LOBBY { *at - RETURN_EARLY * frame_hz() } else { *at };
                self.at(f + at, ev(e));
            }
        }
    }

    fn set_flag(&mut self, h: u64, v: u8) {
        match self.flags.iter_mut().find(|(k, _)| *k == h) {
            Some(e) => e.1 = v,
            None => self.flags.push((h, v)),
        }
    }
}

/// How long a game that asked for its gear tables waits for VeilNet's hello
/// (sent every 2 s) before it gets the stock tables.
const BALANCE_WAIT: Duration = Duration::from_millis(2500);

// ── Session ────────────────────────────────────────────────────────────────

pub struct SessionInfo {
    pub lobby: Uuid,
    pub mode: u64,
    pub level: u64,
}

impl SessionInfo {
    /// The level whose captured data and rules the session runs on: the
    /// level itself when this server knows it, else its game type's usual
    /// map. Clients still load [`Self::level`], so the server hosts any level
    /// a backend asks for, as it does the stock maps.
    pub fn data(&self) -> u64 {
        data_level(self.mode, self.level)
    }
}

/// See [`SessionInfo::data`].
pub fn data_level(mode: u64, level: u64) -> u64 {
    let c = captured();
    let known = level == LEVEL_SOCIAL
        || level == LEVEL_ARENA
        || super::combat::LEVELS.contains(&level)
        || c.ids.iter().any(|(l, _)| *l == level)
        || c.baselines.iter().any(|(l, _)| *l == level);
    let is = |names: &[&str]| names.iter().any(|n| crate::sns::symbol(n) == mode);
    if known {
        level
    } else if is(&["echo_combat", "echo_combat_private", "echo_combat_tournament"]) {
        super::combat::LEVELS[0]
    } else if is(&["echo_arena", "echo_arena_private", "echo_arena_tournament", "echo_arena_public_ai", "echo_arena_practice", "mpl_tutorial_arena"]) {
        LEVEL_ARENA
    } else {
        LEVEL_SOCIAL
    }
}

pub struct Session {
    pub info: SessionInfo,
    social: bool,
    arena_level: bool,
    /// A combat match (Dyson, Combustion, Fission, Gauss): its round flow.
    combat: Option<super::combat::Combat>,
    combat_at: Option<Instant>,
    /// The combat vars last sent (only changes go out, plus all twice a second).
    combat_sent: HashMap<u64, u64>,
    /// The gun heat vars last sent (the lobby sends them again on a change).
    heat_sent: Vec<(u64, u64)>,
    /// Arena match vars: each one's last value and the frame it changed.
    arena_changed: HashMap<u64, (u64, u64)>,
    /// The arena's cheat checks (logged only).
    arena_checks: super::arena_checks::ArenaChecks,
    /// Games VeilNet showed have EchoCombat.
    ec_clients: HashSet<SocketAddr>,
    /// Games that speak VeilNet over their game connection (msg::VEILNET):
    /// VeilNet's answers to them go that way, never as raw packets.
    veil_bcast: HashSet<SocketAddr>,
    /// VeilNet packets that came over game connections, for the engine loop.
    pub veil_inbox: Vec<(SocketAddr, u8, u32)>,
    /// Games given the stock gear tables (no EchoCombat seen yet): they get
    /// EchoCombat's if it shows up later.
    stock_balance: HashSet<SocketAddr>,
    /// Games that asked for the gear tables before VeilNet showed whether they
    /// have EchoCombat: answered when it does, or with the stock tables at the
    /// deadline. (Answering stock at once left EchoCombat games that VeilNet
    /// showed a moment later on the stock tables: the game kept the first
    /// ones it loaded, and its EchoCombat guns and gear went missing.)
    balance_wait: HashMap<SocketAddr, Instant>,
    /// Players who left this match, by platform id (rejoins).
    departed: HashMap<[u64; 2], Departed>,
    /// Seconds since the last combat stat update.
    combat_stat_clock: f32,
    /// The capture point's holder last tick (for capture credits).
    cap_owner: Option<u8>,
    /// Who hurt whom lately (assists): victim -> (attacker, when).
    recent_hits: HashMap<SocketAddr, Vec<(SocketAddr, Instant)>>,
    /// Component handles from the IdsResponse this session sends.
    handles: Handles,
    peers: HashMap<SocketAddr, Peer>,
    pending: Vec<PendingKeys>,
    slot_gen: [u16; MAX_SLOTS],
    slot_addr: [Option<SocketAddr>; MAX_SLOTS],
    frame: u64,
    /// Last wire frame word published (120 Hz ticks of the server clock).
    wire_frame: u64,
    /// Rules frames on real time: the rate they were counted at, when that
    /// count started, the frames due at that start, and the frames run.
    /// A server loop that falls behind (Windows timers) runs the missing
    /// rules frames next time instead of slowing the match.
    rules_hz: u64,
    rules_t0: Option<Instant>,
    rules_base: u64,
    rules_done: u64,
    /// The matchmaker was told this public match takes no more players.
    join_locked: bool,
    started: Instant,
    /// The wire clock's time when it began.
    started_us: Option<u64>,
    arena: Arena,
    /// Touch (ownership) state per (object, entry): entry ids are numbered
    /// per object (the lobby's level props `b1c75c04` and `d33d44b7` both
    /// have an entry 0, one of them the disc).
    touch: HashMap<(u64, u32), TouchEntry>,
    /// Combat gear in the social lobby's combat area.
    gear: super::gear::Gear,
    /// The social lobby's loose objects (discs, toys).
    props: super::props::Props,
    /// The christmas players' own objects and scripts, on a server that has
    /// that lobby (`xmas.rs`).
    xmas_props: Option<super::props::Props>,
    /// `arena.server_disc` last frame: when the server takes the disc back
    /// (goal, match start, new round, restart) nobody owns it any more.
    server_disc_was: bool,
    /// God voice: the last voice event's sequence number.
    god_seq: u16,
    /// God voice's spectator while it speaks (see `god_voice`).
    god: Option<GodSpectator>,
    /// When god voice last spoke: everyone else's voice is held back until
    /// `GOD_HOLD` after it (see `god_borrowed`).
    god_spoke: Option<Instant>,
    /// The match replay being written (`tape`), and the disc state last sent out.
    tape: Option<TapeRec>,
    tape_disc: Option<Vec<u8>>,
    /// Per slot: the last voice sequence number sent out for it, and the
    /// offset added to its player's own numbers once god voice used it.
    voice_seq: [Option<u16>; MAX_SLOTS],
    /// The host's rules as this session last took them (`rules-reload`),
    /// and the private match defaults they gave.
    rules_gen: u64,
    /// This match's own balance changes (`game-balance`), on top of the
    /// server's: what its players' balance block also gets.
    own_balance: serde_json::Map<String, serde_json::Value>,
    private_defaults: Rules,
    /// Tests: scoring rules of their own, not the host's.
    #[cfg(test)]
    scoring_for_test: Option<super::balance::Scoring>,
    voice_off: [u16; MAX_SLOTS],
    /// Last touch request seq per (slot, object): each client counts its
    /// requests per object.
    touch_seq: HashMap<(usize, u64), u16>,
    parked_loadouts: Vec<(SocketAddr, usize)>,
    roster_dirty: bool,
    pub fleet_out: Vec<pb::Envelope>,
    pub udp_out: Vec<(SocketAddr, Vec<u8>)>,
    pub last_activity: Instant,
    pub ever_joined: bool,
    /// The backend is away: nobody can accept a player but this server.
    offline: bool,
    /// The backend is removing everyone to end the session.
    backend_ending: bool,
    /// A public match over and everyone sent back to the lobby: the session
    /// ends at this time whoever is still here, so the server goes idle and
    /// nobody (a `-lobbyid` join, the matchmaker) lands in the finished game.
    close_at: Option<Instant>,
    /// The latest a late joiner can push `close_at` to (each one used to add
    /// `LATE_JOIN_GRACE` again: spectators kept a finished match open 30 s).
    close_cap: Option<Instant>,
    /// The backend has heard the session Ended (`tell_ended_once_empty`).
    ended_told: bool,
    /// Addresses (IP only) of games that left a finished match after it sent
    /// them back to the lobby: refused if they come back. A spectator's game
    /// rejoined the same finished match within a second of leaving it, was
    /// sent back, and rejoined again (VM 2026-12-18: three times in 30 s),
    /// so the match never closed.
    sent_back: HashSet<std::net::IpAddr>,
    /// A finished public match's "return to lobby" event, as sent: anyone who
    /// joins after it gets it too, so their game goes to the lobby.
    return_ev: Option<Vec<u8>>,
    /// A player has been on a team in this match (not just spectators).
    had_players: bool,
    /// Since when only spectators have been in a match nobody has played yet.
    spectators_since: Option<Instant>,
    /// Entrants the backend server-muted (atlas's /mute-player): their voice
    /// is not relayed to anyone. Kept by entrant, so a mute can arrive before
    /// the player's connection does; a rejoin gets a new entrant id, and the
    /// backend mutes that one again.
    muted: HashSet<Uuid>,
    /// EchoCombat's map switch under way: the new level, and when the
    /// server reloads on it (the lobby says "not in game" until then).
    map_switch: Option<(u64, Instant)>,
    /// When the server last reloaded on a new map (the replication wait).
    reloaded_at: Option<Instant>,
    /// Event drive: how long relayed state is held to gather what else
    /// arrives before it goes out ahead of the next server frame (`None`:
    /// it waits for the frame, the tick drive's way).
    relay_hold: Option<Duration>,
    /// When the held relayed state goes out.
    relay_flush_at: Option<Instant>,
    /// Each player's latest relayed body and player state since the last
    /// frame, keyed by (sender, type, object), for `echo_bodies`.
    body_echo: HashMap<(SocketAddr, u64, u32, Option<bool>), (u64, Vec<u8>, u64)>,
    /// When the last server frame went out.
    last_frame_at: Option<Instant>,
    /// Social lobby: the gear show goes out again next frame (native).
    lobby_gear_show_again: bool,
    /// When everyone's pings next go out, and the link log next runs.
    pings_at: Instant,
    links_at: Instant,
    /// Frame cadence since the last link log: ticks that found no new wire
    /// frame, publishes that carried more than one, and the gaps between
    /// publishes (µs).
    frame_repeats: u32,
    frame_bursts: u32,
    frame_gaps: Vec<u32>,
}

const MAX_FRAME_GAPS: usize = 16_384;
/// Frames this far apart are a pause, not a late frame: no catch-up.
const FRAME_PAUSE: Duration = Duration::from_secs(1);

const PINGS_EVERY: Duration = Duration::from_secs(2);
const LINKS_EVERY: Duration = Duration::from_secs(30);

/// Relayed state is not sent early when the next server frame is this close:
/// the frame carries it.
const RELAY_FRAME_MARGIN: Duration = Duration::from_millis(1);
/// The pacing cap: at most one early packet per frame of the player's own
/// client (its measured send interval, within these bounds; 72 Hz until
/// measured).
const RELAY_PACE_MIN: Duration = Duration::from_millis(4);
const RELAY_PACE_MAX: Duration = Duration::from_millis(20);
const RELAY_PACE_DEFAULT: Duration = Duration::from_micros(13_889);
/// A client's frames are not exactly evenly spaced: one arriving this much
/// early still counts as its next frame (else a steady 72 Hz sender had about
/// half its state held back by microseconds).
const RELAY_PACE_SLACK: Duration = Duration::from_millis(1);

/// A map switch: the clients leave the game this long before the server
/// reloads (EchoCombat's `MAP_LEAVE_MS`: the client's VeilNet unloads its
/// map 1 s into it, while the lobby still says the server is not in game).
const MAP_LEAVE: Duration = Duration::from_secs(3);
/// After a map switch, a client that has not said it is ready for the
/// replicated vars by now gets them anyway.
const RELOAD_REPLICATION_WAIT: Duration = Duration::from_secs(30);

fn env(m: Em) -> pb::Envelope {
    pb::Envelope { cid: Uuid::new_v4().to_string(), message: Some(m) }
}

fn key32(v: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 32];
    let n = v.len().min(32);
    k[..n].copy_from_slice(&v[..n]);
    k
}

/// A save-loadout report for the backend: what the player changed here. Every
/// backend keeps the slots (and the number) a save does not name.
fn loadout_save(lobby: &str, p: &Peer, why: &str) -> Option<pb::Envelope> {
    if p.loadout_edits.is_empty() && !p.jersey_edited {
        return None;
    }
    let slot = p.slot?;
    let items: Vec<_> = p.loadout_edits.iter().map(|&(slot_type, equipped_item)| pb::LoadoutItem { slot_type, equipped_item }).collect();
    debug!(slot, entrant = %p.entrant_id, items = items.len(), why, "saving loadout to the backend");
    let instance_name = p.loadout.as_deref().and_then(msg::parse_loadout).map_or(msg::LOADOUT_UNIFIED, |l| l.instance_name);
    Some(env(Em::GameServerSaveLoadout(pb::GameServerSaveLoadoutMessage {
        lobby_session_id: lobby.to_string(),
        entrant_id: p.entrant_id.to_string(),
        loadout_slot: slot as i32,
        // -1: not changed here; nakama then keeps the number it has (0 overwrote it).
        jersey_number: p.jersey.filter(|_| p.jersey_edited).map_or(-1, |n| n as i32),
        loadout_instances: if items.is_empty() { Vec::new() } else { vec![pb::LoadoutInstance { instance_name, items }] },
        loadout_entry: None,
    })))
}

/// Native combat's stat updates: every 3 s of the match (Dyson: 103.5, 106.5, ...).
const COMBAT_STATS_EVERY: f32 = 3.0;
/// Damage this recent counts toward an assist (not recorded: native's Dyson
/// had none).
const COMBAT_ASSIST_WINDOW: Duration = Duration::from_secs(10);

/// A profile's period stat groups: `daily_YYYY_MM_DD` and `weekly_` + its
/// Monday (native on 2026-11-16, a Monday: both that date).
/// One player's arena match as a server profile update: `{"stats":{"arena":
/// {name: {"op","val","cnt"}}}}`, the shape nakama's `ArenaStatistics` reads.
fn arena_profile_delta(s: &Stats, blue: bool, result: std::cmp::Ordering) -> serde_json::Value {
    use std::cmp::Ordering::*;
    let mut st = serde_json::Map::new();
    let mut put = |k: &str, op: &str, v: serde_json::Value| {
        st.insert(k.to_string(), serde_json::json!({"op": op, "val": v, "cnt": 1}));
    };
    for (i, name) in super::stats::STAT_NAMES.iter().enumerate() {
        let n = s.v[i];
        if n == 0 {
            continue;
        }
        if i == Stat::PossessionTime as usize {
            put(name, "add", serde_json::json!(n as f64 / frame_hz() as f64));
        } else {
            put(name, "add", serde_json::json!(n));
        }
    }
    for (name, stat) in [("HighestPoints", Stat::Points), ("HighestSaves", Stat::Saves), ("HighestStuns", Stat::Stuns)] {
        if s.get(stat) > 0 {
            put(name, "max", serde_json::json!(s.get(stat)));
        }
    }
    let outcome = match (result, blue) {
        (Equal, _) => "ArenaTies",
        (Greater, true) | (Less, false) => "ArenaWins",
        _ => "ArenaLosses",
    };
    put(outcome, "add", serde_json::json!(1));
    put("GamesPlayed", "add", serde_json::json!(1));
    serde_json::json!({ "stats": { "arena": st } })
}

fn profile_periods(unix: u64) -> (String, String) {
    let days = (unix / 86_400) as i64;
    let date = |d: i64| {
        // The civil date of a day count since 1970-01-01.
        let z = d + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let dd = doy - (153 * mp + 2) / 5 + 1;
        let mm = if mp < 10 { mp + 3 } else { mp - 9 };
        let yy = yoe + era * 400 + i64::from(mm <= 2);
        format!("{yy:04}_{mm:02}_{dd:02}")
    };
    // 1970-01-01 was a Thursday: that week's Monday is 3 days before.
    let monday = days - (days + 3).rem_euclid(7);
    (format!("daily_{}", date(days)), format!("weekly_{}", date(monday)))
}

/// How long after a loadout change to save it: just enough to put the equips
/// of one quick run in one save.
const LOADOUT_SAVE_DELAY: Duration = Duration::from_millis(200);
/// The same save again, this long after the last change. The client also
/// reports each equip to nakama in its remote logs, sent in batches about
/// every 15 s, and nakama (EchoTools main, 2026-11-28) applies them over our
/// save: it guesses the slot from the item (both emotes, both decals, both
/// patterns, both tints) and resets the body decal. A save after the batch
/// that carries the last equip puts the exact loadout back; the second one
/// covers a late or split batch. nakama only takes a save while the player is
/// in our match, so these are only sent while they are here.
const LOADOUT_RESAVES: [Duration; 2] = [Duration::from_secs(20), Duration::from_secs(40)];
/// A loadout number this soon after a team change belongs to the change.
/// The social lobby's gear handles, in native's order (2026-12-08).
const LOBBY_GEAR_HANDLES: [u16; 2] = [0x47, 0x46];
const TEAM_LOADOUT_WINDOW: Duration = Duration::from_secs(2);
/// A player who comes back to the same match within this gets their team and
/// their stats back.
const REJOIN_WINDOW: Duration = Duration::from_secs(90);

/// A player who left a match, kept for `REJOIN_WINDOW`.
struct Departed {
    at: Instant,
    team: u8,
    stats: Stats,
    extra: super::stats::ArenaExtra,
    cstats: CombatStats,
}

fn swizzle(raw: [u8; 16]) -> Uuid {
    let mut b = raw;
    b[0..4].reverse();
    b[4..6].reverse();
    b[6..8].reverse();
    Uuid::from_bytes(b)
}

fn hex_str(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

/// Native originates one `SR15NetPooledActorDestroy` for every pooled actor
/// a client creates, its body bytes 40..56 of the create (measured
/// in a native 4v4). Without it pooled actors are
/// never returned to their pool.
const POOLED_DESTROY_WINDOW: std::ops::Range<usize> = 40..56;

/// The combat flow for a combat map, with the settings its clients get.
fn combat_for(level: u64) -> Option<super::combat::Combat> {
    if !super::combat::LEVELS.contains(&level) {
        return None;
    }
    let blocks = super::msg::blocks();
    let block = blocks.balance.iter().find(|(l, _)| *l == level).map(|(_, b)| b.as_slice())?;
    let name = match level {
        super::combat::LEVEL_DYSON => "mpl_combat_dyson_map_settings",
        super::combat::LEVEL_COMBUSTION => "mpl_combat_combustion_map_settings",
        super::combat::LEVEL_FISSION => "mpl_combat_fission_map_settings",
        _ => "mpl_combat_gauss_map_settings",
    };
    let settings = super::balance::document(block, name).unwrap_or_default();
    let rules = super::balance::document(block, "mp_combat_rules").unwrap_or_default();
    let components = ids_response(level, level, 0).map_or(1, |b| b.len().saturating_sub(8) / 10);
    super::combat::Combat::new(level, components, settings, rules)
}

fn u16_at(p: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([p[o], p[o + 1]])
}

/// One entry of `SR15NetTopAwardsMsg`.
struct AwardPick {
    id: u64,
    stat: u64,
    value: u64,
    slot: usize,
    handle: u32,
    team: u16,
    name: Vec<u8>,
}

/// An arena award's stat (`awards::ARENA`) for one player.
fn arena_award_value(s: &Stats, x: &super::stats::ArenaExtra, stat: &str, hz: f32) -> f32 {
    match stat {
        "stuns" => s.get(Stat::Stuns) as f32,
        "steals" => s.get(Stat::Steals) as f32,
        "assists" => s.get(Stat::Assists) as f32,
        "saves" => s.get(Stat::Saves) as f32,
        "shotsongoal" => s.get(Stat::ShotsOnGoal) as f32,
        "goals" => s.get(Stat::Goals) as f32,
        "passes" => s.get(Stat::Passes) as f32,
        "catches" => s.get(Stat::Catches) as f32,
        "interceptions" => s.get(Stat::Interceptions) as f32,
        "threepointgoals" => x.three_point_goals as f32,
        "onepointgoals" => x.dunks as f32,
        "bouncegoals" => x.bounce_goals as f32,
        "hattricks" => x.hat_tricks as f32,
        "clears" => x.clears as f32,
        "joustswon" => x.jousts_won as f32,
        "longestpossession" => x.longest_possession as f32 / hz.max(1.0),
        "highestspeed" => x.top_speed,
        _ => 0.0,
    }
}

/// `SR15NetTopAwardsMsg`: `[count u8]`, then arrays of `count`: award ids,
/// stat hashes, values (u64 each), slots (u64), handles (u32), teams (u16),
/// names (32 bytes), and a u16 each.
fn top_awards_msg(picks: &[AwardPick]) -> Vec<u8> {
    let mut m = vec![picks.len() as u8];
    for p in picks {
        m.extend_from_slice(&p.id.to_le_bytes());
    }
    for p in picks {
        m.extend_from_slice(&p.stat.to_le_bytes());
    }
    for p in picks {
        m.extend_from_slice(&p.value.to_le_bytes());
    }
    for p in picks {
        m.extend_from_slice(&(p.slot as u64).to_le_bytes());
    }
    for p in picks {
        m.extend_from_slice(&p.handle.to_le_bytes());
    }
    for p in picks {
        m.extend_from_slice(&p.team.to_le_bytes());
    }
    for p in picks {
        let mut n = [0u8; 32];
        let k = p.name.len().min(31);
        n[..k].copy_from_slice(&p.name[..k]);
        m.extend_from_slice(&n);
    }
    m.extend(std::iter::repeat_n(0u8, 2 * picks.len()));
    m
}

impl Session {
    pub fn new(info: SessionInfo, min_per_team: usize) -> Self {
        let data = info.data();
        if data != info.level {
            info!(level = %super::filter::level_name(info.level), runs_as = %super::filter::level_name(data), "a level this server has no data for: hosted with its game type's usual map's");
        }
        let social = SOCIAL_MODES.contains(&info.mode) || data == LEVEL_SOCIAL;
        let arena_level = data == LEVEL_ARENA;
        let private = arena_level && info.mode == MODE_ARENA_PRIVATE;
        let handles = ids_response(data, data, info.mode).and_then(Handles::from_ids).unwrap_or(Handles::PUBLIC_ARENA);
        let mut arena = Arena::new(min_per_team, private);
        if private && let Some(c) = baseline(data, info.mode).and_then(|b| var_raw(&b[0], VAR_COUNTDOWN)) {
            arena.countdown = f32::from_bits(c as u32);
        }
        let mut combat = combat_for(data);
        if info.mode == MODE_COMBAT_PRIVATE
            && let Some(c) = combat.as_mut()
        {
            c.set_private();
        }
        let mut gear = super::gear::Gear::new();
        if combat.is_some() {
            gear.set_match(data);
        }
        Self {
            info,
            social,
            arena_level,
            combat,
            combat_at: None,
            combat_sent: HashMap::new(),
            heat_sent: Vec::new(),
            arena_changed: HashMap::new(),
            arena_checks: Default::default(),
            ec_clients: HashSet::new(),
            veil_bcast: HashSet::new(),
            veil_inbox: Vec::new(),
            stock_balance: HashSet::new(),
            balance_wait: HashMap::new(),
            departed: HashMap::new(),
            combat_stat_clock: 0.0,
            cap_owner: None,
            recent_hits: HashMap::new(),
            handles,
            peers: HashMap::new(),
            pending: Vec::new(),
            slot_gen: [0; MAX_SLOTS],
            slot_addr: [None; MAX_SLOTS],
            frame: 0,
            wire_frame: 0,
            rules_hz: frame_hz(),
            rules_t0: None,
            rules_base: 0,
            rules_done: 0,
            join_locked: false,
            offline: false,
            backend_ending: false,
            started: Instant::now(),
            started_us: None,
            arena,
            touch: HashMap::new(),
            gear,
            props: super::props::Props::new(),
            xmas_props: (super::xmas::season() != Season::None).then(super::props::Props::christmas),
            server_disc_was: false,
            god_seq: 0,
            god: None,
            god_spoke: None,
            tape: None,
            tape_disc: None,
            voice_seq: [None; MAX_SLOTS],
            rules_gen: super::balance::generation(),
            own_balance: serde_json::Map::new(),
            private_defaults: super::msg::arena_private_rules(),
            #[cfg(test)]
            scoring_for_test: None,
            voice_off: [0; MAX_SLOTS],
            touch_seq: HashMap::new(),
            parked_loadouts: Vec::new(),
            roster_dirty: false,
            fleet_out: Vec::new(),
            udp_out: Vec::new(),
            last_activity: Instant::now(),
            ever_joined: false,
            close_at: None,
            close_cap: None,
            ended_told: false,
            sent_back: HashSet::new(),
            return_ev: None,
            had_players: false,
            spectators_since: None,
            muted: HashSet::new(),
            map_switch: None,
            reloaded_at: None,
            relay_hold: None,
            relay_flush_at: None,
            body_echo: HashMap::new(),
            last_frame_at: None,
            lobby_gear_show_again: false,
            pings_at: Instant::now() + PINGS_EVERY,
            links_at: Instant::now() + LINKS_EVERY,
            frame_repeats: 0,
            frame_bursts: 0,
            frame_gaps: Vec::new(),
        }
    }

    /// Event drive: relayed state goes out `hold` after it arrives instead
    /// of with the next server frame.
    pub fn set_relay_hold(&mut self, hold: Option<Duration>) {
        self.relay_hold = hold;
        if hold.is_none() {
            self.relay_flush_at = None;
        }
    }

    /// Mutes or unmutes the entrants' voice; returns how many changed.
    pub fn set_muted(&mut self, entrants: &[Uuid], muted: bool) -> usize {
        entrants
            .iter()
            .filter(|e| !e.is_nil())
            .filter(|e| if muted { self.muted.insert(**e) } else { self.muted.remove(*e) })
            .count()
    }

    /// Whether the peer at this address is server-muted.
    fn is_muted(&self, from: SocketAddr) -> bool {
        self.peers.get(&from).is_some_and(|p| (!self.muted.is_empty() && self.muted.contains(&p.entrant_id)) || server_muted(p.xpid))
    }

    pub fn player_count(&self) -> usize {
        self.peers.values().filter(|p| p.slot.is_some()).count()
    }

    /// Server frames this session has run (for the end-of-session log).
    pub fn frames_run(&self) -> u64 {
        self.frame
    }

    /// This session for the status page: mode, map, score and who is in it.
    pub fn status(&self) -> serde_json::Value {
        let mut players: Vec<_> = self
            .peers
            .values()
            .filter(|p| p.stage == Stage::Joined)
            .map(|p| {
                let name = p.entrant_header.as_deref().and_then(|h| h.get(60..96)).map(|n| n.split(|&b| b == 0).next().unwrap_or(&[])).unwrap_or(&[]);
                let team = match p.team {
                    TEAM_BLUE => "blue",
                    TEAM_ORANGE => "orange",
                    TEAM_SPECTATOR => "spectator",
                    TEAM_MODERATOR => "moderator",
                    _ => "social",
                };
                serde_json::json!({
                    "slot": p.slot,
                    "name": String::from_utf8_lossy(name),
                    "team": team,
                    "ping_ms": p.t.ping_us().map(|u| (u + 500) / 1000),
                    "id": p.xpid.map(|x| crate::sns::XpId { platform: x[0], account: x[1] }.token()),
                    "muted": (!self.muted.is_empty() && self.muted.contains(&p.entrant_id)) || server_muted(p.xpid),
                })
            })
            .collect();
        players.sort_by_key(|p| p["slot"].as_u64());
        let score = if let Some(c) = &self.combat {
            c.status()
        } else if !self.social && self.arena_level {
            let a = &self.arena;
            serde_json::json!({ "blue": a.blue, "orange": a.red, "clock_s": a.clock.max(0.0).round(), "phase": format!("{:?}", a.phase) })
        } else {
            serde_json::Value::Null
        };
        serde_json::json!({
            "lobby": self.info.lobby.to_string(),
            "mode": super::filter::mode_label(self.info.mode),
            "map": super::filter::level_label(self.info.level),
            "score": score,
            "players": players,
            // An arena match's rules (`rules::API_NAMES` -> value): what the
            // launcher's per-match editor starts from (`game-rule`).
            // This match's own balance changes (`game-balance`).
            "balance": self.own_balance,
            "rules": (!self.social && self.arena_level && self.combat.is_none()).then(|| {
                rules::API_NAMES.iter().zip(self.arena.rules.v.iter()).map(|(n, v)| ((*n).to_string(), serde_json::json!(v))).collect::<serde_json::Map<_, _>>()
            }),
        })
    }

    /// God voice (see `god.rs`): one Opus packet to every player, as the
    /// voice of a spectator the server adds for it (`SERVER`, in a slot
    /// nobody is in; a game plays no voice for an empty slot, 2026-12-12).
    /// Each game is told the spectator is at its own player's head (that
    /// player's own latest state, relabelled), so everyone hears it alike,
    /// wherever they are. It leaves `GOD_IDLE` after the last packet.
    pub fn god_voice(&mut self, _slot: u8, opus: &[u8]) {
        if !GOD_AS_SPECTATOR {
            self.god_borrowed(opus);
            return;
        }
        if self.god.is_none() {
            let Some(slot) = (0..MAX_SLOTS).rev().find(|s| self.slot_addr[*s].is_none()) else { return };
            // A generation of its own, as a joiner gets.
            let generation = self.slot_gen[slot] % 10;
            self.slot_gen[slot] = (generation + 1) % 10;
            let entrant = god_entrant(slot as u16, generation);
            for a in self.joined() {
                self.reliable_to(a, ENTRANT_STATE, &entrant);
            }
            let team = god_team();
            self.god = Some(GodSpectator { slot, generation, team, entrant, heard: Instant::now() });
            self.publish_owner_state();
            info!(slot, generation, team, "god voice: spectator SERVER added");
        }
        let g = self.god.as_mut().expect("set above");
        g.heard = Instant::now();
        let (slot, generation) = (g.slot as u64, g.generation);
        self.god_seq = self.god_seq.wrapping_add(1);
        let voice = super::god::voip_payload(slot as u16, generation, self.god_seq, opus);
        let key = super::god::voip_key(self.god_seq) + (slot + 1) * VOICE_SLOT_STRIDE;
        for p in self.peers.values_mut() {
            if p.stage != Stage::Joined {
                continue;
            }
            if let Some(st) = p.last_state.as_ref().filter(|s| s.len() >= 4) {
                let mut st = st.clone();
                st[0..2].copy_from_slice(&(slot as u16).to_le_bytes());
                st[2..4].copy_from_slice(&generation.to_le_bytes());
                p.t.queue_mailbox(PLAYER_STATE, GOD_STATE_KEY + slot, &st);
            }
            p.t.queue_mailbox(VOIP, key, &voice);
        }
    }

    /// God voice as every team player's voice at once. A game plays voice
    /// only from a blue or orange player's voice source, on their avatar
    /// (read from a running game, 2026-12-12: spectators, and any empty
    /// seat, have none). So it goes out from every team player's seat, and
    /// every avatar plays it: heard across the arena. Meanwhile nobody's own
    /// voice is forwarded (`on_mailbox`, `GOD_HOLD`), and their numbering
    /// carries on after it afterwards (`voice_renumber`), so their game does
    /// not skip their next words. A player hears it from the others' seats.
    fn god_borrowed(&mut self, opus: &[u8]) {
        let mut seats: Vec<usize> = self
            .peers
            .iter()
            .filter(|(a, p)| {
                p.stage == Stage::Joined && (p.team == TEAM_BLUE || p.team == TEAM_ORANGE) && !self.is_muted(**a) && heard_by_everyone(p.entrant_latest.as_deref())
            })
            .filter_map(|(_, p)| p.slot)
            .collect();
        seats.sort_unstable();
        if seats.is_empty() {
            debug!("god voice: no team player to speak from");
            return;
        }
        if self.god_spoke.is_none_or(|t| t.elapsed() >= GOD_HOLD) {
            info!(seats = ?seats, "god voice: speaking from every team player's seat; their own voice held back");
        }
        self.god_spoke = Some(Instant::now());
        let mut out: Vec<(usize, u64, Vec<u8>)> = Vec::with_capacity(seats.len());
        for &slot in &seats {
            let Some(p) = self.slot_addr[slot].and_then(|a| self.peers.get(&a)) else { continue };
            let generation = p.generation.unwrap_or(p.genidx);
            let seq = self.voice_seq[slot].map_or(0, |s| s.wrapping_add(1));
            self.voice_seq[slot] = Some(seq);
            let key = super::god::voip_key(seq) + (slot as u64 + 1) * VOICE_SLOT_STRIDE;
            out.push((slot, key, super::god::voip_payload(slot as u16, generation, seq, opus)));
        }
        for p in self.peers.values_mut() {
            if p.stage != Stage::Joined {
                continue;
            }
            for (slot, key, voice) in &out {
                if p.slot != Some(*slot) {
                    p.t.queue_mailbox(VOIP, *key, voice);
                }
            }
        }
    }

    /// A player's own voice packet, renumbered to carry on after the god
    /// voice packets sent from their seat: a game skips a packet numbered
    /// below the last it played. `None`: unchanged (god voice never used
    /// this seat). Returns the new number and packet.
    fn voice_renumber(&mut self, slot: usize, d: &[u8]) -> Option<(u16, Vec<u8>)> {
        if slot >= MAX_SLOTS || d.len() < 6 {
            return None;
        }
        let own = u16::from_le_bytes([d[4], d[5]]);
        let Some(last) = self.voice_seq[slot] else {
            // Not borrowed yet: only the last number is kept.
            self.voice_seq[slot] = Some(own);
            return None;
        };
        let mut seq = own.wrapping_add(self.voice_off[slot]);
        // At or behind what went out last (god voice sent from here since):
        // the offset moves this player's numbers on past it.
        if seq.wrapping_sub(last) == 0 || seq.wrapping_sub(last) >= 0x8000 {
            seq = last.wrapping_add(1);
            self.voice_off[slot] = seq.wrapping_sub(own);
        }
        self.voice_seq[slot] = Some(seq);
        if self.voice_off[slot] == 0 {
            return None;
        }
        let mut r = d.to_vec();
        r[4..6].copy_from_slice(&seq.to_le_bytes());
        Some((seq, r))
    }

    /// The god voice spectator leaves once nothing was sent for `GOD_IDLE`.
    fn god_expire(&mut self) {
        let Some(g) = self.god.as_ref().filter(|g| g.heard.elapsed() >= GOD_IDLE) else { return };
        let slot = g.slot;
        self.god = None;
        let mut removed = [0u8; 16];
        removed[..8].copy_from_slice(&(slot as u64).to_le_bytes());
        removed[8..].copy_from_slice(&8u64.to_le_bytes());
        for a in self.joined() {
            self.reliable_to(a, ENTRANT_REMOVED, &removed);
        }
        for p in self.peers.values_mut() {
            p.last_state = None;
        }
        self.roster_dirty = true;
        info!(slot, "god voice: spectator SERVER left");
    }

    pub fn peer_count(&self) -> usize {
        self.peers.len()
    }

    fn now_us(&self) -> u64 {
        clock_us()
    }

    /// Keys for an entrant the backend placed here.
    pub fn add_keys(&mut self, s: &pb::SnsLobbySessionSuccessV5Message) {
        let crypto = SessionCrypto {
            out_flags: s.server_encoder_flags,
            out_aes: key32(&s.server_enc_key),
            out_mac: key32(&s.server_mac_key),
            out_rnd: key32(&s.server_random_key),
            out_seq: s.server_sequence_id & 0x7fff_ffff_ffff_ffff,
            in_flags: s.client_encoder_flags,
            in_aes: key32(&s.client_enc_key),
            in_mac: key32(&s.client_mac_key),
            in_rnd: key32(&s.client_random_key),
            in_seq: s.client_sequence_id & 0x7fff_ffff_ffff_ffff,
        };
        self.pending.retain(|p| p.created.elapsed() < Duration::from_secs(120));
        self.pending.push(PendingKeys { crypto, created: Instant::now() });
        self.last_activity = Instant::now();
    }

    // ── Inbound ────────────────────────────────────────────────────────────

    /// EchoCombat said this player used NEUTRON (VeilNet `P`).
    pub fn point_token(&mut self, from: SocketAddr) {
        self.gear.point_token(from, Instant::now());
    }

    /// Whether `from` is a player whose packets proved its session keys.
    pub fn has_peer(&self, from: SocketAddr) -> bool {
        self.peers.contains_key(&from)
    }

    /// The player a VeilNet packet from `from` belongs to: the one at that
    /// address, else the only player at that IP. A player's router can give
    /// its game connection a different port from its VeilNet packets
    /// (Vibinator 2026-12-10: game from :1024, VeilNet still :6794); taken for
    /// a stranger, it was sent the stock gear tables (no extra tac mods, no
    /// drone).
    pub fn veil_peer(&self, from: SocketAddr) -> Option<SocketAddr> {
        if self.peers.contains_key(&from) {
            return Some(from);
        }
        let mut same_ip = self.peers.keys().filter(|a| a.ip() == from.ip());
        match (same_ip.next(), same_ip.next()) {
            (Some(a), None) => Some(*a),
            _ => None,
        }
    }

    pub fn on_packet(&mut self, from: SocketAddr, data: &[u8]) {
        if !self.peers.contains_key(&from) {
            // Claim: whichever pending key set MACs this packet is this peer's.
            let Some(i) = self.pending.iter().position(|p| mac_matches(p.crypto.in_flags, &p.crypto.in_mac, data)) else {
                return;
            };
            let keys = self.pending.swap_remove(i);
            debug!(%from, "peer claimed its session keys");
            let mut p = Peer::new(Transport::new(&keys.crypto));
            // Until its game says (`veilnet::LOBBY_IN`, while the lobby loads).
            p.xmas = super::xmas::season() == Season::All;
            self.peers.insert(from, p);
        }
        let Some(peer) = self.peers.get_mut(&from) else { return };
        let Some(rx) = peer.t.receive(data) else { return };
        peer.last_seen = Instant::now();
        self.last_activity = Instant::now();
        for m in rx.reliable {
            self.on_message(from, m, true);
        }
        self.pace_mailbox(from, rx.mailbox, Instant::now());
    }

    /// One state packet from a player: handled now, or, if its pose came
    /// sooner after the last than `CLUMP_FRACTION` of their usual pose gap (a
    /// clump after a stall), held until `PACE_FRACTION` of it
    /// (`release_paced`). Everything the server does with a player's states,
    /// relaying them included, then sees them in order and evenly spaced.
    ///
    /// Only poses are timed. A game sends two packets a frame: its ping
    /// echoes, then 1-3 ms later its body and pose (every client recording).
    /// Timed by packet, the second was taken for a clump each frame, and at
    /// two holds a frame the wait grew to `PACE_MAX`, went back to nothing
    /// and grew again: punches, blocks and movement up to 0.1 s late for
    /// everyone else, the steadier the connection the worse.
    fn pace_mailbox(&mut self, from: SocketAddr, msgs: Vec<DecodedMessage>, now: Instant) {
        if msgs.is_empty() {
            return;
        }
        let Some(p) = self.peers.get_mut(&from) else { return };
        let pose = msgs.iter().any(|m| m.type_ == PLAYER_STATE);
        if pose && let Some(prev) = p.pose_in.replace(now) {
            if p.pose_gaps.len() >= POSE_GAPS {
                p.pose_gaps.pop_front();
            }
            p.pose_gaps.push_back(now.saturating_duration_since(prev).as_micros().min(u128::from(u32::MAX)) as u32);
        }
        // A new act (a block, a pull) waits for nothing, clump or not.
        let act = msgs.iter().filter(|m| m.type_ == PLAYER_STATE).find_map(|m| pose_act(&m.data));
        let acted = act.is_some_and(|a| p.act_in.replace(a).is_some_and(|b| b != a));
        if acted {
            for f in &mut p.paced {
                f.at = now;
            }
            self.release_paced(now);
        }
        let Some(p) = self.peers.get_mut(&from) else { return };
        let at = if p.stage != Stage::Joined || acted {
            now
        } else if !pose {
            // With whatever it came behind, so nothing overtakes.
            p.paced.back().map_or(now, |f| f.at.max(now))
        } else if p.pose_gaps.len() < POSE_GAPS_MIN {
            now
        } else {
            let mut g: Vec<u32> = p.pose_gaps.iter().copied().collect();
            g.sort_unstable();
            let gap = Duration::from_micros(u64::from(g[g.len() / 2]));
            let steady = p.paced.is_empty() && p.paced_last.is_none_or(|t| now.saturating_duration_since(t) >= gap.mul_f32(CLUMP_FRACTION));
            let after = p.paced.back().map(|f| f.at).or(p.paced_last);
            if steady { now } else { after.map_or(now, |t| (t + gap.mul_f32(PACE_FRACTION)).max(now)) }
        };
        if at <= now && p.paced.is_empty() {
            if pose {
                p.paced_last = Some(now);
            }
            for m in msgs {
                self.on_message(from, m, false);
            }
            return;
        }
        p.paced.push_back(PacedFrame { at, came: now, msgs });
        if at - now > PACE_MAX {
            // Too far behind: everything waiting goes now, in order.
            for f in &mut p.paced {
                f.at = now;
            }
            self.release_paced(now);
        }
    }

    /// Paced state frames whose time has come (`pace_mailbox`).
    fn release_paced(&mut self, now: Instant) {
        let mut due = Vec::new();
        for (a, p) in self.peers.iter_mut() {
            while p.paced.front().is_some_and(|f| f.at <= now) {
                let f = p.paced.pop_front().expect("front");
                p.paced_last = Some(f.at);
                p.paced_n += 1;
                p.paced_ms += now.saturating_duration_since(f.came).as_millis() as u64;
                due.push((*a, f.msgs));
            }
        }
        for (from, msgs) in due {
            for m in msgs {
                self.on_message(from, m, false);
            }
        }
    }

    fn reliable_to(&mut self, to: SocketAddr, ty: u64, data: &[u8]) {
        if let Some(p) = self.peers.get_mut(&to) {
            p.t.queue_reliable(ty, data);
        }
    }

    /// Does this game take VeilNet over its game connection?
    pub fn veil_over_game(&self, to: SocketAddr) -> bool {
        self.veil_bcast.contains(&to) && self.peers.contains_key(&to)
    }

    /// A VeilNet packet to a game over its game connection.
    pub fn veil_send(&mut self, to: SocketAddr, d: &[u8]) {
        self.reliable_to(to, VEILNET, d);
    }

    /// Everyone in the match (players and spectators).
    pub fn peer_addrs(&self) -> Vec<SocketAddr> {
        self.peers.keys().copied().collect()
    }

    /// VeilNet showed this game has EchoCombat. Given the stock tables
    /// before that: EchoCombat's now.
    /// True the first time (the player was not known to have it).
    pub fn mark_echocombat(&mut self, addr: SocketAddr) -> bool {
        if !self.ec_clients.insert(addr) {
            return false;
        }
        if self.balance_wait.remove(&addr).is_some() {
            debug!(%addr, "EchoCombat seen while its game waited: its gear tables");
            self.send_balance(addr);
            return true;
        }
        if !self.stock_balance.remove(&addr) {
            return true;
        }
        let data = self.info.data();
        let blocks = super::msg::blocks();
        if let Some((_, body)) = blocks.balance.iter().find(|(l, _)| *l == data) {
            debug!(%addr, "EchoCombat seen: its gear tables");
            self.reliable_to(addr, BALANCE_UPDATE, body);
        }
        true
    }

    /// The gear tables for this game: EchoCombat's if VeilNet showed it has
    /// EchoCombat (or the server has none), else the stock ones.
    fn send_balance(&mut self, to: SocketAddr) {
        self.balance_wait.remove(&to);
        let stock = super::balance::echocombat_base() && !self.ec_clients.contains(&to);
        let all = super::msg::blocks();
        let blocks = if stock { &all.balance_stock } else { &all.balance };
        let data = self.info.data();
        match blocks.iter().find(|(l, _)| *l == data) {
            Some((_, body)) => {
                let body = match super::balance::overlay(body, &self.own_balance) {
                    Ok(b) => b,
                    Err(e) => {
                        warn!(error = %e, "this match's own balance not applied; sending the server's");
                        body.clone()
                    }
                };
                self.reliable_to(to, BALANCE_UPDATE, &body);
                if stock {
                    debug!(%to, "no EchoCombat seen: stock gear tables");
                    self.stock_balance.insert(to);
                }
            }
            None => warn!(level = format_args!("{:#018x}", self.info.level), "no balance settings for this level; client will wait"),
        }
    }

    pub fn joined_addrs(&self) -> Vec<SocketAddr> {
        self.joined()
    }

    fn joined(&self) -> Vec<SocketAddr> {
        self.peers.iter().filter(|(_, p)| p.stage == Stage::Joined).map(|(a, _)| *a).collect()
    }

    fn relay_reliable(&mut self, from: SocketAddr, ty: u64, data: &[u8], include_sender: bool) {
        self.relay_reliable_about(from, ty, data, include_sender, None);
    }

    /// `relay_reliable` for a message that also names another entrant
    /// (`about`, a slot: a stun's victim): not to a game that has not been
    /// told of the sender or of that entrant yet (`Peer::unseen`).
    fn relay_reliable_about(&mut self, from: SocketAddr, ty: u64, data: &[u8], include_sender: bool, about: Option<usize>) {
        let sender = self.peers.get(&from).and_then(|p| p.slot);
        for (a, p) in self.peers.iter_mut() {
            if p.stage == Stage::Joined && (include_sender || *a != from) && !p.hides(sender) && !p.hides(about) {
                p.t.queue_reliable(ty, data);
            }
        }
    }

    /// To everyone who has been told of the entrant in `slot` (its team
    /// change, its departure).
    fn reliable_to_those_seeing(&mut self, slot: usize, ty: u64, data: &[u8]) {
        for p in self.peers.values_mut() {
            if p.stage == Stage::Joined && !p.hides(Some(slot)) {
                p.t.queue_reliable(ty, data);
            }
        }
    }

    /// To the sender's teammates only (THREAT SCANNER's pings: native sent
    /// them on to some players, never all).
    fn relay_team(&mut self, from: SocketAddr, ty: u64, data: &[u8]) {
        let Some(team) = self.peers.get(&from).map(|p| p.team) else { return };
        if team != TEAM_BLUE && team != TEAM_ORANGE {
            return;
        }
        let sender = self.peers.get(&from).and_then(|p| p.slot);
        for (a, p) in self.peers.iter_mut() {
            if p.stage == Stage::Joined && *a != from && p.team == team && !p.hides(sender) {
                p.t.queue_reliable(ty, data);
            }
        }
    }

    fn send_gear(&mut self, from: SocketAddr, o: super::gear::Out) {
        use super::gear::To;
        let o = self.gear.finish(o);
        // A gear station's bit cleared (the gun put back, or the player
        // gone): native's level script shows the station's gun again.
        if o.ty == super::gear::SET_BITS && o.body.len() == 8 && o.body[0] & 1 == 0 {
            let index = u32::from_le_bytes(o.body[4..8].try_into().expect("4"));
            if self.social {
                self.props.station_freed(index);
            }
            // A match's stands the same (native Fission).
            if let Some(c) = self.combat.as_mut() {
                c.station_freed(index);
            }
        }
        match o.to {
            To::Sender => self.reliable_to(from, o.ty, &o.body),
            To::Others => self.relay_reliable(from, o.ty, &o.body, false),
            To::All => self.relay_reliable(from, o.ty, &o.body, true),
        }
    }

    /// Whether `who` is in the christmas lobby.
    fn in_xmas(&self, who: SocketAddr) -> bool {
        self.xmas_props.is_some() && self.peers.get(&who).is_some_and(|p| p.xmas)
    }

    /// Whether `who` has a christmas object under this number: the disc in
    /// that set is the same one in both lobbies.
    fn own_season(&self, who: SocketAddr, set: u32, entry: u32) -> bool {
        self.social && set == super::props::FURY_SET && entry != super::props::SHARED_ENTRY && self.in_xmas(who)
    }

    /// The objects entry `entry` of set `set` is one of, as `who` has them.
    fn props_of(&mut self, who: SocketAddr, set: u32, entry: u32) -> &mut super::props::Props {
        let xmas = self.own_season(who, set, entry);
        match self.xmas_props.as_mut() {
            Some(p) if xmas => p,
            _ => &mut self.props,
        }
    }

    /// `veilnet::LOBBY_IN`: the lobby a game says it loaded.
    fn on_lobby_in(&mut self, from: SocketAddr, xmas: bool) {
        if self.xmas_props.is_none() {
            return;
        }
        let Some(p) = self.peers.get_mut(&from) else { return };
        p.lobby_said = true;
        if p.xmas == xmas {
            return;
        }
        p.xmas = xmas;
        info!(%from, slot = ?p.slot, "lobby: {}", if xmas { "christmas" } else { "stock" });
        // What it held was the other lobby's.
        self.props.forget(from);
        if let Some(x) = self.xmas_props.as_mut() {
            x.forget(from);
        }
    }

    /// A client's state of the lobby's loose objects: used, and passed on,
    /// only for those that are the sender's. Native drops a player's states
    /// of an object from the moment it grants it to someone else, or takes it
    /// back; passed on, they pulled it back to the old holder for everyone.
    fn lobby_objects(&mut self, from: SocketAddr, key: u64, set: u32, d: &[u8]) {
        use super::props::{self, FURY_SET, Record, SHARED_ENTRY, entry_of, generation_of};
        if d.get(..4).is_none_or(|o| o == [0xff; 4]) {
            return;
        }
        let Some(slot) = self.peers.get(&from).and_then(|p| p.slot) else { return };
        let all = props::records(d);
        let mut kept: Vec<Record> = Vec::with_capacity(all.len());
        for r in &all {
            let entry = u32::from(entry_of(r));
            let season = u64::from(self.own_season(from, set, entry)) << 32;
            let touch = self.touch.get(&(u64::from(set) | season, entry)).copied();
            let owner = touch.map(|t| t.owner).filter(|o| *o != u32::MAX && self.handle_present(*o));
            let mine = owner.is_some_and(|o| (o & 0xffff) as usize == slot);
            // As the game's own server (`CR15NetPhysicsCS::SimStateCB`): only
            // its owner's, passed on under the server's generation. What a
            // game sends before it is granted the object, everyone else
            // ignores; used here, the server stopped sending an object that
            // was still its own.
            let Some(touch) = touch.filter(|_| mine) else { continue };
            if self.props_of(from, set, entry).accepts(set, entry, generation_of(r), Some(touch.generation), true) {
                let mut r = *r;
                props::set_generation(&mut r, touch.generation);
                kept.push(r);
            }
        }
        if kept.is_empty() {
            return;
        }
        let whole = if kept == all { d.to_vec() } else { props::message_of(d, &kept) };
        if set != FURY_SET || self.xmas_props.is_none() {
            self.props.observe(from, &whole);
            self.relay_mailbox(from, PHYSICS, key, &whole);
            return;
        }
        // The disc in this set is everyone's; the rest is for the sender's
        // own lobby.
        let xmas = self.in_xmas(from);
        let (disc, own): (Vec<Record>, Vec<Record>) = kept.iter().partition(|r| u32::from(entry_of(*r)) == SHARED_ENTRY);
        if !own.is_empty() {
            let own = props::message_of(d, &own);
            self.props_of(from, set, SHARED_ENTRY + 1).observe(from, &own);
        }
        self.relay_to(from, PHYSICS, key, &whole, Some(xmas));
        if !disc.is_empty() {
            let disc = props::message_of(d, &disc);
            self.props.observe(from, &disc);
            self.relay_to(from, PHYSICS, key, &disc, Some(!xmas));
        }
    }

    fn relay_mailbox(&mut self, from: SocketAddr, ty: u64, key: u64, data: &[u8]) {
        let object = data.get(4..8).map_or(0, |b| u32::from_le_bytes(b.try_into().expect("4")));
        // The stock lobby's objects never reach a christmas player, nor theirs a stock one.
        let kind = (self.social && is_seasonal(ty, object)).then(|| self.in_xmas(from));
        self.relay_to(from, ty, key, data, kind);
    }

    /// Relay to the other players (`kind`: only those in the christmas
    /// lobby, or only those who are not).
    fn relay_to(&mut self, from: SocketAddr, ty: u64, key: u64, data: &[u8], kind: Option<bool>) {
        let body_state = is_body_state(ty);
        // The disc has its own copy (`echo_disc`).
        let object = data.get(4..8).map_or(0, |b| u32::from_le_bytes(b.try_into().expect("4")));
        if body_state && object != msg::DISC_OBJECT_ID {
            self.body_echo.insert((from, ty, object, kind), (key, data.to_vec(), self.frame));
        }
        let mut queued = false;
        let sender = self.peers.get(&from).and_then(|p| p.slot);
        for (a, p) in self.peers.iter_mut() {
            if *a != from && p.stage == Stage::Joined && (!body_state || p.spawned()) && !p.hides(sender) && kind.is_none_or(|k| p.xmas == k) {
                p.t.queue_relay(ty, key, data);
                queued = true;
            }
        }
        if queued
            && let Some(hold) = self.relay_hold
            && self.relay_flush_at.is_none()
        {
            self.relay_flush_at = Some(Instant::now() + hold);
        }
    }

    /// Event drive: the held relayed state goes out to whoever has some
    /// queued, unless the next server frame is about to carry it, or the
    /// player already got an early packet within a frame of their own client
    /// (then the server frame carries it). Without that cap, 12 players
    /// would each get ~800 packets a second.
    fn flush_relays(&mut self, now: Instant) {
        let Some(at) = self.relay_flush_at else { return };
        if at > now {
            return;
        }
        self.relay_flush_at = None;
        let period = Duration::from_nanos(1_000_000_000 / frame_hz().max(1));
        if self.last_frame_at.is_some_and(|f| f + period <= now + RELAY_FRAME_MARGIN) {
            return;
        }
        let mut pkts = Vec::new();
        for (a, p) in self.peers.iter_mut() {
            if !p.t.relay_waiting() {
                continue;
            }
            let own = match p.t.client_frame_us() {
                0 => RELAY_PACE_DEFAULT,
                us => Duration::from_micros(u64::from(us)).clamp(RELAY_PACE_MIN, RELAY_PACE_MAX),
            };
            if p.relay_sent_at.is_some_and(|t| now + RELAY_PACE_SLACK < t + own) {
                p.relay_paced += 1;
                continue;
            }
            p.t.flush_relayed(&mut pkts);
            p.relay_sent_at = Some(now);
            p.relay_early += 1;
            self.udp_out.extend(pkts.drain(..).map(|d| (*a, d)));
        }
    }

    fn on_message(&mut self, from: SocketAddr, m: DecodedMessage, reliable: bool) {
        let ty = m.type_;
        let d = m.data.as_slice();
        if let Some(p) = self.peers.get_mut(&from) {
            let obj = if d.len() >= 8 { u32::from_le_bytes([d[4], d[5], d[6], d[7]]) } else { 0 };
            let obj = if ty == PHYSICS { obj } else { 0 };
            if tracing::enabled!(tracing::Level::DEBUG) {
                *p.seen_types.entry((ty, reliable, d.len(), obj)).or_default() += 1;
            }
        }
        let stage = self.peers.get(&from).map(|p| p.stage).unwrap_or(Stage::Handshake);
        match ty {
            CONNECT if reliable => {
                // Reply with the client's own view of its address + broadcast mask.
                let mut payload = [0u8; 16];
                if d.len() >= 16 {
                    payload[..8].copy_from_slice(&d[8..16]);
                }
                payload[8..].copy_from_slice(&[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0, 0]);
                self.reliable_to(from, CONNECT, &payload);
                self.reliable_to(from, ENCODING_SUPPORT, &[]);
            }
            ENCODING_SUPPORT | KEEPALIVE if reliable => {}
            ENABLE_COMPRESSION if reliable => self.reliable_to(from, ENABLE_COMPRESSION, &[]),
            DISCONNECT if reliable => self.remove_peer(from, pb::lobby_entrant_removed_message::Code::Disconnected),
            PING_UPDATE if !reliable => {
                let mirror = self.peers.get(&from).is_some_and(|p| !p.join_complete);
                if mirror && let Some(p) = self.peers.get_mut(&from) {
                    p.t.queue_mailbox(PING_UPDATE, PING_UPDATE, &[]);
                }
            }
            JOIN_REQUEST => self.on_join_request(from, d),
            CLIENT_PING_RESPONSE => self.on_ping_response(from, d),
            REPLICATED_ACK => {
                if let Some(p) = self.peers.get_mut(&from) {
                    if p.acks_logged < 12 || p.acks_logged % 200 == 0 {
                        debug!(%from, slot = ?p.slot, n = p.acks_logged, body = %hex_str(d), "replicated ack");
                    }
                    p.acks_logged += 1;
                    // `[level u64][stream][1][8][sequence]`: the client
                    // confirms every update by its number, small ones too, so
                    // only a full set's own number says that set arrived.
                    if let Some(b) = d.get(8..24) {
                        let word = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
                        let got = (word(0), word(12));
                        if p.rep_waiting.contains(&got) {
                            p.rep_waiting.retain(|w| w.0 != got.0);
                            if p.rep_waiting.is_empty() && p.loaded_at.is_none() {
                                p.loaded_at = Some(Instant::now());
                            }
                        }
                    }
                }
            }
            ENCODING_FAIL => debug!(%from, "client reported a decode failure"),
            _ if stage != Stage::Joined => {}
            IDS_REQUEST => {
                let level = d.get(..8).map(|b| u64::from_le_bytes(b.try_into().unwrap_or([0; 8]))).unwrap_or(0);
                // The session's own level answers with the data it runs on.
                let data = self.info.data();
                let asked = level;
                let level = if level == self.info.level { data } else { level };
                match ids_reply(level, data, self.info.mode) {
                    // A level hosted on another's data: the response names the
                    // level the client asked for, or it is dropped and the client
                    // waits for ids forever.
                    Some(body) if asked != level => self.reliable_to(from, IDS_RESPONSE, &relabel_level(body, asked)),
                    Some(body) => self.reliable_to(from, IDS_RESPONSE, body),
                    None => debug!(%from, level = format_args!("{level:#018x}"), "no ids response for level"),
                }
            }
            BALANCE_READY => {
                // Each game gets the gear tables it has the scripts for. Not
                // known to have EchoCombat yet: wait for VeilNet's hello.
                if super::balance::echocombat_base() && !self.ec_clients.contains(&from) {
                    self.balance_wait.entry(from).or_insert(Instant::now() + BALANCE_WAIT);
                } else {
                    self.send_balance(from);
                }
            }
            REPLICATED_READY => {
                if baseline(self.info.data(), self.info.mode).is_none() {
                    warn!(level = format_args!("{:#018x}", self.info.level), "no replicated baseline for this level; client will wait");
                } else if let Some(p) = self.peers.get_mut(&from) {
                    p.rep_ready = true;
                }
            }
            ENTRANT_STATE if reliable => self.on_entrant_state(from, d.to_vec()),
            ENTRANT_DATA => self.on_entrant_data(from, d),
            LOADOUT_REQUEST if d.len() == 4 => {
                let want = usize::from(u16_at(d, 0));
                let owner = self.slot_addr.get(want).copied().flatten();
                let body = owner.and_then(|a| self.peers.get(&a)).and_then(|p| p.loadout.clone());
                match body {
                    Some(b) => self.reliable_to(from, LOADOUT_RESPONSE, &b),
                    None => {
                        // Not known yet: ask its owner, as native does (it
                        // passed the request on and the owner's answer went
                        // to the asker). Only parked, a player whose loadout
                        // never came (a rejoin) went without a gun for good
                        // in everyone's game.
                        let asked = self.parked_loadouts.iter().any(|(_, s)| *s == want);
                        self.parked_loadouts.push((from, want));
                        if let Some(o) = owner.filter(|o| *o != from && !asked) {
                            debug!(asker = %from, owner = %o, slot = want, "loadout not known: asking its owner");
                            self.reliable_to(o, LOADOUT_REQUEST, d);
                        }
                    }
                }
            }
            LOADOUT_RESPONSE => self.on_loadout(from, d),
            TOUCH_XFER_RELIABLE | TOUCH_XFER_MAILBOX => self.on_touch(from, d),
            COMPONENT_EVENT => self.on_client_event(from, d),
            UI_INC_SETTING | UI_DEC_SETTING if reliable => self.on_rules_press(from, d, ty == UI_INC_SETTING),
            API_SET_RULE if reliable => self.on_api_rule(from, d),
            ASSIGN_TEAM_REQUEST if reliable => self.on_assign_team(from, d),
            // Native (`SR15StunPlayerMsg` handler, 0x140d53da0) checks only
            // that the victim (`+0` slot | gen << 16) is not a spectator, then
            // passes it on; where punching works is the clients' own call.
            // (A combat-area filter here dropped every punch in the brawler
            // room, where no gear-station message is ever sent. Punching
            // outside it came from clients left in combat mode by stations
            // that were never freed.)
            STUN if { debug!(%from, reliable, body = %hex_str(d), "stun message"); false } => {}
            STUN if reliable && self.stun_victim_is_spectator(d) => {
                debug!(%from, body = %hex_str(d), "stun on a spectator (not relayed)");
            }
            STUN if reliable && self.stun_victim_is_phased(d) => {
                debug!(%from, body = %hex_str(d), "stun on a PHASE SHIFT user (not relayed)");
            }
            // The cease fire is the clients' to honour, and a client that
            // missed it (players after the first in the lobby, everyone
            // during a goal) still sent stuns: dropped here, where native's
            // cease fire would have stopped them.
            STUN if reliable && self.cease_fire_for(from) => {
                debug!(%from, body = %hex_str(d), "stun during a cease fire (not relayed)");
            }
            STUN if reliable => {
                self.on_stun(from, d);
                // `[victim slot u16][gen u16]..`
                let victim = (d.len() >= 2).then(|| usize::from(u16_at(d, 0)));
                self.relay_reliable_about(from, ty, d, false, victim);
            }
            ITEM_EQUIPPED if reliable && d.len() == 32 => self.on_item_equipped(from, d),
            SAVE_LOADOUT_REQUEST if reliable => {
                // Everyone else re-dresses this player; the save itself is
                // already on its way from the equip.
                let Some(p) = self.peers.get_mut(&from) else { return };
                let (body, slot, generation, saving) = (p.loadout.clone(), p.slot, p.generation, p.loadout_save_at.is_some());
                if let Some(slot) = slot.filter(|_| !saving) {
                    // No change seen just now: ask their game what it wears
                    // (`on_loadout` saves what differs).
                    let mut req = (slot as u16).to_le_bytes().to_vec();
                    req.extend_from_slice(&generation.unwrap_or(0).to_le_bytes());
                    self.reliable_to(from, LOADOUT_REQUEST, &req);
                }
                if let Some(b) = body {
                    self.relay_reliable(from, LOADOUT_RESPONSE, &b, false);
                }
            }
            LOADOUT_NUMBER if reliable => {
                if let (Some(p), Some(n)) = (self.peers.get_mut(&from), d.get(8..12)) {
                    let n = u32::from_le_bytes(n.try_into().expect("4 bytes"));
                    if p.jersey.is_some_and(|old| old != n) {
                        p.jersey_edited = true;
                        p.loadout_edited(Instant::now());
                    }
                    p.jersey = Some(n);
                }
                self.relay_reliable(from, ty, d, false);
                // Social lobby: native frees a player's stations on the first
                // one after their area-leave event (or on any, for clients
                // without the area events). It also follows a team change
                // (the team orbs, inside the area): freeing the stations then
                // took the player's gun as they picked a team.
                let team_change = self.peers.get(&from).and_then(|p| p.team_changed_at).is_some_and(|t| t.elapsed() < TEAM_LOADOUT_WINDOW);
                if self.social && !team_change {
                    for o in self.gear.loadout_number(from) {
                        self.send_gear(from, o);
                    }
                }
            }
            EQUIPMENT if reliable && d.len() == 56 => self.on_equipment(from, d),
            // Only the 160-byte creates (projectiles) get native's destroy.
            // Others are tac mod effects placed in the world (NEUTRON's 96-byte
            // field, likely UMBRAL VEIL's cloud too): native neither echoes
            // them to the sender nor destroys them. NEUTRON's bytes 40..56 are
            // the area id + its own actor, so a destroy killed the effect
            // (stock barrier flashed, the player froze).
            ACTOR_CREATE if reliable && d.len() != 160 => {
                debug!(%from, len = d.len(), "tac mod effect actor (relayed, not destroyed)");
                // A NEUTRON's wall: its stun blast is the server's to set off.
                // UMBRAL VEIL and NEUTRON are walls EchoCombat's scripts
                // turn into the veil or the field; games without them would
                // show (and shoot into) an ENERGY BARRIER, so only EchoCombat
                // games get them. NEUTRON's stun is the server's, for everyone.
                let ec_only = self.gear.echocombat_wall(from, d);
                self.gear.wall_placed(from, d, Instant::now());
                if ec_only {
                    let to: Vec<SocketAddr> = self.ec_clients.iter().copied().filter(|a| *a != from && self.peers.get(a).is_some_and(|p| p.stage == Stage::Joined)).collect();
                    debug!(%from, games = to.len(), "EchoCombat wall: only to EchoCombat games");
                    for a in to {
                        self.reliable_to(a, ty, d);
                    }
                } else {
                    self.relay_reliable(from, ty, d, false);
                }
            }
            ACTOR_CREATE if reliable => {
                // Native (public match + lobby, 2026-11-16): the create goes to
                // everyone but its sender, the destroy to everyone.
                self.relay_reliable(from, ty, d, false);
                if let Some(body) = d.get(POOLED_DESTROY_WINDOW).map(<[u8]>::to_vec) {
                    self.relay_reliable(from, ACTOR_DESTROY, &body, true);
                }
            }
            // Native relays none of the clients' own destroys: the server's
            // destroy above is the only one anyone receives.
            ACTOR_DESTROY if reliable => debug!(%from, body = %hex_str(d), "client pooled-actor destroy (not relayed)"),
            PLAYER_PUSH if reliable => {
                self.pushed_by_other(d);
                let pushed = d.len().checked_sub(4).map(|o| usize::from(u16_at(d, o)));
                self.relay_reliable_about(from, ty, d, true, pushed);
            }
            EMOTE if reliable => self.relay_reliable(from, ty, d, true),
            // EchoCombat's VeilNet over the game's connection: never relayed,
            // only an authenticated peer of this session gets here.
            VEILNET if reliable => match super::veilnet::parse(d) {
                Some((super::veilnet::LOBBY_IN, id)) => self.on_lobby_in(from, id == 1),
                Some((kind, id)) if self.peers.contains_key(&from) => {
                    if self.veil_bcast.insert(from) {
                        info!(%from, "VeilNet over the game connection");
                    }
                    if self.veil_inbox.len() < 256 {
                        self.veil_inbox.push((from, kind, id));
                    }
                }
                _ => debug!(%from, len = d.len(), "VeilNet message dropped (not a VeilNet packet)"),
            },
            SENSOR_PING if reliable => self.relay_team(from, ty, d),
            _ if reliable && super::gear::handles(ty) => {
                let outs = self.gear.on_message(from, ty, d, Instant::now());
                for o in outs {
                    self.send_gear(from, o);
                }
                for s in std::mem::take(&mut self.gear.prop_shots) {
                    if self.social {
                        self.props.shoot(s, Instant::now());
                    }
                }
            }
            _ if reliable => debug!(%from, ty = format_args!("{ty:#018x}"), len = d.len(), body = %hex_str(&d[..d.len().min(96)]), "unhandled reliable message"),
            _ => self.on_mailbox(from, ty, m.mailbox, d),
        }
    }

    /// A push from someone else: SPEEDSTER skips the pushed player's speed
    /// for a while.
    fn pushed_by_other(&mut self, d: &[u8]) {
        let Some(slot) = d.len().checked_sub(4).map(|o| usize::from(u16_at(d, o))) else { return };
        let until = Instant::now() + PUSH_TAINT;
        if let Some(p) = self.peers.values_mut().find(|p| p.slot == Some(slot)) {
            p.pushed_until = Some(until);
            p.extra.pushed();
        }
    }

    /// A player's own body state, in play: its speed toward SPEEDSTER, unless
    /// someone else pushed them lately.
    fn speedster_sample(&mut self, from: SocketAddr, d: &[u8]) {
        if d.len() != 64 || d[4..8] != super::gear::BODY_OBJECT || !self.arena.round_live || self.arena.phase != Phase::Playing {
            return;
        }
        let Some(p) = self.peers.get_mut(&from) else { return };
        if p.slot != Some(usize::from(u16_at(d, 0))) {
            return;
        }
        if p.pushed_until.is_some_and(|t| Instant::now() < t) {
            p.extra.pushed();
            return;
        }
        if let Some(b) = super::replay::decode_body(d) {
            p.extra.speed((b.vel[0] * b.vel[0] + b.vel[1] * b.vel[1] + b.vel[2] * b.vel[2]).sqrt());
        }
    }

    fn on_mailbox(&mut self, from: SocketAddr, ty: u64, key: u64, d: &[u8]) {
        if ty == VOIP && self.is_muted(from) {
            return; // server-muted: nobody hears them
        }
        if ty == PLAYER_STATE && let Some(p) = self.peers.get_mut(&from) {
            p.pose_at = Some(Instant::now());
            p.poses += 1;
            let pose = d.get(POSE_FROM..).unwrap_or_default();
            if p.pose_prev.as_deref().is_some_and(|prev| prev == pose) {
                p.poses_same += 1;
            } else {
                p.pose_prev = Some(pose.to_vec());
            }
            if self.god.is_some() {
                p.last_state = Some(d.to_vec());
            }
        }
        if ty == PHYSICS && self.arena_level {
            self.gear.arena_body(from, d);
            self.speedster_sample(from, d);
        }
        // Kept for replays and for holding a filled disc at the hand.
        if self.arena_level && d.len() == 64 && (ty == PLAYER_STATE || (ty == PHYSICS && d[4..8] == super::gear::BODY_OBJECT))
            && let Some(p) = self.peers.get_mut(&from)
            && p.slot == Some(usize::from(u16_at(d, 0)))
        {
            if ty == PLAYER_STATE {
                p.tape_pose = Some(d.to_vec());
            } else {
                p.tape_body = Some(d.to_vec());
            }
            if ty == PHYSICS {
                self.check_body(from, d);
            }
        }
        if ty == PLAYER_STATE || ty == PHYSICS {
            if d.len() >= 4 {
                let (slot, generation) = (u16_at(d, 0), u16_at(d, 2));
                if let Some(p) = self.peers.get_mut(&from) {
                    if p.slot == Some(usize::from(slot)) {
                        p.generation = Some(generation);
                    }
                }
            }
            if ty == PHYSICS && self.social {
                self.gear.observe_physics(from, d);
                let set = d.get(4..8).map_or(0, |b| u32::from_le_bytes(b.try_into().expect("4")));
                if self.props.has(set) {
                    self.lobby_objects(from, key, set, d);
                    return;
                }
            }
            if ty == PHYSICS && self.combat.is_some() {
                self.gear.observe_physics(from, d);
            }
        }
        if ty == super::combat::TOUCH_STATE && self.combat.is_some() {
            // A hand on the payload claims it (native).
            if let Some((_, on)) = super::combat::payload_touch(d)
                && let Some(p) = self.peers.get_mut(&from)
            {
                p.on_payload = on;
            }
        }
        if ty == PLAYER_STATE || ty == PHYSICS {
            if ty == PHYSICS && self.arena_level {
                // Native (public match, 2026-11-16): once the disc is granted to
                // someone, the previous holder's states (it keeps sending them
                // for 150-200 ms, more on high ping, until the grant reaches it)
                // are neither used nor forwarded. Forwarded with the new reset
                // count, they told every client the stale disc was the current
                // one: a caught or headbutted disc snapped back.
                if msg::disc_transform(d).is_some() && self.arena.granted != u32::MAX {
                    let handle = self.peers.get(&from).map(|p| (u32::from(p.generation.unwrap_or(0)) << 16) | p.slot.unwrap_or(usize::MAX) as u32);
                    if handle != Some(self.arena.granted) {
                        // Unless it shows where the disc was before the
                        // grant's holder touched it (lag compensation).
                        if let Some(h) = handle {
                            self.replay_before_takeover(from, h, d);
                        }
                        return;
                    }
                    if self.arena.takeover.is_some_and(|t| t.to == self.arena.granted) {
                        // The catcher's own disc is in: what came before it is settled.
                        self.arena.takeover = None;
                    }
                }
                self.observe_disc(from, d);
                if let Some((owner, x, y, depth)) = msg::disc_transform(d) {
                    self.watch_goal_disc(from, owner, [x, y, depth], d);
                    // Native forwards the holder's disc under the holder's own
                    // key, with the reset count (low nibble of [24]) set to the
                    // server's: one more after each grant, so the others snap
                    // to the new holder's disc. Unchanged, they ignored it
                    // until they had grabbed it themselves. Non-holders send
                    // none in native; while the server holds it, nothing.
                    let holder = self.peers.get(&from).is_some_and(|p| p.slot == Some(usize::from(owner)));
                    // A state the server did not take the disc from (a stale
                    // holder's, after the server took it back) is not
                    // forwarded: with the server's count it would pull
                    // everyone off the server's disc.
                    if self.arena.frozen.is_some() || self.arena.server_disc {
                        self.arena_checks.server_disc();
                    } else if holder {
                        self.check_disc(from, d);
                    }
                    if holder && self.arena.frozen.is_none() && !self.arena.server_disc {
                        self.arena.disc_heard = Instant::now();
                        let mut f = d.to_vec();
                        f[24] = (f[24] & 0xf0) | (self.arena.disc_resets & 0xf) as u8;
                        // In flight it goes out at once, in a packet of its
                        // own: waiting for the next server frame made every
                        // disc state up to a frame late (4 ms on average at
                        // 120 Hz). In a hand (state byte 2) it stays with the
                        // frame, beside the holder's own state.
                        // Just caught, saved or taken: at once too.
                        if f[25] & 0xf == 2 {
                            let same = |e: &DiscEcho| e.from == from && e.state[24] & 0xf == f[24] & 0xf && e.state[25] & 0xf == 2;
                            let caught = !self.arena.disc_echo.as_ref().is_some_and(same);
                            self.relay_mailbox(from, ty, key, &f);
                            if caught {
                                self.relay_now();
                            }
                            self.note_held_disc(from, key, &f);
                            self.arena.flight_fill = None;
                        } else {
                            self.arena.disc_fill = None;
                            self.note_flight(from, key, &f);
                            let mut pkts = Vec::new();
                            let sender = Some(usize::from(owner));
                            for (a, p) in self.peers.iter_mut() {
                                if *a != from && p.stage == Stage::Joined && p.spawned() && !p.hides(sender) {
                                    p.t.mailbox_now(ty, key, &f, &mut pkts);
                                    self.udp_out.extend(pkts.drain(..).map(|d| (*a, d)));
                                }
                            }
                        }
                        if self.tape.is_some() {
                            self.tape_disc = Some(f.clone());
                        }
                        self.arena.disc_echo = Some(DiscEcho { from, key, state: f.clone(), frame: self.frame });
                        self.arena.holder_state = Some(f);
                    }
                    return;
                }
            }
        }
        if ty == VOIP {
            let slot = self.peers.get(&from).and_then(|p| p.slot).unwrap_or(0);
            // While god voice speaks, nobody else is heard.
            if self.god_spoke.is_some_and(|t| t.elapsed() < GOD_HOLD) {
                return;
            }
            let renumbered = self.voice_renumber(slot, d);
            let (key, d) = match &renumbered {
                Some((seq, r)) => (super::god::voip_key(*seq), r.as_slice()),
                None => (key, d),
            };
            let slot = slot as u64;
            let key = key + (slot + 1) * VOICE_SLOT_STRIDE;
            match self.voice_team(from) {
                Some(team) => {
                    // Spectators still hear both teams: their game picks
                    // which they listen to (F6 blue, F7 orange).
                    for (a, p) in self.peers.iter_mut() {
                        let watching = p.team == TEAM_SPECTATOR || p.team == TEAM_MODERATOR;
                        if *a != from && p.stage == Stage::Joined && (p.team == team || watching) && !p.hides(Some(slot as usize)) {
                            p.t.queue_mailbox(ty, key, d);
                        }
                    }
                }
                None => self.relay_mailbox(from, ty, key, d),
            }
            return;
        }
        self.relay_mailbox(from, ty, key, d);
        if ty == PLAYER_STATE
            && let Some(act) = pose_act(d)
            && let Some(p) = self.peers.get_mut(&from)
            && p.act_out.replace(act).is_some_and(|a| a != act)
        {
            self.relay_now();
        }
    }

    /// The relayed state waiting for anyone goes out now, not with the next
    /// server frame.
    fn relay_now(&mut self) {
        let now = Instant::now();
        let mut pkts = Vec::new();
        for (a, p) in self.peers.iter_mut().filter(|(_, p)| p.t.relay_waiting()) {
            p.t.flush_relayed(&mut pkts);
            p.relay_sent_at = Some(now);
            self.udp_out.extend(pkts.drain(..).map(|d| (*a, d)));
        }
    }

    /// Whether team-only voice is on for this match right now: public
    /// matches follow the host's `team_only_voice_public`, private ones the
    /// RULES screen (starting from `team_only_voice_private`). It holds
    /// from the match's start through every round; before it (waiting for
    /// players, a public match's pre-match count) and once the match is over
    /// everyone hears everyone.
    fn team_only_voice(&self) -> bool {
        let before = match self.arena.phase {
            Phase::Waiting => true,
            Phase::Countdown => !self.arena.private,
            _ => false,
        };
        self.arena_level
            && !before
            && self.arena.phase != Phase::Over
            && if self.arena.private { self.arena.rules.team_only_voice() } else { self.arena.public().team_voice }
    }

    /// The team a speaker's voice is kept to (None: everyone hears it).
    fn voice_team(&self, from: SocketAddr) -> Option<u8> {
        if !self.team_only_voice() {
            return None;
        }
        let p = self.peers.get(&from)?;
        if heard_by_all(p.xpid) {
            return None;
        }
        Some(p.team)
    }

    fn on_ping_response(&mut self, from: SocketAddr, d: &[u8]) {
        if d.len() < 24 {
            return;
        }
        let echoed_us = u64::from_le_bytes(d[8..16].try_into().expect("8 bytes"));
        let now = self.now_us();
        let Some(p) = self.peers.get_mut(&from) else { return };
        if p.echo_logged.elapsed() > Duration::from_secs(2) {
            p.echo_logged = Instant::now();
            debug!(%from, echo_age_us = now.saturating_sub(echoed_us), "server-frame echo");
        }
        // Native drops a response whose client time is not newer than the last.
        let token = u64::from_le_bytes(d[16..24].try_into().expect("8 bytes"));
        if token <= p.ping_token {
            return;
        }
        // Age in whole server frames, counted to the frame the estimate goes
        // out in (native: 16666 µs for a LAN client, never less).
        let echoed_frame = u64::from_le_bytes(d[0..8].try_into().expect("8 bytes"));
        let frames = (wire_clock().0 + 1).saturating_sub(echoed_frame);
        if (1..=240).contains(&frames) {
            if p.echo_ages.len() >= ECHO_SAMPLES {
                p.echo_ages.pop_front();
            }
            p.echo_ages.push_back((frames * wire_tick_us()) as u32);
        }
        p.ping_token = token;
        p.ping_dirty = true;
    }

    fn on_join_request(&mut self, from: SocketAddr, d: &[u8]) {
        if d.len() < 33 {
            return;
        }
        let Some(p) = self.peers.get(&from) else { return };
        if p.stage != Stage::Handshake {
            // Second join on one connection: refuse, like native.
            let mut rej = [0u8; 20];
            rej[16] = 2;
            self.reliable_to(from, JOIN_REJECTED, &rej);
            self.reliable_to(from, DISCONNECT, &[]);
            return;
        }
        // The match is over and the session about to end, but the matchmaker
        // still sends people (spectators especially). Let in, a game loaded
        // a match that closed on it ("matchmaker unavailable"); refused, it
        // showed "Server is locked". So a public match that sent everyone
        // back lets them in, keeps going until they've loaded, and sends
        // them back to the lobby too (`send_join_sequence`).
        // A game already sent back from it (a spectator's, rejoining within
        // a second, VM 2026-12-18) is let in and sent back again, but does
        // not move the close: refused, it showed "Server is locked" (0.7.6).
        if self.close_at.is_some() && self.return_ev.is_some() && self.sent_back.contains(&from.ip()) {
            info!(%from, "match over: a game sent back from it came again; sent back again, the close not moved");
        } else if let Some(t) = self.close_at
            && self.return_ev.is_some()
        {
            let wait = Instant::now() + LATE_JOIN_GRACE;
            self.close_at = Some(t.max(self.close_cap.map_or(wait, |c| wait.min(c))));
            info!(%from, "match over: late joiner goes back to the lobby once loaded");
        } else if self.close_at.is_some() {
            let mut rej = [0u8; 20];
            rej[16] = 4;
            self.reliable_to(from, JOIN_REJECTED, &rej);
            self.reliable_to(from, DISCONNECT, &[]);
            warn!(%from, "match over: join refused");
            return;
        }
        let god_slot = self.god.as_ref().map(|g| g.slot);
        let Some(slot) = (0..MAX_SLOTS).find(|s| self.slot_addr[*s].is_none() && god_slot != Some(*s)) else {
            let mut rej = [0u8; 20];
            rej[16] = 4;
            self.reliable_to(from, JOIN_REJECTED, &rej);
            self.reliable_to(from, DISCONNECT, &[]);
            warn!(%from, "lobby full: join refused");
            return;
        };
        self.slot_addr[slot] = Some(from);
        self.touch_seq.retain(|(s, _), _| *s != slot);
        let raw: [u8; 16] = d[17..33].try_into().expect("16 bytes");
        let requested = d.get(37..41).map(|b| u32::from_le_bytes(b.try_into().unwrap_or([0xff; 4]))).filter(|t| *t <= 4).map(|t| t as u8);
        // Native gives a slot's first player generation 0, and the next one 1.
        // Kept to one digit: the entrant's cease fire var name has it as one
        // (`msg::entrant_hold_var`), and a client reads only its own.
        let genidx = self.slot_gen[slot] % 10;
        self.slot_gen[slot] = (genidx + 1) % 10;
        self.voice_seq[slot] = None;
        self.voice_off[slot] = 0;
        let p = self.peers.get_mut(&from).expect("present");
        p.slot = Some(slot);
        p.genidx = genidx;
        p.session_raw = raw;
        p.entrant_id = swizzle(raw);
        p.requested_team = requested;
        p.stage = Stage::AwaitingAccept;
        let eid = p.entrant_id;
        debug!(%from, slot, entrant = %eid, "join request");
        if self.offline {
            // The backend is away: it gave them their keys before it went.
            self.assign_team(from);
            self.send_join_sequence(from);
            return;
        }
        self.fleet_out.push(env(Em::LobbyEntrantConnected(pb::LobbyEntrantsConnectedMessage {
            lobby_session_id: self.info.lobby.to_string(),
            entrant_ids: vec![eid.to_string()],
        })));
    }

    /// The backend's verdict on entrants this server reported.
    /// The backend's answer for entrants. A rejection of a player already past
    /// the accept (in the match) is a kick: nakama's (and Atlas's) kick is a
    /// "players rejected" with the reason "kicked from server". It used to be
    /// ignored, and the player stayed until their game timed out (~30 s).
    ///
    /// Except "disconnected" (8): that is the backend losing the player's own
    /// connection to it, which says nothing about their game here. Kicking on
    /// it dropped players whose match was fine; one whose game really went
    /// leaves by its disconnect or the peer timeout anyway.
    pub fn on_accept(&mut self, ids: &[String], accepted: bool, code: i32) {
        if !accepted && code == pb::lobby_entrants_reject_message::Code::LobbyEnding as i32 {
            self.backend_ending = true;
        }
        for id in ids {
            let Ok(eid) = id.parse::<Uuid>() else { continue };
            let Some((addr, stage)) = self.peers.iter().find(|(_, p)| p.entrant_id == eid).map(|(a, p)| (*a, p.stage)) else {
                continue;
            };
            if stage != Stage::AwaitingAccept {
                if !accepted && stage != Stage::Handshake {
                    if code == pb::lobby_entrants_reject_message::Code::Disconnected as i32 {
                        info!(%addr, entrant = %eid, "backend lost the player's connection to it; they stay");
                        continue;
                    }
                    info!(%addr, entrant = %eid, "backend removed the player (kick)");
                    self.kick(id);
                }
                continue;
            }
            if accepted {
                self.assign_team(addr);
                self.send_join_sequence(addr);
            } else {
                warn!(%addr, entrant = %eid, "backend rejected entrant");
                let mut rej = [0u8; 20];
                rej[16] = 2;
                self.reliable_to(addr, JOIN_REJECTED, &rej);
                self.reliable_to(addr, DISCONNECT, &[]);
                self.drop_peer(addr, None);
            }
        }
    }

    fn assign_team(&mut self, addr: SocketAddr) {
        let social = self.social;
        let count = |s: &Self, t: u8| s.peers.values().filter(|p| p.stage == Stage::Joined && p.team == t).count();
        let (b, o) = (count(self, TEAM_BLUE), count(self, TEAM_ORANGE));
        let Some(p) = self.peers.get(&addr) else { return };
        let team = if social {
            TEAM_SOCIAL
        } else {
            // Joiners past a full team (`max_per_team`) play on the other
            // team or watch.
            let room = |n: usize| n < max_per_team();
            let pick = if room(b) && (b <= o || !room(o)) {
                TEAM_BLUE
            } else if room(o) {
                TEAM_ORANGE
            } else {
                TEAM_SPECTATOR
            };
            // The team the matchmaker gave (the join request's) is kept
            // whenever it has room: it puts a party on one team and evens
            // the match by parties, but they join one by one, so a party's
            // second player always found its team ahead by one. Moving them
            // then split parties. Only team switches keep teams even.
            let has_room = |t: u8| self.peers.iter().filter(|(a, q)| **a != addr && q.stage == Stage::Joined && q.team == t).count() < max_per_team();
            // Public arena: a joiner who would put their team 2 ahead goes on
            // the other, unless a party is arriving (someone joined that team,
            // as asked, moments ago: the matchmaker evens matches by
            // parties). A lone late joiner made a 5v3.
            let other = |t: u8| if t == TEAM_BLUE { TEAM_ORANGE } else { TEAM_BLUE };
            let lopsided = |t: u8| {
                let n = |x: u8| if x == TEAM_BLUE { b } else { o };
                let public_arena = self.combat.is_none() && !self.arena.private;
                let party_arriving = self.peers.iter().any(|(a, q)| {
                    *a != addr && q.stage == Stage::Joined && q.team == t && q.requested_team == Some(t) && q.joined_at.is_some_and(|j| j.elapsed() <= PARTY_WINDOW)
                });
                public_arena && n(t) + 1 >= n(other(t)) + 2 && has_room(other(t)) && !party_arriving
            };
            match p.requested_team {
                Some(t @ (TEAM_BLUE | TEAM_ORANGE)) if has_room(t) && lopsided(t) => {
                    info!(%addr, asked = t, blue = b, orange = o, team = other(t), "joiner would put their team 2 ahead: put on the other");
                    other(t)
                }
                Some(t @ (TEAM_BLUE | TEAM_ORANGE)) if has_room(t) => t,
                Some(t @ (TEAM_SPECTATOR | TEAM_MODERATOR)) => t,
                asked => {
                    if pick == TEAM_SPECTATOR {
                        info!(%addr, blue = b, orange = o, "both teams full: the joiner watches");
                    } else if asked.is_some() {
                        info!(%addr, ?asked, blue = b, orange = o, team = pick, "joiner's team full: put on the other");
                    }
                    pick
                }
            }
        };
        let used: Vec<u16> = self.peers.values().filter(|q| q.stage == Stage::Joined && q.team == team).map(|q| q.team_slot).collect();
        let team_slot = (0..).find(|s| !used.contains(s)).unwrap_or(0);
        let p = self.peers.get_mut(&addr).expect("present");
        p.team = team;
        p.team_slot = team_slot;
    }

    fn join_setup_body(&self) -> [u8; 101] {
        let mut b: [u8; 101] = [
            0x10, 0, 0, 0, 0, 0, 0, 0, 0x03, 0, 0, 0, 0, 0, 0, 0, 0x63, 0x94, 0xe6, 0x3d, 0x12, 0x99, 0xec, 0x31, 0x01, 0, 0, 0, 0,
            0, 0, 0, 0x76, 0xcf, 0xdd, 0xcf, 0xf9, 0x9c, 0x2d, 0x04, 0xbc, 0x41, 0x99, 0xdc, 0xd6, 0xc7, 0x2d, 0xe3, 0x01, 0, 0, 0,
            0, 0, 0, 0, 0x04, 0x5c, 0xc7, 0xb1, 0x15, 0xfd, 0x9a, 0xd0, 0xb4, 0x4d, 0x9f, 0xc9, 0xdb, 0xc7, 0x2d, 0xe3, 0x04, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x01, 0, 0, 0, 0, 0, 0, 0, 0x01, 0, 0, 0, 0x00,
        ];
        b[32..40].copy_from_slice(&self.info.mode.to_le_bytes());
        let level: i64 = if self.social { self.info.level as i64 } else { -1 };
        b[56..64].copy_from_slice(&level.to_le_bytes());
        b
    }

    fn owner_state(&self) -> Vec<u8> {
        self.owner_state_for(&[])
    }

    /// The owner state for a game not told of the entrants in `unseen` yet
    /// (`JOIN_ROSTER_MAX`): their slots are empty in it, as before they joined.
    fn owner_state_for(&self, unseen: &[usize]) -> Vec<u8> {
        let mut by_slot: Vec<serde_json::Value> = Vec::new();
        let god = self.god.as_ref().map(|g| g.slot);
        let shown = |p: &&Peer| p.stage == Stage::Joined && !p.slot.is_some_and(|s| unseen.contains(&s));
        let max = self.peers.values().filter(shown).filter_map(|p| p.slot).chain(god).max();
        if let Some(max) = max {
            by_slot = vec![serde_json::Value::Null; max + 1];
            for p in self.peers.values().filter(shown) {
                if let Some(s) = p.slot {
                    // The game spawns a player at their team slot's spawn
                    // point; the level has five per team, so in an 8v8 the
                    // 6th to 8th share the first ones (slot 5 or past has
                    // none: they appeared in the middle, unteamed).
                    by_slot[s] = serde_json::json!({"team": p.team, "teamslot": p.team_slot % TEAM_SPAWNS});
                }
            }
            if let Some(g) = self.god.as_ref() {
                by_slot[g.slot] = serde_json::json!({"team": g.team, "teamslot": 0});
            }
        }
        if by_slot.is_empty() {
            by_slot.push(serde_json::json!({"team": if self.social { TEAM_SOCIAL } else { TEAM_BLUE }, "teamslot": 0}));
        }
        let start = self.started.elapsed().as_secs();
        let start_time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) - start;
        // A map switch: the new level at once, "not in game" until the reload.
        let (level, ingame) = self.map_switch.map_or((self.info.level, true), |(l, _)| (l, false));
        let json = serde_json::json!({
            "battlepassstatgroup": "",
            // Signed like native's own JSON: echo_arena's hash is above i64::MAX.
            "gametype": self.info.mode as i64,
            "ingame": ingame,
            "level": level as i64,
            "starttime": start_time,
            "team": [{"alignment": 0}, {"alignment": 1}],
            "user": by_slot,
        });
        let mut out = vec![0u8];
        out.extend_from_slice(json.to_string().as_bytes());
        out.push(0);
        out
    }

    /// An earlier entrant's state, restated for a newcomer's join batch.
    fn batched_entrant_state(p: &Peer) -> Option<Vec<u8>> {
        let header = p.entrant_header.as_ref()?;
        let latest = p.entrant_latest.as_ref()?;
        let slot = p.slot? as u16;
        let json = latest.get(ENTRANT_HEADER..).and_then(|r| r.iter().position(|&b| b == 0).map(|n| &r[..=n])).unwrap_or(&[]);
        let mut b = Vec::with_capacity(ENTRANT_HEADER + json.len());
        b.extend_from_slice(&header[..0x60]);
        b.extend_from_slice(&u16::from(header[0x60] & 0b11).to_le_bytes());
        b.extend_from_slice(&slot.to_le_bytes());
        b.extend_from_slice(&header[0x64..ENTRANT_HEADER]);
        b.extend_from_slice(json);
        Some(b)
    }

    fn send_join_sequence(&mut self, addr: SocketAddr) {
        let setup = self.join_setup_body();
        // Those already here: the players before those watching, by slot.
        // The newcomer's game is told of the first `JOIN_ROSTER_MAX` now and
        // of the others once it is in the match (`reveal_unseen`): told of
        // 12 or more as it entered, it crashed (see `JOIN_ROSTER_MAX`).
        let mut here: Vec<(bool, usize, SocketAddr)> = self
            .peers
            .iter()
            .filter(|(a, p)| **a != addr && p.stage == Stage::Joined)
            .filter_map(|(a, p)| Some((matches!(p.team, TEAM_SPECTATOR | TEAM_MODERATOR), p.slot?, *a)))
            .collect();
        here.sort_unstable();
        let cap = self.join_roster_max();
        let unseen: Vec<usize> = here.iter().skip(cap).map(|e| e.1).collect();
        let earlier: Vec<Vec<u8>> = here
            .iter()
            .take(cap)
            .filter_map(|(_, _, a)| Self::batched_entrant_state(self.peers.get(a)?))
            .chain(self.god.as_ref().map(|g| g.entrant.clone()))
            .collect();
        // And the games still loading that already know that many are not
        // told of the newcomer until they are in: a match filling up has
        // everyone loading at once, each learning of the others as they come.
        let newcomer = self.peers.get(&addr).and_then(|p| p.slot);
        let others = here.len();
        let mut kept_from = 0;
        if let Some(slot) = newcomer {
            for (a, q) in self.peers.iter_mut() {
                if *a != addr && q.stage == Stage::Joined && q.in_match_at.is_none() && others.saturating_sub(1 + q.unseen.len()) >= cap {
                    q.unseen.push(slot);
                    kept_from += 1;
                }
            }
        }
        let Some(p) = self.peers.get_mut(&addr) else { return };
        p.stage = Stage::Joined;
        p.unseen = unseen;
        p.in_match_at = None;
        p.reveal_at = None;
        let later = p.unseen.len();
        let mut accepted = Vec::with_capacity(33);
        accepted.push(1u8);
        accepted.extend_from_slice(&(p.slot.unwrap_or(0) as u64).to_le_bytes());
        accepted.extend_from_slice(&u64::from(p.genidx).to_le_bytes());
        accepted.extend_from_slice(&p.session_raw);
        let owner = self.owner_state_for(&self.peers.get(&addr).map(|p| p.unseen.clone()).unwrap_or_default());
        let mut entries: Vec<(u64, &[u8])> = vec![(JOIN_SETUP, &setup)];
        for e in &earlier {
            entries.push((ENTRANT_STATE, e));
        }
        entries.push((OWNER_STATE, &owner));
        entries.push((HOST_STATE, &[0x00, 0x7b, 0x7d, 0x00]));
        entries.push((JOIN_ACCEPTED, &accepted));
        // What this server runs, as a game server's accept gives it (nEVR
        // clients show the EchoCombat tac mods from it).
        let settings = lobby_settings(super::balance::echocombat_base(), super::balance::medigun_base());
        entries.push((LOBBY_SETTINGS, &settings));
        let batch = reliable_batch(&entries);
        let p = self.peers.get_mut(&addr).expect("present");
        p.t.queue_reliable(RELIABLE_BATCH, &batch);
        let (slot, team) = (p.slot, p.team);
        self.roster_dirty = true;
        self.ever_joined = true;
        self.send_entrant_data_on_join(addr);
        if let Some(p) = self.peers.get_mut(&addr) {
            p.joined_at = Some(Instant::now());
            p.t.trace = tracing::enabled!(tracing::Level::DEBUG);
        }
        info!(%addr, slot, team, players = self.player_count(), "player joined");
        if later > 0 || kept_from > 0 {
            info!(%addr, slot, told_of = others - later, later, kept_from, "full match: the rest of the players are introduced once the game is in");
        }
        if self.close_at.is_some()
            && let Some(ev) = self.return_ev.clone()
        {
            self.reliable_to(addr, COMPONENT_EVENT, &ev);
            info!(%addr, "match over: sent back to the lobby");
        }
    }

    /// A client's `SR15NetCurrentLoadoutResponse`: kept (for saves and for
    /// players who ask later), and given to everyone else.
    ///
    /// Any length: the client writes it as a stream whose item table is as
    /// long as its own slot list. PC's is 452 bytes (20 slots); only that was
    /// taken before, so a client with another slot count (the Quest build)
    /// had its loadout dropped: never saved, never shown to anyone.
    fn on_loadout(&mut self, from: SocketAddr, d: &[u8]) {
        let slot = self.peers.get(&from).and_then(|p| p.slot);
        if let Some(p) = self.peers.get_mut(&from) {
            if !p.loadout_unreadable_logged && msg::parse_loadout(d).is_none() {
                p.loadout_unreadable_logged = true;
                warn!(%from, len = d.len(), body = %hex_str(&d[..d.len().min(160)]), "loadout not in the known layout: shown to others but not saved");
            } else if d.len() != 452 && p.loadout.is_none() {
                debug!(%from, len = d.len(), "loadout of a non-PC length");
            }
            // A change after the first one is the player editing their cosmetics.
            let now = Instant::now();
            if let (Some(old), Some(new)) = (p.loadout.as_deref().and_then(msg::parse_loadout), msg::parse_loadout(d)) {
                for i in new.items.iter().filter(|i| !old.items.contains(i)) {
                    p.equipped(i.slot_type, i.equipped_item, now);
                }
            } else if p.loadout.is_none() && p.loadout_changed {
                // Equips came before it: saved, but not confirmed yet.
                p.loadout_edited(now);
            }
            p.loadout = Some(d.to_vec());
        }
        if let Some(slot) = slot {
            let waiting: Vec<SocketAddr> = self.parked_loadouts.iter().filter(|(_, s)| *s == slot).map(|(a, _)| *a).collect();
            self.parked_loadouts.retain(|(_, s)| *s != slot);
            for a in waiting {
                self.reliable_to(a, LOADOUT_RESPONSE, d);
            }
            // Everyone else gets the change too.
            self.relay_reliable(from, LOADOUT_RESPONSE, d, false);
        }
    }

    /// The player switched a cosmetic. That alone is the change: not every
    /// client sends a save request after it. Native passes it on to everyone
    /// else as it comes.
    fn on_item_equipped(&mut self, from: SocketAddr, d: &[u8]) {
        let q = |o: usize| u64::from_le_bytes(d[o..o + 8].try_into().expect("8"));
        let (slot_type, item) = (q(16), q(24));
        let Some(p) = self.peers.get_mut(&from) else { return };
        if p.slot != Some(usize::from(u16_at(d, 0))) || slot_type == 0 || item == 0 {
            debug!(%from, body = %hex_str(d), "equip for another player or of nothing: dropped");
            return;
        }
        if let Some(l) = p.loadout.as_mut() {
            msg::equip_in_loadout(l, slot_type, item);
        }
        p.equipped(slot_type, item, Instant::now());
        self.relay_reliable(from, ITEM_EQUIPPED, d, false);
    }

    /// A client's own lobby data (native): stored, and given to everyone,
    /// the sender included, under the sender's slot.
    fn on_entrant_data(&mut self, from: SocketAddr, d: &[u8]) {
        if d.len() < 18 {
            return;
        }
        let Some(p) = self.peers.get_mut(&from) else { return };
        let Some(slot) = p.slot else { return };
        let key = u64::from_le_bytes(d[8..16].try_into().expect("8"));
        let mut body = (slot as u64).to_le_bytes().to_vec();
        body.extend_from_slice(&d[8..d.len() - 2]);
        match p.entrant_data.iter_mut().find(|e| e.0 == key) {
            Some(e) => e.1 = body.clone(),
            None => p.entrant_data.push((key, body.clone())),
        }
        debug!(%from, slot, key = format_args!("{key:#018x}"), len = body.len(), "entrant data");
        self.relay_reliable(from, ENTRANT_DATA, &body, true);
    }

    /// Native's entrant data at a join: the newcomer's own header (and, with
    /// others present, its empty slot entry), then every earlier entrant's
    /// slot entry and data; the others hear the newcomer's slot entry.
    fn send_entrant_data_on_join(&mut self, addr: SocketAddr) {
        let Some(slot) = self.peers.get(&addr).and_then(|p| p.slot) else { return };
        let mut header = (slot as u64).to_le_bytes().to_vec();
        header.extend_from_slice(&ENTRANT_DATA_HEADER);
        let mut to_new = vec![header];
        let mut to_others = Vec::new();
        // (Not those it is told of later: `introduce` sends theirs.)
        let unseen = self.peers.get(&addr).map(|p| p.unseen.clone()).unwrap_or_default();
        let earlier: Vec<(usize, Vec<Vec<u8>>)> = self
            .peers
            .iter()
            .filter(|(a, p)| **a != addr && p.stage == Stage::Joined)
            .filter_map(|(_, p)| Some((p.slot?, p.entrant_data.iter().map(|e| e.1.clone()).collect())))
            .filter(|(s, _)| !unseen.contains(s))
            .collect();
        let slot_entry = entrant_slot_entry;
        if !earlier.is_empty() {
            to_new.push(slot_entry(slot, false));
            to_others.push(slot_entry(slot, true));
        }
        // Native's server sets the newcomer's `afk` itself, right after.
        let afk = entrant_afk(slot);
        to_new.push(afk.clone());
        to_others.push(afk);
        for (s, data) in earlier {
            to_new.push(slot_entry(s, true));
            to_new.extend(data);
        }
        for b in &to_new {
            self.reliable_to(addr, ENTRANT_DATA, b);
        }
        for b in &to_others {
            self.relay_reliable(addr, ENTRANT_DATA, b, false);
        }
    }

    fn on_entrant_state(&mut self, from: SocketAddr, d: Vec<u8>) {
        if d.len() < ENTRANT_HEADER {
            return;
        }
        self.relay_reliable(from, ENTRANT_STATE, &d, false);
        let Some(p) = self.peers.get_mut(&from) else { return };
        if p.entrant_header.is_none() {
            p.entrant_header = Some(d[..ENTRANT_HEADER].to_vec());
        }
        let mut first_id = false;
        if p.xpid.is_none() && d.len() >= 16 {
            let x = [u64::from_le_bytes(d[..8].try_into().expect("8")), u64::from_le_bytes(d[8..16].try_into().expect("8"))];
            p.xpid = Some(x);
            crate::upstream::note_entrant(p.entrant_id, x);
            first_id = true;
            // The join line only had the address: this ties it to a name.
            let name = p.entrant_header.as_deref().and_then(|h| h.get(60..96)).map(|n| n.split(|&b| b == 0).next().unwrap_or(&[])).unwrap_or(&[]);
            info!(
                addr = %from,
                slot = ?p.slot,
                name = %String::from_utf8_lossy(name),
                id = %crate::sns::XpId { platform: x[0], account: x[1] }.token(),
                entrant = %p.entrant_id,
                "player identified"
            );
        }
        p.entrant_latest = Some(d);
        p.entrant_states += 1;
        if p.entrant_states == 2 {
            if let Some(slot) = p.slot {
                let mut req = [0u8; 4];
                req[..2].copy_from_slice(&(slot as u16).to_le_bytes());
                req[2..].copy_from_slice(&p.generation.unwrap_or(0).to_le_bytes());
                p.deferred.push((2, LOADOUT_REQUEST, req.to_vec()));
            }
            // No SR15NetNewUnlocks on join. The native server sends it only for unlocks the player
            // is missing ("grant missing unlocks"); replaying the captured 227-item list marked every
            // one of them as a new unlock on each join, so clearing notifications never stuck.
            p.deferred.push((2, REFRESH_PROFILE, captured().refresh_profile.clone()));
            p.join_tail_in = Some(3);
            p.owner_resend_in = Some(3);
        }
        if first_id {
            self.restore_rejoiner(from);
        }
    }

    fn on_touch(&mut self, from: SocketAddr, d: &[u8]) {
        if d.len() < 0x30 {
            return;
        }
        let u32_at = |o: usize| u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]]);
        let seq = u16_at(d, 4);
        let acked = u16_at(d, 6);
        let sender = u32_at(8);
        let new_owner = u32_at(0x0c);
        let believed = u32_at(0x10);
        let entry_id = u32_at(0x14);
        let actor = &d[0x18..0x20];
        let stamp = u64::from_le_bytes(d[0x20..0x28].try_into().expect("8 bytes"));
        debug!(%from, seq, acked, sender, new_owner, believed, entry_id, "touch request");
        let exclusive = d[0x28] & 1 != 0;
        let idx = (sender & 0xffff) as usize;
        if idx >= MAX_SLOTS || (sender >> 16) == 0xffff {
            return;
        }
        // The object the entry belongs to is the request's first word (the
        // low half of its id): the lobby's props and disc (`b1c75c04`), its
        // second set (`d33d44b7`), the combat area. Sequence numbers and
        // entries are per object; the bytes at 0x18 are ff.. in every lobby
        // request, so keyed by them two objects' entry 0 were one entry, a
        // second object's requests were dropped as out of order, and every
        // grant was addressed to the level's object.
        let object = u32_at(0);
        let actor_id = u64::from(object);
        let last = self.touch_seq.get(&(idx, actor_id)).copied().unwrap_or(0);
        let want = ((u32::from(last) + 1) % 0xffff) as u16;
        if seq != want {
            debug!(%from, seq, want, actor = format_args!("{actor_id:016x}"), "touch request out of order (dropped)");
            // A request ahead of the expected one (the server missed one)
            // would have every later grab from this player dropped: after
            // three in a row, take its number as the new baseline.
            let ahead = seq.wrapping_sub(want) < 0x8000;
            let refused = self.peers.get_mut(&from).map(|p| {
                p.grabs_refused += 1;
                p.grabs_refused
            });
            if refused.is_some_and(|n| n >= GRABS_REFUSED_LOG) && self.arena_level {
                info!(%from, slot = idx, seq, want, ahead, refused, "grab requests dropped as out of order");
            }
            if !(ahead && refused.is_some_and(|n| n >= GRABS_REFUSED_LOG)) {
                return; // duplicate or out of order
            }
            info!(%from, slot = idx, seq, want, "grab requests out of step: resynced to this one");
        }
        self.touch_seq.insert((idx, actor_id), seq);
        // The christmas lobby numbers this object's entries its own way.
        let own = u64::from(self.own_season(from, object, entry_id)) << 32;
        let key = (actor_id | own, entry_id);
        let mut e = *self.touch.entry(key).or_insert(TouchEntry { owner: u32::MAX, stamp: 0, generation: 0, held: false, changed: None });
        // Arena (native, two clients): the disc's touch generation IS the
        // disc reset count. Each grant moves it on by one, a goal by one;
        // the grant carries it and the server stamps it into the holder's
        // forwarded transforms, which is how the other clients switch to
        // the new holder's disc.
        if self.arena_level {
            e.generation = (self.arena.disc_resets & 0xf) as u8;
        }
        let release = new_owner == u32::MAX;
        let target_ok = release || ((new_owner & 0xffff) < MAX_SLOTS as u32 && (new_owner >> 16) != 0xffff);
        // Before play (and between points) the disc is the server's: native
        // keeps it parked at centre and nobody can take it.
        // A private match before Start is free play: declined there, every
        // grab went by the disc states alone, whose reset count never moved,
        // so a second player's disc was ignored by the others.
        let locked = self.arena_level && !release && !self.arena.disc_free();
        // An object whose owner has left (props in a lobby, mostly) would stay
        // owned by a ghost: nobody's view of the owner or stamp could ever
        // match again. The server takes it back for whoever asks next.
        let owner_gone = e.owner != u32::MAX && !self.handle_present(e.owner);
        let goalie = self.arena_level && !release && !locked && new_owner == sender && self.goalie_wins(from, e.owner);
        // Safety net: the server names a holder who has the disc out of hand,
        // and other players, who see someone else (or nobody) holding it,
        // keep being refused. Their games never get the holder's disc, so
        // only the holder could take it. Past `STUCK_DISC` of that, the
        // next asker gets it.
        let mismatch = self.arena_level
            && !release
            && !locked
            && new_owner == sender
            && e.owner != u32::MAX
            && e.owner != sender
            && !e.held
            && believed != e.owner;
        if self.arena.stuck_since.is_some_and(|(owner, _)| owner != e.owner) {
            self.arena.stuck_since = None;
        }
        let stuck = mismatch && self.arena.stuck_since.is_some_and(|(_, s)| s.elapsed() >= STUCK_DISC);
        if mismatch && self.arena.stuck_since.is_none() {
            self.arena.stuck_since = Some((e.owner, Instant::now()));
        }
        let grant = target_ok
            && !locked
            && if release {
                sender == e.owner
            } else if owner_gone || (e.owner == sender && new_owner == sender) {
                // The owner's own request (a re-grab or a throw) always passes.
                true
            } else if !self.arena_level && believed != e.owner && e.changed.is_some_and(|t| t.elapsed() < TOUCH_SETTLE) {
                false
            } else if !self.arena_level && !e.held {
                // Lobby props and discs: a client stops owning what it threw
                // once it comes to rest, without telling anyone (native's
                // server simulates it from there; this one cannot). The entry
                // then still named the thrower, and everyone else, who
                // rightly believed nobody owned it, was declined until the
                // thrower touched it again. Only something in a hand is kept.
                true
            } else if goalie {
                debug!(%from, owner = e.owner, "goalie ping advantage: the defender's grab wins");
                true
            } else if stuck {
                info!(%from, slot = idx, owner = e.owner, believed, since_ms = self.arena.stuck_since.map(|(_, s)| s.elapsed().as_millis() as u64), "stuck disc: the server's holder is not who the others see; granted to the asker");
                true
            } else if believed == u32::MAX {
                e.owner == u32::MAX && (self.arena_level || (e.generation & 0xf) != 0xf)
            } else {
                // The requester's current view of the owner decides. The
                // stamp is that client's own clock (u32 at 0x20; 0x24.. holds
                // other bits), so it can't order two clients' requests, and
                // the owner's own requests (a throw: still its, no longer
                // exclusive) must always pass, as native grants them.
                // Arena: when nobody owns the disc (the server took it
                // back, or its holder left) a requester that still believes
                // in the last holder is granted too; declined, it showed the
                // disc in its hand and then lost it again.
                believed == e.owner || (self.arena_level && e.owner == u32::MAX)
            };
        debug!(%from, grant, actor = format_args!("{actor_id:016x}"), entry_id, owner = e.owner, new_owner, believed, stamp, owner_stamp = e.stamp, exclusive, locked, "touch decision");
        let mut reply = [0u8; 0x20];
        reply[0..8].copy_from_slice(&touch_object(object, self.info.level).to_le_bytes());
        reply[0x0c..0x10].copy_from_slice(&entry_id.to_le_bytes());
        reply[0x10..0x18].copy_from_slice(actor);
        reply[0x1a..0x1c].copy_from_slice(&seq.to_le_bytes());
        if let Some(p) = self.peers.get_mut(&from) {
            if grant {
                p.grabs_refused = 0;
            } else if !release {
                p.grabs_refused += 1;
            }
        }
        if grant {
            self.arena.stuck_since = None;
        } else if self.arena_level && !release {
            let refused = self.peers.get(&from).map_or(0, |p| p.grabs_refused);
            if refused == GRABS_REFUSED_LOG || (refused > GRABS_REFUSED_LOG && refused % 10 == 0) {
                info!(
                    %from,
                    slot = idx,
                    refused,
                    owner = e.owner,
                    believed,
                    held = e.held,
                    locked,
                    phase = ?self.arena.phase,
                    server_disc = self.arena.server_disc,
                    resets = self.arena.disc_resets,
                    granted_ms_ago = self.arena.granted_at.elapsed().as_millis() as u64,
                    "grabs refused in a row"
                );
            }
        }
        if grant {
            let prev_owner = e.owner;
            let ent = self.touch.get_mut(&key).expect("inserted");
            ent.generation = if self.arena_level {
                let g = ((u32::from(e.generation) + 1) % DISC_COUNTS) as u8;
                self.arena.disc_resets = u32::from(g);
                g
            } else {
                (ent.generation + 1) % super::props::GENERATIONS as u8
            };
            if self.arena_level && !release {
                // A joust is only won in the middle of the map, soon after a
                // launch from the centre: a disc grabbed after it drifted
                // or was knocked into a team's half is no joust.
                let depth = self.arena.last_disc.map_or(0, |d| d.2);
                let soon = self.arena.play_began.is_some_and(|t| t.elapsed() <= JOUST_WINDOW);
                let joust = std::mem::take(&mut self.arena.joust_open);
                if joust && !(depth.abs() <= JOUST_ZONE_MM && soon) {
                    debug!(depth, soon, "first grab after a centre launch, away from the middle: no joust");
                }
                if joust
                    && depth.abs() <= JOUST_ZONE_MM
                    && soon
                    && let Some(p) = self.slot_addr.get((new_owner & 0xffff) as usize).copied().flatten().and_then(|a| self.peers.get_mut(&a))
                {
                    p.extra.jousts_won += 1;
                    let blue = p.team == TEAM_BLUE;
                    if matches!(p.team, TEAM_BLUE | TEAM_ORANGE) {
                        self.arena.minor_call(0.0, || super::announcer::joust(blue));
                    }
                }
                self.note_takeover(from, new_owner, self.arena.disc_resets, stamp as u32);
                if self.arena.granted != new_owner {
                    self.arena.granted_at = Instant::now();
                }
                self.arena.granted = new_owner;
                self.arena.disc_heard = Instant::now();
                // Native (headbutt of the parked disc, 2026-11-16): the server
                // stops sending its own disc at the grant; the next disc state
                // the others get is the grantee's, under the new count. Ours
                // kept sending the parked disc, now with the new count, until
                // the grantee's state caught up: the others took that as the
                // current disc and ignored the grantee's (same count), so a
                // headbutted disc never moved for them until the next grab.
                if self.arena.server_disc && self.arena.frozen.is_none() {
                    self.arena.server_disc = false;
                    debug!(handle = new_owner, resets = self.arena.disc_resets, "disc granted: server stops publishing it");
                }
            }
            let ent = self.touch.get_mut(&key).expect("inserted");
            if ent.owner != new_owner {
                ent.changed = Some(Instant::now());
            }
            ent.owner = new_owner;
            ent.stamp = stamp;
            ent.held = exclusive && !release;
            reply[0x08..0x0c].copy_from_slice(&new_owner.to_le_bytes());
            // 0x10: exclusive grab. 0x20: the requester already held it
            // (native sets it on a re-grab; without it the client plays the
            // steal sound).
            let regrab = !release && prev_owner == new_owner;
            let flags = (u16::from(exclusive) << 4) | (u16::from(regrab) << 5) | u16::from(ent.generation & 0xf);
            reply[0x18..0x1a].copy_from_slice(&flags.to_le_bytes());
            // 0x1c..0x20 stays 0: native's 77 grants and declines in a public
            // match (2026-11-16 recording) all had 0 there.
            // Native (two-client capture): only the requester gets the
            // grant; the others learn from the holder's forwarded disc,
            // whose reset count the server moves on.
            self.reliable_to(from, TOUCH_GRANTED, &reply);
            if self.social {
                // What the last holder's game sent is no longer the object's.
                self.body_echo.retain(|k, _| !(k.1 == PHYSICS && k.2 == object && k.0 != from));
                let generation = self.touch.get(&key).map_or(0, |t| t.generation);
                let props = self.props_of(from, object, entry_id);
                if release {
                    props.on_release(from, object, entry_id, generation);
                } else {
                    props.on_grant(from, new_owner, object, entry_id, generation);
                }
            }
        } else {
            // A close call: someone else got the disc just before. Logged
            // with both pings, to see how often the lower ping decides it.
            if self.arena_level && !release && !locked && e.owner != u32::MAX && e.owner != sender {
                let since_ms = self.arena.granted_at.elapsed().as_millis();
                if since_ms < 200 {
                    let rtt_ms = |a: Option<SocketAddr>| a.and_then(|a| self.peers.get(&a)).and_then(|p| p.rtt_us()).map(|u| (u + 500) / 1000);
                    let owner_addr = self.slot_addr.get((e.owner & 0xffff) as usize).copied().flatten();
                    info!(
                        loser = sender & 0xffff,
                        loser_ping_ms = ?rtt_ms(Some(from)),
                        winner = e.owner & 0xffff,
                        winner_ping_ms = ?rtt_ms(owner_addr),
                        after_ms = since_ms,
                        disc_at = ?self.arena.disc_at,
                        "contested grab: declined"
                    );
                }
            }
            reply[0x08..0x0c].copy_from_slice(&e.owner.to_le_bytes());
            reply[0x18..0x1a].copy_from_slice(&u16::from(e.generation & 0xf).to_le_bytes());
            self.reliable_to(from, TOUCH_DECLINED, &reply);
        }
    }

    /// Goalie ping advantage (private: the RULES screen's GOALIE PING ADV;
    /// public: the host's `goalie_ping_advantage_public`): a defender
    /// grabbing the disc within `GOALIE_ZONE_MM` of their own goal wins over
    /// an opponent the server granted it less than the defender's round trip
    /// ago (at most `goalie_ping_window`): the defender could not have seen
    /// that grab yet when they made theirs.
    fn goalie_wins(&self, from: SocketAddr, owner: u32) -> bool {
        let on = if self.arena.private { self.arena.rules.goalie_ping_advantage() } else { self.arena.public().goalie_advantage };
        if !on || owner == u32::MAX {
            return false;
        }
        let Some(me) = self.peers.get(&from) else { return false };
        if !matches!(me.team, TEAM_BLUE | TEAM_ORANGE) {
            return false;
        }
        let owner_team = self.slot_addr.get((owner & 0xffff) as usize).copied().flatten().and_then(|a| self.peers.get(&a)).map(|p| p.team);
        if owner_team.is_none_or(|t| t == me.team || !matches!(t, TEAM_BLUE | TEAM_ORANGE)) {
            return false;
        }
        let Some([_, _, depth]) = self.arena.disc_at else { return false };
        // Blue defends the goal at -z, orange the one at +z.
        let toward_own = if me.team == TEAM_BLUE { -depth } else { depth };
        if toward_own < super::stats::GOAL_DEPTH - GOALIE_ZONE_MM {
            return false;
        }
        let window_us = (self.arena.public().goalie_window_ms.max(0.0) * 1000.0) as u128;
        let rtt_us = me.rtt_us().map_or(0, u128::from);
        self.arena.granted_at.elapsed().as_micros() < rtt_us.min(window_us)
    }

    /// A grant in play that takes the disc from another player: kept so that
    /// player's late states are ordered against it ([`Takeover`]). `seen` is
    /// the stamp of the holder's disc state the catcher last saw (the touch
    /// request's 0x20), logged with how far behind the server's that was.
    fn note_takeover(&mut self, from: SocketAddr, to: u32, generation: u32, seen: u32) {
        let prev = self.arena.granted;
        self.arena.takeover = None;
        if prev == u32::MAX
            || prev == to
            || self.arena.phase != Phase::Playing
            || self.arena.frozen.is_some()
            || self.arena.server_disc
            || !self.handle_present(prev)
        {
            return;
        }
        let now = Instant::now();
        let rtt = self.peers.get(&from).and_then(|p| p.rtt_us());
        let held = self.arena.holder_state.as_deref().is_some_and(|h| h[25] & 0xf == 2);
        let view_behind_ms = self.arena.holder_state.as_deref().map(|h| (u32::from_le_bytes([h[8], h[9], h[10], h[11]]).wrapping_sub(seen) as i32) / 1000);
        debug!(from = prev & 0xffff, to = to & 0xffff, held, catcher_rtt_ms = ?rtt.map(|u| u / 1000), ?view_behind_ms, disc_at = ?self.arena.disc_at, "disc taken from another player");
        let Some(rtt) = rtt else { return };
        let half = Duration::from_micros(u64::from(rtt.min(TAKEOVER_MAX_RTT_US) / 2));
        self.arena.takeover = Some(Takeover { from: prev, to, generation, touched_at: now.checked_sub(half).unwrap_or(now), until: now + TAKEOVER_WINDOW });
    }

    /// A disc state from the player the disc was just taken from: if, on the
    /// server's clock, it is from before the catch, it is used as though it
    /// had arrived before the grant. It is not forwarded (the others already
    /// follow the catcher's count); it can only score a goal, which then
    /// stands over the catch.
    fn replay_before_takeover(&mut self, from: SocketAddr, handle: u32, d: &[u8]) {
        let Some(t) = self.arena.takeover else { return };
        let now = Instant::now();
        if now > t.until || self.arena.phase != Phase::Playing || self.arena.frozen.is_some() || self.arena.server_disc || t.to != self.arena.granted {
            self.arena.takeover = None;
            return;
        }
        if t.from != handle {
            return;
        }
        let Some(rtt) = self.peers.get(&from).and_then(|p| p.rtt_us()) else {
            self.arena.takeover = None;
            return;
        };
        let half = Duration::from_micros(u64::from(rtt.min(TAKEOVER_MAX_RTT_US) / 2));
        if now.checked_sub(half).unwrap_or(now) > t.touched_at {
            // From after the catch: the catch stands; the rest are dropped.
            self.arena.takeover = None;
            return;
        }
        let catcher = std::mem::replace(&mut self.arena.granted, handle);
        self.observe_disc(from, d);
        self.arena.granted = catcher;
        if self.arena.frozen.is_some() {
            // The goal's count must also be ahead of the catcher's, whose
            // client holds the disc at the count it was granted: else it
            // kept its own and never moved to the disc pinned in the goal.
            if !resets_ahead(self.arena.disc_resets, t.generation) {
                self.arena.disc_resets = (t.generation + 1) % DISC_COUNTS;
            }
            self.arena.takeover = None;
            debug!(scorer = handle & 0xffff, catcher = t.to & 0xffff, resets = self.arena.disc_resets, "lag compensation: the disc was in the goal before it was caught; the goal stands");
        }
    }

    /// After a goal the disc never moves until the relaunch. A game whose
    /// own disc count is not behind the server's keeps flying its own copy
    /// (a lagging player's, mid-grab at the goal): the disc moved in the
    /// goal for them and whoever they then sent it to. When one reports the
    /// disc off the pin, the server's count goes past theirs, so their game
    /// snaps to the pinned disc (at most twice a second).
    fn keep_pinned(&mut self, from: SocketAddr, pin: (i32, i32, i32), at: [i32; 3], count: u32) {
        let off = [at[0] - pin.0, at[1] - pin.1, at[2] - pin.2].iter().map(|v| (*v as f32 / 1000.0).powi(2)).sum::<f32>().sqrt();
        if off < PIN_SLIP_M || resets_ahead(self.arena.disc_resets, count) {
            return;
        }
        if self.arena.pin_bumped.is_some_and(|t| t.elapsed() < PIN_REBUMP) {
            return;
        }
        self.arena.pin_bumped = Some(Instant::now());
        self.arena.disc_resets = (count + 1) % DISC_COUNTS;
        info!(%from, off_m = off, count, resets = self.arena.disc_resets, "a game moved the disc pinned in the goal: count moved past theirs");
    }

    /// A player handle (`gen << 16 | slot`) still names a joined player.
    fn handle_present(&self, h: u32) -> bool {
        let slot = (h & 0xffff) as usize;
        let Some(addr) = self.slot_addr.get(slot).copied().flatten() else { return false };
        self.peers.get(&addr).is_some_and(|p| p.stage == Stage::Joined && p.generation.is_none_or(|g| u32::from(g) == h >> 16))
    }

    fn observe_disc(&mut self, from: SocketAddr, d: &[u8]) {
        let Some((owner, x, y, depth)) = msg::disc_transform(d) else { return };
        self.arena.disc_at = Some([x, y, depth]);
        if let Some(p) = self.peers.get_mut(&from) {
            p.disc_seen += 1;
            p.disc_max_depth = p.disc_max_depth.max(depth.abs());
            if p.disc_seen % 200 == 1 {
                debug!(%from, owner, x, y, depth, seen = p.disc_seen, max_depth = p.disc_max_depth, armed = self.arena.goals_armed, phase = ?self.arena.phase, "disc sample");
            }
        }
        if depth.abs() >= 30_000 {
            debug!(owner, x, y, depth, armed = self.arena.goals_armed, phase = ?self.arena.phase, "disc near a goal plane");
        }
        // While the server holds the disc (goal, relaunch) clients' copies
        // are ignored; in play, the first player to hold it takes it over.
        let free_play = (self.arena.private && self.arena.phase == Phase::Waiting) || self.arena.disc_loose;
        if let Some(pin) = self.arena.frozen {
            self.keep_pinned(from, pin, [x, y, depth], u32::from(d[24]) & 0xf);
            return;
        }
        if self.arena.server_disc && self.arena.phase != Phase::Playing && !free_play {
            return;
        }
        // The disc's owner simulates it; every other client's copy is a
        // stale prediction (it still names the last owner it knew), so only
        // the owner's own transform counts. This also keeps two clients from
        // flipping the owner back and forth.
        let Some(sender) = self.peers.get(&from) else { return };
        if sender.slot != Some(usize::from(owner)) {
            return;
        }
        let (owner_gen, owner_team) = (sender.generation.unwrap_or(0), sender.team);
        let client_count = u32::from(d[24]) & 0xf;
        // A client that has not yet caught up to the server's reset count
        // still shows its old disc: it can't take the server's over.
        if self.arena.server_disc && (client_count % DISC_COUNTS + DISC_COUNTS - self.arena.disc_resets % DISC_COUNTS) % DISC_COUNTS >= 8 {
            return;
        }
        let handle = (u32::from(owner_gen) << 16) | u32::from(owner);
        // A player who moved the disc without a grab (a headbutt)
        // now simulates it, but the reset count has not moved, so the others
        // would ignore that player's disc: move it past the player's own.
        // The same when it is the server's disc that was taken (parked in
        // play): the others hold the server's disc at the server's count.
        // The touch table follows, or the others' grabs from this player
        // (whom they now see as the owner) would all be declined.
        if self.arena.disc_free() && handle != self.arena.granted && (self.arena.server_disc || handle != self.arena.disc_owner) {
            // Just after the launch, a disc far from the server's spawn is a
            // game's own stale copy (a private match's first start: one kept
            // its waiting-room disc, 10 m off, and everyone snapped to it).
            // The server's disc stays; that game snaps to it.
            if self.arena.server_disc && stale_copy(self.arena.play_began, (x, y, depth), self.arena.server_disc_pos()) {
                debug!(slot = owner, x, y, depth, "a disc far from the spawn just after the launch: kept the server's");
                return;
            }
            self.arena.disc_resets = (client_count + 1) % DISC_COUNTS;
            self.arena.granted = handle;
            self.arena.disc_heard = Instant::now();
            for e in self.touch.values_mut() {
                e.owner = handle;
                e.held = false;
            }
            debug!(slot = owner, resets = self.arena.disc_resets, "disc taken without a grab (headbutt?): others snap to it");
        }
        // Safety net (a disc unsynced for everyone at once, 2026-12): the
        // holder's game counts past the server's. Its states go out stamped
        // with the server's lower count, which every other game ignores: the
        // disc stands still for them while it moves for the holder, for
        // good. A few such states in a row: the server's count moves past
        // the holder's, as for a headbutt, and everyone snaps to its disc.
        if handle == self.arena.granted && !self.arena.server_disc && resets_ahead(client_count, self.arena.disc_resets) {
            self.arena.holder_ahead = self.arena.holder_ahead.saturating_add(1);
            if self.arena.holder_ahead >= HOLDER_AHEAD_STATES {
                let was = self.arena.disc_resets;
                self.arena.disc_resets = (client_count + 1) % DISC_COUNTS;
                self.arena.holder_ahead = 0;
                info!(slot = owner, holder_count = client_count, was, resets = self.arena.disc_resets, "disc desync: the holder's count was ahead of the server's; moved past it so everyone snaps to the holder's disc");
            }
        } else {
            self.arena.holder_ahead = 0;
        }
        self.arena.client_resets = Some(client_count);
        self.arena.disc_owner = handle;
        if self.arena.server_disc && (self.arena.phase == Phase::Playing || free_play) {
            self.arena.server_disc = false;
            debug!(slot = owner, "player took the disc; server stops publishing it");
        }
        if self.arena.phase != Phase::Playing {
            // Free play: where the disc is, should its holder leave.
            self.arena.last_disc = Some((x, y, depth));
            return;
        }
        let prev = self.arena.last_disc.replace((x, y, depth));
        let entered = self.arena.enters_goal(prev, (x, y, depth));
        let now = self.now_us();
        // Client disc state word, second byte (native 2026-11-11): 2 in a
        // hand, 0 after a throw, 4 after a hit (a headbutt; from
        // the grant of a request with the hit bit to the next grab).
        let st = u32::from_le_bytes([d[24], d[25], d[26], d[27]]);
        let (held, hit) = match (st >> 8) & 0xf {
            2 => (Some(true), false),
            0 => (Some(false), false),
            4 => (Some(false), true),
            _ => (None, false),
        };
        if owner_team == TEAM_BLUE || owner_team == TEAM_ORANGE {
            let client_us = u32::from_le_bytes([d[8], d[9], d[10], d[11]]);
            self.arena.tracker.sample(now, Some(client_us), owner, owner_team, [x, y, depth], held, hit);
            for (slot, speed) in std::mem::take(&mut self.arena.tracker.throw_speeds) {
                if speed > super::checks::MAX_THROW_SPEED + super::checks::THROW_SPEED_MARGIN
                    && let Some(addr) = self.slot_addr.get(usize::from(slot)).copied().flatten()
                {
                    self.gear.flag_throw(addr, speed);
                }
            }
        }
        self.apply_credits();
        if !self.arena.goals_armed {
            return;
        }
        let Some((goal_idx, hit)) = entered else { return };
        self.score_goal(goal_idx, hit, owner, Some(owner_team), true);
    }

    /// The disc the server flies went into a goal: it counts as it would had
    /// the thrower's game still been sending it. `d`: the disc state that
    /// just went out.
    fn score_flown_shot(&mut self, goal_idx: usize, hit: [i32; 3], d: &[u8]) {
        let Some(FlownShot { tracker, handle }) = self.arena.shot.take() else { return };
        let last = tracker.owner_and_team();
        let (owner, team) = last.map_or((u16::MAX, None), |(s, t)| (s, Some(t)));
        // Whoever has left (or taken their slot since) gets no credit.
        let here = self.handle_present(handle) && handle & 0xffff == u32::from(owner);
        self.arena.tracker = tracker;
        self.arena.disc_owner = if here { handle } else { u32::MAX };
        self.arena.holder_state = Some(d.to_vec());
        self.score_goal(goal_idx, hit, owner, team, here);
        if self.arena.frozen.is_none() {
            // Not one that counts (an own goal, a 2-pointer turned off): it
            // flies on.
            self.arena.shot = Some(FlownShot { tracker: std::mem::take(&mut self.arena.tracker), handle });
            self.arena.disc_owner = u32::MAX;
            self.arena.holder_state = None;
        }
    }

    /// The disc went into goal `goal_idx` at `hit` (mm), last with `owner`:
    /// scored if this match's rules count it. `here`: the owner is still in
    /// the match, to be credited.
    fn score_goal(&mut self, goal_idx: usize, hit: [i32; 3], owner: u16, owner_team: Option<u8>, here: bool) {
        let now = self.now_us();
        // Orange's goal (index 1) is where blue scores.
        let blue_scored = goal_idx == 1;
        // A bumper shot (thrown at an opponent who headbutts it into their
        // own goal) is the thrower's goal, not an own goal.
        let scoring_team = if blue_scored { TEAM_BLUE } else { TEAM_ORANGE };
        let own_goal = owner_team.is_some_and(|t| (t == TEAM_BLUE) != blue_scored) && !self.arena.tracker.bumper(scoring_team);
        // Own goals: public matches follow mp_arena_rules (stock: never), private ones the RULES screen.
        let self_goals = if self.arena.private { self.arena.rules.self_goaling() } else { self.arena.public().self_goals };
        if own_goal && !self_goals {
            info!(slot = owner, private = self.arena.private, "own goal with self goaling off: not counted");
            return;
        }
        // This server's scoring rules: a goal from a zone that doesn't count
        // goes on through, as an own goal does with self goaling off.
        #[allow(unused_mut)]
        let mut scoring = self.arena.public().scoring(self.arena.private);
        #[cfg(test)]
        if let Some(sc) = self.scoring_for_test {
            scoring = sc;
        }
        if !own_goal
            && let Some(d) = self.arena.tracker.shot_distance(hit, scoring_team)
            && scoring.points(d).is_none()
        {
            info!(slot = owner, distance_m = d, private = self.arena.private, "2-point goal with 2-pointers off: not counted, the disc goes on");
            return;
        }
        let mut g = self.arena.tracker.goal(now, hit, if blue_scored { TEAM_BLUE } else { TEAM_ORANGE }, &scoring);
        if !here {
            self.arena.tracker.credits.retain(|(s, _)| *s != owner);
            g.scorer = g.scorer.filter(|s| *s != owner);
        }
        self.apply_credits();
        let mut hat_trick = false;
        if g.goal_type != super::stats::GOAL_SELF {
            let slot = g.scorer.map(usize::from).unwrap_or((self.arena.disc_owner & 0xffff) as usize);
            if let Some(p) = self.slot_addr.get(slot).copied().flatten().and_then(|a| self.peers.get_mut(&a)) {
                let goals = p.stats.get(Stat::Goals);
                p.extra.goal(g.points, g.goal_type, goals);
                hat_trick = goals > 0 && goals % 3 == 0;
            }
        }
        self.arena.next_goal_call = Some(super::announcer::goal_call(g.points, g.goal_type, hat_trick));
        let mut rec = [0u8; 28];
        rec[0..2].copy_from_slice(&u16::from(!blue_scored).to_le_bytes());
        rec[2..4].copy_from_slice(&(g.points as u16).to_le_bytes());
        rec[4..6].copy_from_slice(&g.goal_type.to_le_bytes());
        let handle_of = |s: Option<u16>| {
            s.and_then(|s| self.slot_addr.get(usize::from(s)).copied().flatten())
                .and_then(|a| self.peers.get(&a))
                .map(|p| (u32::from(p.generation.unwrap_or(0)) << 16) | p.slot.unwrap_or(0) as u32)
        };
        let scorer = handle_of(g.scorer).unwrap_or(self.arena.disc_owner);
        rec[6..10].copy_from_slice(&scorer.to_le_bytes());
        let assister = handle_of(g.assister).unwrap_or(u32::MAX);
        rec[10..14].copy_from_slice(&assister.to_le_bytes());
        // Native: disc speed (m/s), release-to-goal distance (m), seconds of
        // play this round.
        rec[16..20].copy_from_slice(&g.speed.to_le_bytes());
        rec[20..24].copy_from_slice(&g.distance.to_le_bytes());
        rec[24..28].copy_from_slice(&(self.arena.round_clock - self.arena.clock).to_le_bytes());
        for a in self.joined() {
            self.reliable_to(a, POST_SCORE, &rec);
        }
        let log = self.goal_log(&g, blue_scored, (self.arena.disc_owner & 0xffff) as u16);
        self.fleet_out.push(log);
        // Native: the server takes the disc and pins it where it entered the
        // goal box, bumping the reset count so clients snap to it.
        self.arena.frozen = Some((hit[0], hit[1], hit[2]));
        self.arena.parked = None;
        self.arena.bump_resets();
        self.arena.server_disc = true;
        // Native (hoster match, goal at 324.257 s): the server's first disc
        // state after the goal is still the flying disc (the scorer's last
        // state, owner none, the new count, high nibble 0); the pinned one
        // follows ~25 ms later. The spectator HUD's disc speed reads that
        // first state: ours sent the pinned disc at once and it showed 0 m/s.
        self.arena.goal_watch = Some((Instant::now() + GOAL_WATCH, 0));
        if self.tape.is_some() {
            let name = |s: Option<u16>| {
                s.and_then(|s| self.slot_addr.get(usize::from(s)).copied().flatten()).and_then(|a| self.peers.get(&a)).map(peer_name).unwrap_or_default()
            };
            let (scorer, assist) = (name(Some(g.scorer.unwrap_or((self.arena.disc_owner & 0xffff) as u16))), name(g.assister));
            let clock = self.arena.clock;
            if let Some(t) = self.tape.as_mut() {
                t.summary.goals.push(super::replay::GoalLine {
                    at_s: t.rec.elapsed_s(),
                    clock,
                    blue: blue_scored,
                    kind: goal_type_name(g.goal_type, g.points),
                    points: g.points,
                    scorer: scorer.clone(),
                    assist: assist.clone(),
                    speed: g.speed,
                    distance: g.distance,
                });
                t.last_score = Some(super::replay::LastScore {
                    blue: blue_scored,
                    points: g.points.min(255) as u8,
                    goal_type: replay_goal_type(g.goal_type),
                    scorer,
                    assist,
                    speed: g.speed,
                    distance: g.distance,
                });
            }
        }
        self.arena.goal_flight = if self.arena.holder_state.is_some() { (frame_hz() / 40).max(1) as u32 } else { 0 };
        self.arena.disc_live = false;
        self.arena.last_disc = None;
        // Native bumps the touch generation once per goal (grants 2 -> 4
        // across goal 1); the clients bump theirs too.
        for e in self.touch.values_mut() {
            e.owner = u32::MAX;
            e.generation = (e.generation + 1) % 15;
        }
        self.arena.tracker.reset();
        self.arena.goal(self.arena.tick, blue_scored, g.points);
        // An overtime goal (private), or the lead reaching the mercy margin
        // (private: the rule; public: always 12), ends the round once the
        // celebration has played. Public has one round, so that ends the match.
        {
            let margin = if self.arena.private { self.arena.rules.mercy_margin() } else { Some(self.arena.public().mercy_margin) };
            let mercy = margin.filter(|&m| self.arena.blue.abs_diff(self.arena.red) >= m);
            if mercy.is_some() && !self.arena.overtime {
                // Mercy ends the match at once: the score events of this
                // goal go out, then match over (boards and clock read
                // MERCY), with no 15 s goal celebration first.
                let g = self.arena.tick;
                self.arena.schedule.retain(|(at, _)| *at <= g);
                self.arena.at(g + 1, Act::EndRound);
                self.arena.round_live = false;
                info!(margin = ?mercy, "mercy: match ends now");
            } else if self.arena.overtime {
                let end = self.arena.celebration_end(self.arena.tick);
                self.arena.schedule.retain(|(at, _)| *at < end);
                self.arena.at(end, Act::EndRound);
                self.arena.round_live = false;
                info!(margin = ?mercy, overtime = self.arena.overtime, "round decided by this goal");
            }
        }
        info!(blue = self.arena.blue, orange = self.arena.red, points = g.points, scorer = owner, assister = ?g.assister, speed = g.speed, distance = g.distance, "goal");
    }

    /// For `GOAL_WATCH` after a goal: a client's disc state, logged (the
    /// first 60, then every 30th). None is forwarded while the server pins
    /// the disc; this shows who still moves it, and under which count.
    fn watch_goal_disc(&mut self, from: SocketAddr, owner: u16, pos: [i32; 3], d: &[u8]) {
        let Some((until, n)) = self.arena.goal_watch.as_mut() else { return };
        if Instant::now() >= *until {
            self.arena.goal_watch = None;
            return;
        }
        *n += 1;
        let n = *n;
        if n <= 60 || n % 30 == 0 {
            let slot = self.peers.get(&from).and_then(|p| p.slot);
            info!(
                n,
                from_slot = ?slot,
                owner,
                pos = ?pos,
                pinned = ?self.arena.frozen,
                resets = d[24] & 0xf,
                server_resets = self.arena.disc_resets & 0xf,
                high = d[24] >> 4,
                state = d[25],
                server_disc = self.arena.server_disc,
                phase = ?self.arena.phase,
                "after goal: a client's disc state (not forwarded while pinned)"
            );
        }
    }

    /// Move the tracker's stat credits onto the players.
    fn apply_credits(&mut self) {
        use super::announcer as an;
        for slot in std::mem::take(&mut self.arena.tracker.clears) {
            if let Some(p) = self.peers.values_mut().find(|p| p.slot == Some(usize::from(slot))) {
                p.extra.clears += 1;
                let blue = p.team == TEAM_BLUE;
                let a = &mut self.arena;
                if a.tick >= a.clear_quiet_until && a.minor_call(0.0, || an::clear(blue)) {
                    a.clear_quiet_until = a.tick + (an::CLEAR_COOLDOWN_S * frame_hz() as f32) as u64;
                }
            }
        }
        let pickups = std::mem::take(&mut self.arena.tracker.pickups);
        if !std::mem::take(&mut self.arena.tracker.long_passes).is_empty() {
            self.arena.announce_pass();
        }
        for (slot, stat) in std::mem::take(&mut self.arena.tracker.credits) {
            if let Some(p) = self.peers.values_mut().find(|p| p.slot == Some(usize::from(slot))) {
                p.stats.add(stat, 1);
                debug!(slot, ?stat, total = p.stats.get(stat), "stat");
                let team = p.team;
                if matches!(stat, Stat::Steals | Stat::Interceptions) && pickups.iter().any(|&(s, _)| s == slot) {
                    // A loose disc picked up, not one taken from a hand.
                    self.arena.shot_due = None;
                    self.arena.minor_call(0.0, || an::possession(team == TEAM_BLUE));
                } else {
                    self.arena.announce_stat(stat, team);
                }
            }
        }
        // Off the goal frame: native never calls HIT_POST (no native
        // server in 16 client logs ever played one; ours did 60+ times).
        // The shot-on-goal miss call still answers it.
        self.arena.tracker.posts.clear();
    }

    /// `SR15StunPlayerMsg` from the stunner's client: one stun. The body
    /// layout is unrecorded, so a burst within 0.5 s counts once.
    /// The stun's victim (`u16` slot at 0) is watching, not playing.
    /// A punch on someone PHASE SHIFT makes stun-immune.
    fn stun_victim_is_phased(&self, d: &[u8]) -> bool {
        let Some(b) = d.get(0..2) else { return false };
        let slot = usize::from(u16::from_le_bytes([b[0], b[1]]));
        self.peers.iter().any(|(a, p)| p.slot == Some(slot) && self.gear.immune(a, "stun_imm"))
    }

    fn stun_victim_is_spectator(&self, d: &[u8]) -> bool {
        let Some(b) = d.get(0..2) else { return false };
        let slot = usize::from(u16::from_le_bytes([b[0], b[1]]));
        self.peers.values().any(|p| p.slot == Some(slot) && matches!(p.team, TEAM_SPECTATOR | TEAM_MODERATOR))
    }

    /// `SR15NetPlayerEquipmentUpdate`: relayed to the others, as native. Each
    /// one also gets the sender everyone else's latest: native (all four
    /// combat client recordings, 2026-11-16) answers every update, not just a
    /// newcomer's first, within 0.1-0.3 s with each other player's. A client
    /// sends one at each spawn and round start and forgets the others' gear
    /// then; answered only the first time, nobody saw anyone else's guns,
    /// tac mods or weapon arm (hand swap) after that (2026-11-20 recording),
    /// only their shots.
    fn on_equipment(&mut self, from: SocketAddr, d: &[u8]) {
        let sender = self.peers.get(&from).and_then(|p| p.slot);
        for (a, p) in self.peers.iter_mut() {
            if *a != from && p.stage == Stage::Joined && p.spawned() && !p.hides(sender) {
                p.t.queue_reliable(EQUIPMENT, d);
            }
        }
        self.gear.set_equipment(from, d);
        let Some(p) = self.peers.get_mut(&from) else { return };
        let first = p.equipment.replace(d.to_vec()).is_none();
        // Native's server marks the player spawned (entrant data, to everyone).
        if first && let Some(slot) = p.slot {
            let mut spawned = (slot as u64).to_le_bytes().to_vec();
            spawned.extend_from_slice(&ENTRANT_KEY_SPAWNED.to_le_bytes());
            let mut status = (slot as u64).to_le_bytes().to_vec();
            status.extend_from_slice(&ENTRANT_KEY_MM_STATUS.to_le_bytes());
            status.extend_from_slice(&ENTRANT_MM_STATUS_VALUE);
            self.relay_reliable(from, ENTRANT_DATA, &spawned, true);
            self.relay_reliable(from, ENTRANT_DATA, &status, true);
        }
        if first {
            debug!(%from, "spawned: other players' bodies now sent to it");
        }
        // (Those it has not been told of yet: with their introduction.)
        let unseen = self.peers.get(&from).map(|p| p.unseen.clone()).unwrap_or_default();
        let others: Vec<Vec<u8>> = self
            .peers
            .iter()
            .filter(|(a, p)| **a != from && p.stage == Stage::Joined && !p.slot.is_some_and(|s| unseen.contains(&s)))
            .filter_map(|(_, p)| p.equipment.clone())
            .collect();
        debug!(%from, players = others.len(), "equipment of the others sent back");
        for e in others {
            self.reliable_to(from, EQUIPMENT, &e);
        }
    }

    /// Whether a stun from `who` is dropped: in the social lobby outside the
    /// brawler room (arena stun and block) and the combat area (its stun
    /// ordnance); in the arena while the hold is on (goal celebrations, round
    /// and match ends). The client's own cease fire (`VAR_HOLD`) is lifted in
    /// the brawler room only.
    fn cease_fire_for(&self, who: SocketAddr) -> bool {
        if self.social {
            return !self.gear.may_fight(who) && !self.gear.stun_allowed(who, &[]);
        }
        self.arena_level && self.arena.flags.iter().any(|&(h, v)| h == VAR_HOLD && v == 1)
    }

    /// An arena check's flag: counted and logged, with who it is.
    fn log_check(&mut self, from: SocketAddr, flag: super::checks::Flag, why: &str) {
        let Some(p) = self.peers.get(&from) else { return };
        let who = format!("{} (slot {:?}, ping {:?} ms): {why}", peer_name(p), p.slot, p.t.ping_us().map(|u| (u + 500) / 1000));
        self.gear.flag_arena(from, flag, &who);
    }

    fn check_body(&mut self, from: SocketAddr, d: &[u8]) {
        if super::checks::mode() == super::checks::Mode::Off {
            return;
        }
        let Some(b) = super::replay::decode_body(d) else { return };
        let pushed = self.peers.get(&from).is_some_and(|p| p.pushed_until.is_some_and(|t| Instant::now() < t));
        if let Some((flag, why)) = self.arena_checks.body(from, b.pos, b.vel, pushed, Instant::now()) {
            self.log_check(from, flag, &why);
        }
    }

    /// A disc state from the player who has it, in play.
    fn check_disc(&mut self, from: SocketAddr, d: &[u8]) {
        if super::checks::mode() == super::checks::Mode::Off || d.len() != 64 || self.arena.phase != Phase::Playing {
            return;
        }
        let Some(b) = super::replay::decode_body(d) else { return };
        let hands = self.peers.get(&from).and_then(|p| {
            let body = super::replay::decode_body(p.tape_body.as_ref()?)?.pos;
            let (l, r) = hand_positions(p.tape_body.as_ref(), p.tape_pose.as_ref())?;
            Some([l, r].map(|h| (h, (0..3).map(|i| (h[i] - body[i]).powi(2)).sum::<f32>().sqrt())))
        });
        let stamp = u32::from_le_bytes([d[8], d[9], d[10], d[11]]);
        if let Some((flag, why)) = self.arena_checks.disc(from, d[25] & 0xf, stamp, b.pos, b.vel, hands, Instant::now()) {
            self.log_check(from, flag, &why);
        }
    }

    fn on_stun(&mut self, from: SocketAddr, d: &[u8]) {
        if !self.arena_level || self.arena.phase != Phase::Playing {
            return;
        }
        let Some(p) = self.peers.get_mut(&from) else { return };
        if p.last_stun.is_some_and(|t| t.elapsed() < Duration::from_millis(500)) {
            return;
        }
        p.last_stun = Some(Instant::now());
        let hands = hand_positions(p.tape_body.as_ref(), p.tape_pose.as_ref());
        // `[victim slot u16][gen u16][attacker slot u16]..`
        if super::checks::mode() != super::checks::Mode::Off
            && d.len() >= 8
            && let Some((l, r)) = hands
            && let Some(victim) = self.slot_addr.get(usize::from(u16_at(d, 0))).copied().flatten()
            && let Some((flag, why)) = self.arena_checks.stun(victim, [l, r], Instant::now())
        {
            self.log_check(from, flag, &why);
        }
        let Some(p) = self.peers.get_mut(&from) else { return };
        p.stats.add(Stat::Stuns, 1);
        debug!(%from, slot = ?p.slot, stuns = p.stats.get(Stat::Stuns), len = d.len(), body = %hex_str(d), "stun");
        self.arena.announce_stun();
    }

    // ── Departures ─────────────────────────────────────────────────────────

    fn remove_peer(&mut self, addr: SocketAddr, code: pb::lobby_entrant_removed_message::Code) {
        self.veil_bcast.remove(&addr);
        self.drop_peer(addr, Some(code));
    }

    fn drop_peer(&mut self, addr: SocketAddr, code: Option<pb::lobby_entrant_removed_message::Code>) {
        let Some(p) = self.peers.remove(&addr) else { return };
        if let Some(t) = self.gear.take_tally(addr).filter(|_| self.combat.is_some()) {
            info!(%addr, slot = p.slot, shot_at = t.shot_at, damage_taken = t.damage_taken.round(), deaths = t.deaths, dropped_immune = t.dropped_immune, dropped_spawning = t.dropped_spawning, dropped_team = t.dropped_team, shots_on_nobody = t.shots_on_nobody, phase_shifts = t.phase_shifts, repair_matrices = t.repair_matrices, healed = t.healed.round(), "combat: what reached this player");
        }
        if self.close_at.is_some() && self.return_ev.is_some() {
            self.sent_back.insert(addr.ip());
        }
        self.balance_wait.remove(&addr);
        // Their gear stations are freed for everyone still here.
        for o in self.gear.forget(addr) {
            self.send_gear(addr, o);
        }
        self.props.forget(addr);
        if let Some(x) = self.xmas_props.as_mut() {
            x.forget(addr);
        }
        self.arena_checks.forget(addr);
        // Saved again on the way out even when already saved: the backend may
        // have written its own older copy of the profile since.
        if p.loadout_save_at.is_some() || p.loadout_changed {
            let lobby = self.info.lobby.to_string();
            self.fleet_out.extend(loadout_save(&lobby, &p, "leaving"));
        }
        if let Some(slot) = p.slot {
            self.slot_addr[slot] = None;
            let mut removed = [0u8; 16];
            removed[..8].copy_from_slice(&(slot as u64).to_le_bytes());
            removed[8..].copy_from_slice(&8u64.to_le_bytes());
            // (A game never told of them has nobody to remove.)
            self.reliable_to_those_seeing(slot, ENTRANT_REMOVED, &removed);
            for q in self.peers.values_mut() {
                q.unseen.retain(|s| *s != slot);
            }
            self.parked_loadouts.retain(|(a, s)| *a != addr && *s != slot);
            self.roster_dirty = true;
        }
        if p.stage != Stage::Handshake {
            self.fleet_out.push(env(Em::LobbyEntrantRemoved(pb::LobbyEntrantRemovedMessage {
                lobby_session_id: self.info.lobby.to_string(),
                entrant_id: p.entrant_id.to_string(),
                code: code.unwrap_or(pb::lobby_entrant_removed_message::Code::Disconnected) as i32,
            })));
        }
        if !self.social
            && self.close_at.is_none()
            && matches!(p.team, TEAM_BLUE | TEAM_ORANGE)
            && let Some(x) = p.xpid
        {
            let now = Instant::now();
            self.departed.retain(|_, d| now.saturating_duration_since(d.at) <= REJOIN_WINDOW);
            self.departed.insert(x, Departed { at: now, team: p.team, stats: p.stats, extra: p.extra, cstats: p.cstats });
        }
        let l = p.t.stats;
        info!(%addr, slot = p.slot, players = self.player_count(), ping_ms = ?p.t.ping_us().map(|u| (u + 500) / 1000), loss_pct = format_args!("{:.1}", l.loss_pct()), net_loss_pct = format_args!("{:.1}", l.net_loss_pct()), late = l.mb_late, resends = l.resends, dropped_here = l.bad_mac + l.bad_iv + l.bad_decrypt, stalls_50ms = l.mb_stalls, undecoded = l.undecoded, told = l.told, stalled_ms = l.mb_stall_ms, same_pose_pct = format_args!("{:.1}", same_pct(p.poses_same, p.poses)), "player left");
        self.last_activity = Instant::now();
        // The last one out of a finished match: now the backend hears Ended
        // (after their own removal, which is queued above).
        self.tell_ended_once_empty();
    }

    /// A public match has sent everyone back to the lobby: end the session
    /// `PUBLIC_END_GRACE` later (their games leave on their own first).
    fn public_match_over(&mut self) {
        if self.close_at.is_none() {
            info!(grace = ?PUBLIC_END_GRACE, "public match over, players sent to the lobby: the session ends");
            self.set_closing(Instant::now() + PUBLIC_END_GRACE);
        }
    }

    /// A match (not the social lobby) with only spectators left ends: at
    /// once if players had been on a team (they all left), or after
    /// `SPECTATORS_ONLY_GRACE` if spectators came first and no player
    /// joined a team. Someone still connecting holds the instant end.
    fn watch_spectators(&mut self, now: Instant) {
        if self.social || self.close_at.is_some() {
            return;
        }
        let joined = || self.peers.values().filter(|p| p.stage == Stage::Joined);
        let players = joined().filter(|p| matches!(p.team, TEAM_BLUE | TEAM_ORANGE)).count();
        let watchers = joined().filter(|p| p.team == TEAM_SPECTATOR).count();
        let connecting = self.peers.values().any(|p| p.stage != Stage::Joined);
        if players > 0 {
            self.had_players = true;
            self.spectators_since = None;
            return;
        }
        if watchers == 0 {
            self.spectators_since = None;
            return;
        }
        if self.had_players {
            if !connecting {
                info!(spectators = watchers, "every player left, only spectators remain: the session ends");
                self.end_for_spectators(now);
            }
            return;
        }
        let since = *self.spectators_since.get_or_insert(now);
        if now.duration_since(since) >= SPECTATORS_ONLY_GRACE {
            info!(spectators = watchers, grace = ?SPECTATORS_ONLY_GRACE, "no player joined a team, only spectators: the session ends");
            self.end_for_spectators(now);
        }
    }

    /// A spectators-only match ends as a finished one does: everyone gets
    /// the return to lobby event (a spectator's game then finds another
    /// match), late joiners get it too, and the session ends
    /// `PUBLIC_END_GRACE` later. Without it, spectators were cut off and
    /// late joiners refused ("Server is locked").
    fn end_for_spectators(&mut self, now: Instant) {
        let ev = match self.combat.as_mut() {
            Some(c) => c.return_to_lobby().into_iter().find_map(|o| match o {
                super::combat::Out::Event(sym, module, handle, filter) => Some(component_event(sym, module, handle, filter)),
                _ => None,
            }),
            None => Some(component_event(EV_RETURN_TO_LOBBY, MOD_MATCH, self.handles.for_module(MOD_MATCH), FILTER_ALL)),
        };
        let Some(ev) = ev else {
            self.close_at = Some(now);
            return;
        };
        for a in self.joined() {
            self.reliable_to(a, COMPONENT_EVENT, &ev);
        }
        self.return_ev = Some(ev.to_vec());
        self.set_closing(now + PUBLIC_END_GRACE);
    }

    /// The session ends at `at`. The backend hears Locked now (its
    /// matchmaker sends nobody new), and Ended once everyone has gone
    /// (`tell_ended_once_empty`). Not Ended at once: on Ended the backend
    /// shuts the match down with a 2 s grace and then disconnects every
    /// player still in it from the backend itself (atlas `MatchShutdown`
    /// grace 2, `MatchTerminate` -> `SessionDisconnect`). Players leave
    /// within ~3 s, but party members wait for their leader and left later:
    /// their game lost its login, went black and had to be restarted.
    fn set_closing(&mut self, at: Instant) {
        self.close_at = Some(at);
        self.close_cap = Some(at + LATE_JOIN_GRACE);
        self.fleet_out.push(env(Em::LobbySessionEvent(pb::LobbySessionEventMessage {
            lobby_session_id: self.info.lobby.to_string(),
            code: pb::lobby_session_event_message::Code::Locked as i32,
        })));
        self.tell_ended_once_empty();
    }

    /// A closing session with nobody left in it: the backend hears it Ended
    /// now (once), so the matchmaker forgets it.
    fn tell_ended_once_empty(&mut self) {
        if self.close_at.is_some() && !self.ended_told && self.peers.is_empty() {
            self.ended_told = true;
            info!(lobby = %self.info.lobby, "finished match empty: told the backend it ended");
            self.fleet_out.push(env(Em::LobbySessionEvent(pb::LobbySessionEventMessage {
                lobby_session_id: self.info.lobby.to_string(),
                code: pb::lobby_session_event_message::Code::Ended as i32,
            })));
        }
    }

    /// Whether the backend has heard the session Ended.
    pub fn backend_told_ended(&self) -> bool {
        self.ended_told
    }

    /// A finished match (everyone sent back to the lobby): it ends the moment
    /// it is empty, not after the usual idle wait, so nobody lands in it.
    pub fn closing(&self) -> bool {
        self.close_at.is_some()
    }

    /// When a finished match's session ends: `close_at`; but players sent
    /// back to the lobby who are still connected then get `LEAVE_WAIT` more
    /// to go on their own (an empty one ends at once, see `idle_limit`).
    fn close_due(&self, now: Instant) -> Option<Instant> {
        let t = self.close_at?;
        // Players (party members wait for their leader) get `LEAVE_WAIT`;
        // spectators already had the event and do not hold it open.
        let waiting = self.return_ev.is_some() && now >= t && self.peers.values().any(|p| p.stage == Stage::Joined && matches!(p.team, TEAM_BLUE | TEAM_ORANGE));
        Some(if waiting { t + LEAVE_WAIT } else { t })
    }

    /// Whether a finished public match's session is due to end (see `close_due`).
    pub fn finished(&self) -> bool {
        let now = Instant::now();
        self.close_due(now).is_some_and(|t| now >= t)
    }

    /// Players in the match.
    pub fn people(&self) -> usize {
        self.peers.values().filter(|p| p.stage == Stage::Joined).count()
    }

    /// Whether people are playing a match that neither side has ended.
    pub fn wanted(&self) -> bool {
        self.people() > 0 && !self.backend_ending && !self.backend_told_ended()
    }

    /// Whether the session is about to close by itself.
    pub fn leaving(&self) -> bool {
        self.backend_ending || self.people() > 0 && self.backend_told_ended()
    }

    /// `test_players` (entrant ids) of a session's settings, in the match
    /// from its start; gone after `test_leave_secs`, or never.
    #[cfg(test)]
    pub fn seat_for_test(&mut self, settings: &str) {
        let v: serde_json::Value = serde_json::from_str(settings).unwrap_or_default();
        let ids: Vec<Uuid> = serde_json::from_value(v["test_players"].clone()).unwrap_or_default();
        let stay = Duration::from_secs(v["test_leave_secs"].as_u64().unwrap_or(3600));
        for (i, id) in ids.into_iter().enumerate() {
            let mut p = server_mute_tests::joined_peer(id);
            p.last_seen = Instant::now() + stay - PEER_TIMEOUT;
            self.peers.insert(SocketAddr::from(([127, 0, 0, 1], 9 + i as u16)), p);
            self.ever_joined = true;
        }
    }

    /// Who is here, by the ids the backend gave them.
    pub fn entrants(&self) -> Vec<Uuid> {
        self.peers.values().filter(|p| p.stage != Stage::Handshake).map(|p| p.entrant_id).collect()
    }

    /// The connection to the backend is gone. The match goes on; players it
    /// was still to accept are let in.
    pub fn backend_lost(&mut self) {
        if !self.offline {
            info!(lobby = %self.info.lobby, players = self.people(), "backend connection lost; the match goes on without it");
        }
        self.offline = true;
        let waiting: Vec<SocketAddr> = self.peers.iter().filter(|(_, p)| p.stage == Stage::AwaitingAccept).map(|(a, _)| *a).collect();
        for a in waiting {
            self.assign_team(a);
            self.send_join_sequence(a);
        }
    }

    /// The backend has the match again. It does not know that it is locked.
    pub fn backend_back(&mut self) {
        self.offline = false;
        if self.join_locked {
            self.fleet_out.push(env(Em::LobbySessionEvent(pb::LobbySessionEventMessage {
                lobby_session_id: self.info.lobby.to_string(),
                code: pb::lobby_session_event_message::Code::Locked as i32,
            })));
        }
    }

    pub fn kick(&mut self, entrant: &str) {
        let Ok(eid) = entrant.parse::<Uuid>() else { return };
        if let Some(a) = self.peers.iter().find(|(_, p)| p.entrant_id == eid).map(|(a, _)| *a) {
            self.reliable_to(a, DISCONNECT, &[]);
            self.flush_peer(a);
            self.drop_peer(a, Some(pb::lobby_entrant_removed_message::Code::Kicked));
        }
    }

    /// Tell every peer goodbye (session over).
    pub fn close(&mut self) {
        let all: Vec<SocketAddr> = self.peers.keys().copied().collect();
        for a in all {
            self.reliable_to(a, DISCONNECT, &[]);
            self.flush_peer(a);
        }
        self.peers.clear();
    }

    // ── Outbound ───────────────────────────────────────────────────────────

    fn flush_peer(&mut self, addr: SocketAddr) {
        if let Some(p) = self.peers.get_mut(&addr) {
            let mut pkts = Vec::new();
            p.t.flush(&mut pkts);
            self.udp_out.extend(pkts.into_iter().map(|d| (addr, d)));
        }
    }

    /// Emit everything queued (called right after inbound processing and on
    /// every frame, so relayed traffic is never held back).
    pub fn flush(&mut self) {
        let mut pkts = Vec::new();
        for (a, p) in self.peers.iter_mut() {
            p.t.flush(&mut pkts);
            self.udp_out.extend(pkts.drain(..).map(|d| (*a, d)));
        }
    }

    /// Reliable frames and resends only (between server frames); mailbox
    /// state goes out once per frame from `server_frame`.
    pub fn flush_reliable(&mut self) {
        let mut pkts = Vec::new();
        for (a, p) in self.peers.iter_mut() {
            p.t.flush_reliable(&mut pkts);
            self.udp_out.extend(pkts.drain(..).map(|d| (*a, d)));
        }
    }

    /// The tick drive's service pass (every 10 ms): the state checks and the
    /// timed work.
    pub fn service(&mut self) {
        self.poll();
        self.timed();
    }

    /// State checks with no timer of their own (the event drive runs them
    /// every server frame): the update drain, a match left to spectators,
    /// the players' pings for lag compensation.
    pub fn poll(&mut self) {
        self.drain_lock(super::draining());
        self.watch_spectators(Instant::now());
        let pings: Vec<(SocketAddr, u32)> = self.peers.iter().filter_map(|(a, p)| p.t.rtt_us().map(|u| (*a, u))).collect();
        for (a, us) in pings {
            self.gear.set_ping(a, Duration::from_micros(u64::from(us)));
        }
    }

    /// The earliest moment `timed` has work, if any (the event drive sleeps
    /// until then): reliable resends, gear timers, a late balance table, a
    /// map switch and the replication wait after it, loadout saves, the
    /// spectators-only grace and a finished match's end.
    pub fn next_deadline(&self, now: Instant) -> Option<Instant> {
        let peers = self.peers.values().flat_map(|p| [p.t.next_resend_at(), p.loadout_save_at, p.next_resave_at(), p.paced.front().map(|f| f.at)]).flatten().min();
        let times = [
            peers,
            self.relay_flush_at,
            self.gear.next_due(now),
            self.balance_wait.values().copied().min(),
            self.map_switch.map(|(_, at)| at),
            self.reloaded_at.map(|t| t + RELOAD_REPLICATION_WAIT + Duration::from_millis(1)),
            self.spectators_since.filter(|_| !self.social && self.close_at.is_none()).map(|t| t + SPECTATORS_ONLY_GRACE),
            self.close_due(now),
        ];
        times.into_iter().flatten().min()
    }

    /// Work whose time has come: map switches, loadout saves, gear timers,
    /// late balance tables, and reliable resends.
    pub fn timed(&mut self) {
        self.release_paced(Instant::now());
        self.flush_relays(Instant::now());
        self.watch_spectators(Instant::now());
        self.watch_map_switch(Instant::now());
        self.save_loadouts();
        for (from, o) in self.gear.due(Instant::now()) {
            self.send_gear(from, o);
        }
        let now = Instant::now();
        let late: Vec<SocketAddr> = self.balance_wait.iter().filter(|(_, t)| **t <= now).map(|(a, _)| *a).collect();
        for a in late {
            self.send_balance(a);
        }
        // UMBRAL VEIL's stand-in: only games without EchoCombat.
        let stock: Vec<SocketAddr> = self.peers.iter().filter(|(a, p)| p.stage == Stage::Joined && !self.ec_clients.contains(*a)).map(|(a, _)| *a).collect();
        for o in self.gear.due_stock(Instant::now()) {
            for a in &stock {
                self.reliable_to(*a, o.ty, &o.body);
            }
        }
        self.flush_reliable();
    }

    /// EchoCombat's post-match map buttons (VeilNet `C` WANT_MAP | `k`, map
    /// `k` of `combat::LEVELS`): in a private combat match, the lobby's level
    /// becomes the new map and the server says it is not in game; true if the
    /// switch begins (then VeilNet tells the clients, `L`).
    ///
    /// Native EchoCombat's way (`plugin/veilnet.cpp`, `ApplyMapSwitch`): the
    /// owner JSON's `level`, and `ingame` false; every EchoCombat client, once
    /// its lobby shows the new level, goes to "server loading" (the loading
    /// screen) and unloads its map; `MAP_LEAVE` later the server reloads on
    /// the new map and says it is in game again, and the clients load the
    /// lobby's level as they do on a join. The session, its players and
    /// their connections stay; the match starts over on the new map. A
    /// player without EchoCombat is not moved by its game. A late joiner
    /// loads the new map: the level comes from this owner state, whatever
    /// the backend.
    pub fn request_map(&mut self, k: u8) -> bool {
        let Some(&level) = super::combat::LEVELS.get(usize::from(k)) else { return false };
        if self.info.mode != MODE_COMBAT_PRIVATE || self.combat.is_none() || self.map_switch.is_some() {
            info!(map = k, "map switch refused: not a private combat match, or a switch is under way");
            return false;
        }
        if !super::filter::allows(self.info.mode, level) {
            info!(level = %super::filter::level_name(level), "map switch refused: this server does not host that map");
            return false;
        }
        info!(from = %super::filter::level_name(self.info.level), to = %super::filter::level_name(level), "map switch: the lobby's level changes; reloading shortly");
        self.map_switch = Some((level, Instant::now() + MAP_LEAVE));
        self.publish_owner_state();
        true
    }

    /// A map switch's reload when it is due; the replication wait after it.
    fn watch_map_switch(&mut self, now: Instant) {
        if let Some((level, at)) = self.map_switch
            && now >= at
        {
            self.reload_on(level);
            self.map_switch = None;
            self.reloaded_at = Some(now);
            self.publish_owner_state();
        }
        if self.reloaded_at.is_some_and(|t| now.duration_since(t) > RELOAD_REPLICATION_WAIT) {
            self.reloaded_at = None;
            for p in self.peers.values_mut().filter(|p| p.stage == Stage::Joined && !p.rep_ready) {
                p.rep_ready = true;
            }
        }
    }

    /// The match starts over on `level` with the same players: what the old
    /// map's match kept goes; the players' connections, teams, loadouts and
    /// EchoCombat rules stay. Each client asks for the new map's ids,
    /// balance settings and replicated vars as it loads it; the others'
    /// bodies wait for its spawn on the new map.
    fn reload_on(&mut self, level: u64) {
        info!(level = %super::filter::level_name(level), "map switch: session restarting on the new map");
        self.info.level = level;
        let data = self.info.data();
        self.handles = ids_response(data, data, self.info.mode).and_then(Handles::from_ids).unwrap_or(Handles::PUBLIC_ARENA);
        // EchoCombat's rules come back from VeilNet on the next tick.
        self.combat = combat_for(data);
        if let Some(c) = self.combat.as_mut() {
            c.set_private();
        }
        self.combat_at = None;
        self.combat_sent.clear();
        self.combat_stat_clock = 0.0;
        self.cap_owner = None;
        self.recent_hits.clear();
        self.gear = super::gear::Gear::new();
        self.gear.set_match(data);
        self.departed.clear();
        self.touch.clear();
        self.touch_seq.clear();
        let now = Instant::now();
        for p in self.peers.values_mut() {
            p.equipment = None;
            p.joined_at = Some(now);
            p.rep_ready = false;
            p.rep_sent = false;
            p.rep_waiting.clear();
            p.loaded_at = None;
            p.in_match_at = None;
            p.fight_sent = None;
            p.holds_sent = None;
            p.on_payload = false;
            p.last_stun = None;
            p.stats = Stats::default();
            p.extra = super::stats::ArenaExtra::default();
            p.cstats = CombatStats::default();
        }
        self.roster_dirty = true;
    }

    /// Report loadouts players changed to the backend, which keeps them in
    /// their profile (EchoRelay and nakama each do it their own way; the
    /// bridge in `upstream` handles that).
    fn save_loadouts(&mut self) {
        let now = Instant::now();
        let lobby = self.info.lobby.to_string();
        let mut out = Vec::new();
        for p in self.peers.values_mut() {
            if p.loadout_save_at.is_some_and(|t| t <= now) {
                p.loadout_save_at = None;
                out.extend(loadout_save(&lobby, p, "changed"));
                // Their game takes the change into its own profile only on
                // this. Without it the next match starts from the cosmetics
                // they signed in with.
                if !p.loadout_edits.is_empty()
                    && let Some(l) = p.loadout.as_deref().filter(|l| msg::parse_loadout(l).is_some())
                {
                    p.t.queue_reliable(msg::SAVE_LOADOUT_SUCCESS, l);
                }
            } else if p.next_resave_at().is_some_and(|t| t <= now) {
                p.loadout_resaves_left -= 1;
                out.extend(loadout_save(&lobby, p, "re-save after the client's equip logs"));
            }
        }
        self.fleet_out.extend(out);
    }

    fn publish_owner_state(&mut self) {
        let owner = self.owner_state();
        for a in self.joined() {
            match self.peers.get(&a).map(|p| p.unseen.clone()).filter(|u| !u.is_empty()) {
                Some(unseen) => {
                    let own = self.owner_state_for(&unseen);
                    self.reliable_to(a, OWNER_STATE, &own);
                }
                None => self.reliable_to(a, OWNER_STATE, &owner),
            }
        }
    }

    /// The most other entrants a game still loading is told of.
    fn join_roster_max(&self) -> usize {
        if self.social { usize::MAX } else { JOIN_ROSTER_MAX.saturating_sub(usize::from(self.god.is_some())) }
    }

    /// Every server frame: notes whose game is in the match by now, and
    /// introduces the entrants a game was not told of at its join
    /// (`JOIN_ROSTER_MAX`), one at a time, once it is.
    fn reveal_unseen(&mut self) {
        let now = Instant::now();
        let mut due = Vec::new();
        for (a, p) in self.peers.iter_mut() {
            if p.stage != Stage::Joined {
                continue;
            }
            if p.in_match_at.is_none() && p.in_match() {
                p.in_match_at = Some(now);
            }
            if p.unseen.is_empty() {
                p.reveal_at = None;
                continue;
            }
            let Some(at) = p.in_match_at else { continue };
            if now >= *p.reveal_at.get_or_insert(at + REVEAL_AFTER_SPAWN) {
                p.reveal_at = Some(now + REVEAL_EVERY);
                due.push((*a, p.unseen.remove(0)));
            }
        }
        for (to, slot) in due {
            self.introduce(to, slot);
        }
    }

    /// Tells `to`'s game of the entrant in `slot`, kept from it until now
    /// (already off its `unseen`): what a game in the match gets when a
    /// player joins after it, in that order, from what the server kept. The
    /// entrant's own traffic follows from here on.
    fn introduce(&mut self, to: SocketAddr, slot: usize) {
        let Some(h) = self.slot_addr.get(slot).copied().flatten().and_then(|a| self.peers.get(&a)).filter(|h| h.stage == Stage::Joined) else { return };
        // None: its game has sent no entrant state yet; its first one is
        // passed on as it comes, now that it is no longer kept back.
        let state = Self::batched_entrant_state(h);
        let data: Vec<Vec<u8>> = h.entrant_data.iter().map(|e| e.1.clone()).collect();
        let (team, loadout, equipment) = (h.team, h.loadout.clone(), h.equipment.clone());
        let unseen = self.peers.get(&to).map(|p| p.unseen.clone()).unwrap_or_default();
        let owner = self.owner_state_for(&unseen);
        let Some(p) = self.peers.get_mut(&to) else { return };
        p.t.queue_reliable(ENTRANT_DATA, &entrant_slot_entry(slot, true));
        p.t.queue_reliable(ENTRANT_DATA, &entrant_afk(slot));
        p.t.queue_reliable(OWNER_STATE, &owner);
        if let Some(s) = &state {
            p.t.queue_reliable(ENTRANT_STATE, s);
        }
        for d in &data {
            p.t.queue_reliable(ENTRANT_DATA, d);
        }
        p.t.queue_reliable(ENTRANT_TEAM_CHANGED, &team_changed(slot, team, None));
        if let Some(l) = &loadout {
            p.t.queue_reliable(LOADOUT_RESPONSE, l);
        }
        if p.spawned() && let Some(e) = &equipment {
            p.t.queue_reliable(EQUIPMENT, e);
        }
        debug!(%to, slot, left = p.unseen.len(), "entrant introduced to a game that joined a full match");
    }

    /// How evenly the server frames went out since the last call (with the
    /// link log): a frame published late, or two in one packet, reaches
    /// every client unevenly.
    fn log_frames(&mut self) {
        let mut g = std::mem::take(&mut self.frame_gaps);
        if g.is_empty() {
            return;
        }
        g.sort_unstable();
        let at = |q: usize| f64::from(g[(g.len() - 1) * q / 100]) / 1000.0;
        debug!(
            frames = g.len() + 1,
            gap_p50_ms = format_args!("{:.2}", at(50)),
            gap_p5_ms = format_args!("{:.2}", at(5)),
            gap_p95_ms = format_args!("{:.2}", at(95)),
            gap_max_ms = format_args!("{:.2}", at(100)),
            repeats = std::mem::take(&mut self.frame_repeats),
            bursts = std::mem::take(&mut self.frame_bursts),
            "frames"
        );
    }

    /// Every server frame (`frame_hz()`): server frame message, ping estimates, replication, rules.
    pub fn server_frame(&mut self) {
        // Mailbox frames held for a reordered one that never came.
        let held: Vec<(SocketAddr, Vec<_>)> = self.peers.iter_mut().map(|(a, p)| (*a, p.t.release_held())).filter(|(_, m)| !m.is_empty()).collect();
        for (from, msgs) in held {
            self.pace_mailbox(from, msgs, Instant::now());
        }
        self.release_paced(Instant::now());
        self.frame += 1;
        self.god_expire();
        if self.rules_gen != super::balance::generation() {
            self.rules_changed();
        }
        self.fill_disc_gap();
        self.fill_flight_gap();
        self.echo_disc();
        self.echo_bodies();
        // Wire frame word for this server frame (also the mailbox key bucket,
        // as native keys by it); `self.frame` stays the rules frame counter.
        let (frame, now_us) = wire_clock();
        if frame <= self.wire_frame {
            self.frame_repeats += 1;
            return; // two server frames inside one tick: nothing new to publish
        }
        // After a pause (event drive: nobody was connected) nobody is owed
        // the frames in between.
        let resumed = self.last_frame_at.is_some_and(|t| t.elapsed() > FRAME_PAUSE);
        if self.wire_frame != 0 && !resumed && frame > self.wire_frame + 1 {
            self.frame_bursts += 1;
        }
        if let Some(t) = self.last_frame_at
            && self.frame_gaps.len() < MAX_FRAME_GAPS
            && t.elapsed() <= FRAME_PAUSE
        {
            self.frame_gaps.push(t.elapsed().as_micros().min(u128::from(u32::MAX)) as u32);
        }
        // Native sends a server frame message for every 120 Hz frame; the
        // client counts a gap in the numbers as lost packets (it showed 83%
        // loss when only every 6th went out). Send each one since the last
        // tick (capped, after a stall).
        let first = if self.wire_frame == 0 || resumed { frame } else { (self.wire_frame + 1).max(frame.saturating_sub(23)) };
        self.wire_frame = frame;

        // Peers that went silent or stopped acking.
        let dead: Vec<SocketAddr> =
            self.peers.iter().filter(|(_, p)| p.last_seen.elapsed() > PEER_TIMEOUT || p.t.stalled()).map(|(a, _)| *a).collect();
        for a in dead {
            self.remove_peer(a, pb::lobby_entrant_removed_message::Code::Timeout);
        }

        if self.roster_dirty {
            self.roster_dirty = false;
            self.compact_team_slots();
            self.publish_owner_state();
        }
        // Who may hurt whom (splash, shots, stun fields) follows the teams.
        self.gear.teams.clear();
        self.gear.teams.extend(self.peers.iter().map(|(a, p)| (*a, p.team)));
        self.gear.slots.clear();
        self.gear.slots.extend(self.peers.iter().filter_map(|(a, p)| p.slot.map(|s| (*a, s as u32))));
        self.gear.gens.clear();
        self.gear.gens.extend(self.peers.iter().map(|(a, p)| (*a, p.generation.unwrap_or(p.genidx))));

        let mut sf = [0u8; 16];
        sf[..8].copy_from_slice(&frame.to_le_bytes());
        sf[8..].copy_from_slice(&now_us.to_le_bytes());

        // Ping estimates measured from each peer's echoes: no fixed value, no floor.
        let mut estimates = Vec::new();
        for p in self.peers.values_mut() {
            p.t.take_rtt_fresh();
            // One estimate per echo, as native: `[slot u16][generation u16]
            // [age f32][client time u64][0 u64]`. Clients drop an estimate
            // whose generation is not the slot's (`ClientsPingEstCB`), and
            // without estimates they have no clock for that player: everyone
            // in a reused slot stuttered while this was always 0.
            if p.ping_dirty && let (Some(slot), Some(est)) = (p.slot, p.echo_est_us()) {
                let mut e = [0u8; 24];
                e[0..2].copy_from_slice(&(slot as u16).to_le_bytes());
                e[2..4].copy_from_slice(&p.generation.unwrap_or(p.genidx).to_le_bytes());
                e[4..8].copy_from_slice(&est.to_le_bytes());
                e[8..16].copy_from_slice(&p.ping_token.to_le_bytes());
                estimates.push((slot as u64, e));
            }
            p.ping_dirty = false;
        }
        // On wall time: a frame number could be one of those skipped above
        // (two frames inside one tick), and that update was then lost.
        let now_wall = Instant::now();
        let pings_due = now_wall >= self.pings_at;
        let log_links = pings_due && now_wall >= self.links_at;
        if pings_due {
            self.pings_at = now_wall + PINGS_EVERY;
        }
        if log_links {
            self.links_at = now_wall + LINKS_EVERY;
            self.log_frames();
        }
        let pings = pings_due.then(|| {
            let mut b = [0u8; 33];
            b[0] = 1;
            for p in self.peers.values_mut() {
                if p.stage == Stage::Joined && p.t.ping_us().is_none() {
                    debug!(slot = ?p.slot, "no ping samples yet; client shows 0 until one arrives");
                }
                if let (Some(s), Some(rtt)) = (p.slot, p.t.ping_us()) {
                    let ms = ((rtt + 500) / 1000).min(999) as u16;
                    b[1 + s * 2..3 + s * 2].copy_from_slice(&ms.to_le_bytes());
                    debug!(slot = s, ping_us = rtt, floor_us = ?p.t.rtt_us(), raw_rtt_us = ?p.t.raw_rtt_us(), client_frame_us = p.t.client_frame_us(), samples = p.t.rtt_sample_count(), "measured ping");
                    // Link quality every 30 s, for tuning: what the player's
                    // packets to us lose and how unevenly they arrive.
                    if log_links {
                        // Every 30 s, in the normal log when a player loses
                        // over 1%: frames (as the game counts them) against
                        // packets (that never reached this machine).
                        let d = p.t.link_window();
                        let (poses, same) = (p.poses - p.poses_logged.0, p.poses_same - p.poses_logged.1);
                        p.poses_logged = (p.poses, p.poses_same);
                        let same_pct = same_pct(same, poses);
                        // Also in the normal log: a player whose states come
                        // in clumps (stalls) or whose game keeps sending the
                        // same pose; both look like lag to the others.
                        if d.frame_loss_pct >= 1.0 || d.net_loss_pct >= 1.0 || d.dropped_here > 0 || d.stalls >= 10 || d.undecoded > 0 || same_pct >= 10.0 {
                            info!(
                                slot = s,
                                ping_ms = ms,
                                jitter_ms = p.t.jitter_us() / 1000,
                                frame_loss_pct = format_args!("{:.1}", d.frame_loss_pct),
                                net_loss_pct = format_args!("{:.1}", d.net_loss_pct),
                                late = d.late,
                                dropped_here = d.dropped_here,
                                pkts = d.pkts,
                                stalls_50ms = d.stalls,
                                undecoded = d.undecoded,
                                paced = p.paced_n,
                                paced_avg_ms = if p.paced_n == 0 { 0 } else { p.paced_ms / p.paced_n },
                                stalled_ms = d.stall_ms,
                                poses,
                                same_pose_pct = format_args!("{:.1}", same_pct),
                                "link: poor (last 30 s)"
                            );
                        }
                        let (held, held_ms) = (std::mem::take(&mut p.paced_n), std::mem::take(&mut p.paced_ms));
                        let l = p.t.stats;
                        // Packets this player got per second, and how long
                        // others' state waited here before going to them.
                        let w = p.t.window();
                        debug!(
                            slot = s,
                            ping_ms = ms,
                            jitter_ms = p.t.jitter_us() / 1000,
                            loss_pct = format_args!("{:.1}", l.loss_pct()),
                            late = l.mb_late,
                            resends = l.resends,
                            pkts_per_s = format_args!("{:.0}", w.packets_per_s),
                            state_pkts_per_s = format_args!("{:.0}", w.mb_packets_per_s),
                            relay_p50_ms = format_args!("{:.2}", f64::from(w.relay_p50_us) / 1000.0),
                            relay_p95_ms = format_args!("{:.2}", f64::from(w.relay_p95_us) / 1000.0),
                            relay_max_ms = format_args!("{:.2}", f64::from(w.relay_max_us) / 1000.0),
                            relays = w.relay_samples,
                            early = std::mem::take(&mut p.relay_early),
                            paced = std::mem::take(&mut p.relay_paced),
                            state_held = held,
                            state_held_avg_ms = held_ms / held.max(1),
                            "link"
                        );
                    }
                    if !p.seen_types.is_empty() {
                        let mut v: Vec<_> = p.seen_types.drain().collect();
                        v.sort_by(|a, b| b.1.cmp(&a.1));
                        let list: Vec<String> = v.iter().take(64).map(|((t, r, l, o), n)| format!("{t:#x}/{}/{l}B/obj{o:#x}x{n}", if *r { "rel" } else { "mb" })).collect();
                        debug!(slot = s, "client sent: {}", list.join(" "));
                    }
                    if !p.t.sent_types.is_empty() {
                        let mut v: Vec<_> = p.t.sent_types.drain().collect();
                        v.sort_by(|a, b| b.1.cmp(&a.1));
                        let list: Vec<String> = v.iter().take(96).map(|((t, m, l), n)| format!("{t:#x}/{}/{l}B x{n}", if *m { "mb" } else { "rel" })).collect();
                        debug!(slot = s, "server sent: {}", list.join(" "));
                    }
                    if p.joined_at.is_some_and(|t| t.elapsed() > Duration::from_secs(90)) {
                        p.t.trace = false;
                    }
                }
            }
            b
        });

        let mut tails = Vec::new();
        let mut owner_resend = false;
        for (a, p) in self.peers.iter_mut() {
            if p.stage != Stage::Joined {
                continue;
            }
            for n in first..frame {
                let mut sf = [0u8; 16];
                sf[..8].copy_from_slice(&n.to_le_bytes());
                sf[8..].copy_from_slice(&wire_time(n).to_le_bytes());
                p.t.queue_mailbox(SERVER_FRAME, key_server_frame(n), &sf);
            }
            p.t.queue_mailbox(SERVER_FRAME, key_server_frame(frame), &sf);
            for (slot, e) in &estimates {
                if !p.hides(Some(*slot as usize)) {
                    p.t.queue_mailbox(USER_PING_EST, key_ping_est(frame, *slot), e);
                }
            }
            if let Some(b) = &pings {
                p.t.queue_mailbox(UPDATE_PINGS, KEY_UPDATE_PINGS, b);
            }
            let mut due = Vec::new();
            p.deferred.retain_mut(|(n, ty, data)| {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    due.push((*ty, std::mem::take(data)));
                    false
                } else {
                    true
                }
            });
            for (ty, data) in due {
                p.t.queue_reliable(ty, &data);
            }
            if let Some(n) = p.join_tail_in {
                if n <= 1 {
                    p.join_tail_in = None;
                    tails.push(*a);
                } else {
                    p.join_tail_in = Some(n - 1);
                }
            }
            if let Some(n) = p.owner_resend_in {
                if n <= 1 {
                    p.owner_resend_in = None;
                    owner_resend = true;
                } else {
                    p.owner_resend_in = Some(n - 1);
                }
            }
        }
        for a in tails {
            let mut info = [0u8; 96];
            info[0] = b'0';
            info[32..42].copy_from_slice(b"RAD office");
            info[64..71].copy_from_slice(b"US West");
            self.reliable_to(a, JOIN_COMPLETE, &[0]);
            // Native follows JoinComplete with the entrant's team, old 0xffff.
            if let Some((slot, team)) = self.peers.get(&a).and_then(|p| Some((p.slot?, p.team))) {
                let tc = team_changed(slot, team, None);
                self.reliable_to_those_seeing(slot, ENTRANT_TEAM_CHANGED, &tc);
            }
            self.reliable_to(a, msg::SERVER_INFO, &info);
            if let Some(p) = self.peers.get_mut(&a) {
                p.join_complete = true;
            }
        }
        if owner_resend {
            self.publish_owner_state();
        }

        if self.arena_level {
            self.run_rules();
        }
        if self.combat.is_some() {
            self.run_combat();
            // The payload where it is, as native: with each other frame at
            // its 90 Hz, so about 45 a second.
            let every = (frame_hz() / 45).max(1);
            if self.frame % every == 0
                && let Some(body) = self.combat.as_ref().and_then(|c| c.payload_physics(now_us))
            {
                let key = super::combat::PAYLOAD_PHYS_KEY + key_server_frame(frame) * 0x11;
                for p in self.peers.values_mut().filter(|p| p.stage == Stage::Joined) {
                    p.t.queue_mailbox(PHYSICS, key, &body);
                }
            }
        }
        self.reveal_unseen();
        self.replicate();
        if std::mem::take(&mut self.lobby_gear_show_again) {
            self.lobby_gear_show();
        }
        // The lobby objects nobody owns: what moves 40 times a second
        // (native: 45), the rest a few times a second.
        if self.social {
            // Stepped by the time their states are stamped with, not by when
            // this frame came round: else the places don't fit the stamps.
            let at = wire_instant(now_us);
            self.set_props_room();
            self.props.step(at);
            self.props.expire(Instant::now());
            if let Some(x) = self.xmas_props.as_mut() {
                x.lend(self.props.shared_disc());
                x.step(at);
                x.expire(Instant::now());
            }
            self.props_taken_back();
            self.lobby_goal();
            self.send_props(frame, now_us);
        }
        // The frame carries whatever relayed state was held.
        self.relay_flush_at = None;
        self.last_frame_at = Some(Instant::now());
        self.flush();
    }

    /// The objects stock and christmas players share fly off the christmas
    /// lobby's surfaces while everyone here is in it, else the stock lobby's.
    fn set_props_room(&mut self) {
        if self.xmas_props.is_none() {
            return;
        }
        let mut here = self.peers.values().filter(|p| p.stage == Stage::Joined && p.season_known()).peekable();
        if here.peek().is_some() {
            self.props.set_room(here.all(|p| p.xmas));
        }
    }

    /// The objects the server took back from a player: nobody's in the touch
    /// table too, and the next grant counts on from their new generation.
    fn props_taken_back(&mut self) {
        let shared = self.props.take_back().into_iter().map(|b| (b, 0));
        let own = self.xmas_props.as_mut().map(|x| x.take_back()).unwrap_or_default().into_iter().map(|b| (b, 1u64 << 32));
        for ((set, entry, generation), season) in shared.chain(own) {
            self.touch.insert((u64::from(set) | season, entry), TouchEntry { owner: u32::MAX, stamp: 0, generation, held: false, changed: Some(Instant::now()) });
        }
    }

    /// What the server's lobby objects are stamped with: the frame's time as
    /// [`session_stamp`](Self::session_stamp) counts it, in step with the
    /// places they were stepped to.
    fn prop_stamp(&mut self, now_us: u64) -> u32 {
        let elapsed = self.started.elapsed().as_micros() as u64;
        let base = *self.started_us.get_or_insert(now_us.saturating_sub(elapsed));
        Self::session_stamp(now_us.saturating_sub(base))
    }

    /// The stamp the clients' own object states carry: µs since the session
    /// began, well ahead of theirs, in 32 bits. Kept to 32 bits, as the
    /// clients' own stamps are (native's high word was 0 in every capture):
    /// about 70 minutes into a session the u64 passed 2^32, and a non-zero
    /// high word makes every holder's object look older than the server's last
    /// one for good. The lobby's objects had the machine's uptime here: on a
    /// server up for more than 71 minutes, always.
    fn session_stamp(elapsed_us: u64) -> u32 {
        (elapsed_us + DISC_STAMP_LEAD_US) as u32
    }

    /// The lobby objects nobody owns: the shared ones to everyone, the set
    /// that differs to the stock or the christmas players only (the disc in
    /// it goes along in both).
    fn send_props(&mut self, frame: u64, now_us: u64) {
        let due = |hz: u64| self.frame % (frame_hz() / hz).max(1) == 0;
        let (fast, slow) = (due(40), due(10));
        if !fast && !slow {
            return;
        }
        let stamp = self.prop_stamp(now_us);
        let has_xmas = self.xmas_props.is_some();
        let stock = self.props.broadcast(frame, stamp, slow);
        let own = self.xmas_props.as_mut().map(|x| x.broadcast(frame, stamp, slow)).unwrap_or_default();
        let seasonal = |body: &[u8]| is_seasonal(PHYSICS, u32::from_le_bytes(body[4..8].try_into().expect("4")));
        for p in self.peers.values_mut().filter(|p| p.stage == Stage::Joined) {
            let xmas = has_xmas && p.xmas;
            let known = !has_xmas || p.season_known();
            for (key, body) in stock.iter().filter(|b| !seasonal(&b.1) || known && !xmas).chain(own.iter().filter(|_| known && xmas)) {
                p.t.queue_mailbox(PHYSICS, *key, body);
            }
        }
    }

    // ── Arena ──────────────────────────────────────────────────────────────

    /// The combat match's flow (`combat.rs`), on wall time.
    fn run_combat(&mut self) {
        let now = Instant::now();
        let dt = self.combat_at.map_or(0.0, |t| now.duration_since(t).as_secs_f32().min(1.0));
        self.combat_at = Some(now);
        let players: Vec<super::combat::Player> = self
            .peers
            .iter()
            .filter(|(_, p)| p.stage == Stage::Joined && matches!(p.team, TEAM_BLUE | TEAM_ORANGE))
            .map(|(a, p)| {
                let slot = self.gear.slot_of(a) as u8;
                // PHASE SHIFT's user can't take or hold the objective.
                let present = self.gear.present(*a) && !self.gear.immune(a, "disable_objectives");
                (u8::from(p.team == TEAM_ORANGE), present, self.gear.body_pos(*a), slot)
            })
            .collect();
        let down = self.gear.barriers_down();
        let holders: Vec<u8> = self.peers.iter().filter(|(_, p)| p.on_payload && p.stage == Stage::Joined).map(|(a, _)| self.gear.slot_of(a) as u8).collect();
        let team_slots: Vec<(u8, u8)> = self
            .peers
            .iter()
            .filter(|(_, p)| p.stage == Stage::Joined && matches!(p.team, TEAM_BLUE | TEAM_ORANGE))
            .map(|(a, p)| (self.gear.slot_of(a) as u8, p.team_slot as u8))
            .collect();
        let raised = self.gear.pillars_raised();
        let Some(c) = self.combat.as_mut() else { return };
        c.set_barriers_down(down);
        c.set_pillars_raised(raised);
        c.set_payload_holders(holders);
        c.set_team_slots(team_slots);
        let outs = c.step(dt, &players);
        self.combat_stats(dt, now);
        self.combat_outs(outs);
    }

    /// For EchoCombat's VeilNet: whether a PAUSE may begin now, and the RULES
    /// page 1 total (`R`).
    pub fn echocombat_state(&self) -> (bool, u32) {
        self.combat.as_ref().map_or((true, 0), |c| (c.pause_ok(), c.rules_total()))
    }

    /// EchoCombat's rules (from VeilNet) to the combat match.
    pub fn set_echocombat(&mut self, ec: super::combat::EchoRules) {
        let Some(c) = self.combat.as_mut() else { return };
        let outs = c.set_echocombat(ec);
        self.combat_outs(outs);
    }

    /// Carry out what the combat mode asked for.
    /// The social lobby's gear show (`EV_GEAR_SHOW` on its gear handles).
    fn lobby_gear_show(&mut self) {
        for h in LOBBY_GEAR_HANDLES {
            let ev = component_event(super::combat::EV_GEAR_SHOW, super::combat::OBJECT_MODULE, h, FILTER_ALL_ALT);
            for a in self.joined() {
                self.reliable_to(a, COMPONENT_EVENT, &ev);
            }
        }
    }

    fn combat_outs(&mut self, outs: Vec<super::combat::Out>) {
        for o in outs {
            match o {
                super::combat::Out::Reliable(ty, body) => {
                    for a in self.joined() {
                        self.reliable_to(a, ty, &body);
                    }
                }
                super::combat::Out::Event(sym, module, handle, filter) => {
                    if sym == super::msg::EV_RETURN_TO_LOBBY && self.combat.as_ref().is_some_and(|c| !c.is_private()) {
                        self.public_match_over();
                    }
                    let ev = component_event(sym, module, handle, filter);
                    if sym == super::msg::EV_RETURN_TO_LOBBY && self.combat.as_ref().is_some_and(|c| !c.is_private()) {
                        self.return_ev = Some(ev.to_vec());
                    }
                    for a in self.joined() {
                        self.reliable_to(a, COMPONENT_EVENT, &ev);
                    }
                }
                super::combat::Out::Awards => {
                    self.send_combat_stats();
                    self.send_combat_awards();
                }
                super::combat::Out::RestoreBarriers => {
                    for (from, o) in self.gear.restore_barriers() {
                        self.send_gear(from, o);
                    }
                }
                super::combat::Out::SwapTeams => self.swap_teams(),
                super::combat::Out::ResetStats => {
                    // Native: R15NetResetPlayerStatsNode, then the stats to clients.
                    for p in self.peers.values_mut() {
                        p.cstats = CombatStats::default();
                    }
                    self.send_combat_stats();
                }
                super::combat::Out::Unlock => {
                    if self.join_locked && !super::draining() {
                        self.join_locked = false;
                        info!("join unlock (next combat round)");
                        self.fleet_out.push(env(Em::LobbySessionEvent(pb::LobbySessionEventMessage {
                            lobby_session_id: self.info.lobby.to_string(),
                            code: pb::lobby_session_event_message::Code::Unlocked as i32,
                        })));
                    }
                }
                super::combat::Out::Lock => {
                    // Native: the totals at once when a round or the match is won.
                    self.send_combat_stats();
                    if !self.join_locked {
                        self.join_locked = true;
                        info!("join lock (combat match over)");
                        self.fleet_out.push(env(Em::LobbySessionEvent(pb::LobbySessionEventMessage {
                            lobby_session_id: self.info.lobby.to_string(),
                            code: pb::lobby_session_event_message::Code::Locked as i32,
                        })));
                    }
                }
            }
        }
    }

    /// Half time in a private payload match: blue and orange trade places
    /// (each keeps its team slot), as an `EntrantTeamChanged` each.
    fn swap_teams(&mut self) {
        let mut changed = Vec::new();
        for p in self.peers.values_mut().filter(|p| p.stage == Stage::Joined) {
            let (Some(slot), old) = (p.slot, p.team) else { continue };
            let team = match old {
                TEAM_BLUE => TEAM_ORANGE,
                TEAM_ORANGE => TEAM_BLUE,
                _ => continue,
            };
            p.team = team;
            p.requested_team = Some(team);
            p.team_changed_at = Some(Instant::now());
            changed.push((slot, team_changed(slot, team, Some(old))));
        }
        info!(players = changed.len(), "private combat match: teams swap sides");
        for (slot, tc) in &changed {
            self.reliable_to_those_seeing(*slot, ENTRANT_TEAM_CHANGED, tc);
        }
        if !changed.is_empty() {
            self.roster_dirty = true;
            self.publish_owner_state();
        }
    }

    fn team_counts(&self) -> (usize, usize) {
        let joined = self.peers.values().filter(|p| p.stage == Stage::Joined);
        joined.fold((0, 0), |(b, o), p| match p.team {
            TEAM_BLUE => (b + 1, o),
            TEAM_ORANGE => (b, o + 1),
            _ => (b, o),
        })
    }

    /// The rules frames due by the clock since the last call (at most a
    /// second's worth after a stall).
    fn run_rules(&mut self) {
        let hz = frame_hz();
        if hz != self.rules_hz {
            self.rescale_rules(self.rules_hz, hz);
        }
        let now = Instant::now();
        let t0 = *self.rules_t0.get_or_insert(now);
        let due = self.rules_base + now.duration_since(t0).as_micros() as u64 * hz / 1_000_000;
        if due.saturating_sub(self.rules_done) > hz {
            self.rules_done = due - hz;
        }
        while self.rules_done < due {
            self.rules_done += 1;
            self.arena_rules();
            self.tape_frame();
        }
        self.update_join_lock();
    }

    /// Draining for an update: the session takes nobody new (any mode, social
    /// lobby included), and those in it play on until they leave.
    fn drain_lock(&mut self, draining: bool) {
        if draining && !self.join_locked {
            self.join_locked = true;
            info!(lobby = %self.info.lobby, players = self.peer_count(), "join lock (draining for an update)");
            self.fleet_out.push(env(Em::LobbySessionEvent(pb::LobbySessionEventMessage {
                lobby_session_id: self.info.lobby.to_string(),
                code: pb::lobby_session_event_message::Code::Locked as i32,
            })));
        }
    }

    /// A public match stops taking players (no backfill) with a minute left
    /// and once it is over: the server tells the matchmaker with a lobby
    /// session event, Locked, and Unlocked if a new match starts after all.
    fn update_join_lock(&mut self) {
        if self.arena.private || super::draining() {
            return;
        }
        let a = &self.arena;
        let lock = a.phase == Phase::Over || (matches!(a.phase, Phase::Playing | Phase::Goal) && a.clock <= JOIN_LOCK_SECS);
        if lock != self.join_locked {
            self.join_locked = lock;
            let code = if lock { pb::lobby_session_event_message::Code::Locked } else { pb::lobby_session_event_message::Code::Unlocked };
            info!(clock = a.clock, phase = ?a.phase, locked = lock, "join lock");
            self.fleet_out.push(env(Em::LobbySessionEvent(pb::LobbySessionEventMessage { lobby_session_id: self.info.lobby.to_string(), code: code as i32 })));
        }
    }

    /// The rate changed mid-game: everything counted in rules frames (the
    /// rules clock, its schedule, possession) moves to the new rate, so a
    /// countdown or pin keeps its remaining seconds.
    fn rescale_rules(&mut self, old: u64, new: u64) {
        let scale = |v: u64| v * new / old.max(1);
        let a = &mut self.arena;
        let tick = a.tick;
        let new_tick = scale(tick);
        for (at, _) in &mut a.schedule {
            *at = if *at >= tick { new_tick + scale(*at - tick) } else { scale(*at) };
        }
        a.tick = new_tick;
        for (_, t) in &mut a.said {
            *t = scale(*t);
        }
        a.last_said = a.last_said.map(scale);
        for p in self.peers.values_mut() {
            let v = &mut p.stats.v[Stat::PossessionTime as usize];
            *v = (u64::from(*v) * new / old.max(1)) as u32;
        }
        self.rules_hz = new;
        self.rules_t0 = Some(Instant::now());
        self.rules_base = 0;
        self.rules_done = 0;
        info!(lobby = %self.info.lobby, from = old, to = new, "frame rate changed");
    }

    fn arena_rules(&mut self) {
        let dt = 1.0 / frame_hz() as f32;
        let frozen = self.arena.time_frozen();
        if !frozen {
            self.arena.tick += 1;
        }
        let f = self.arena.tick;
        let wf = self.wire_frame;
        let handles = self.handles;
        if self.arena.paused {
            self.arena.pause_time += dt;
            self.arena.set_var(VAR_PAUSE_TIME, Val::F32(self.arena.pause_time));
        } else if self.arena.resume > 0.0 {
            self.arena.resume = (self.arena.resume - dt).max(0.0);
            self.arena.set_var(VAR_RESUME_COUNT, Val::F32(self.arena.resume));
        }
        if self.arena.private && (self.arena.ready.contains(&true) || self.arena.restart_req.contains(&true)) {
            self.check_team_requests();
        }
        if self.arena.phase == Phase::Waiting && !self.arena.private {
            let (b, o) = self.team_counts();
            let need = self.arena.min_per_team;
            if b >= need && o >= need && b + o > 0 {
                info!(blue = b, orange = o, "both teams present: pre-match countdown started");
                self.arena.start_round(f);
            }
        }
        // A shot on goal that nothing else answered: our miss call.
        if self.arena.shot_due.is_some_and(|t| f >= t) {
            self.arena.shot_due = None;
            self.arena.minor_call(0.0, || super::announcer::pick_cue(&[&super::announcer::SHOT_ON_GOAL]));
        }
        // Due actions, in schedule order.
        let mut due = std::mem::take(&mut self.arena.soon);
        self.arena.schedule.retain(|(at, act)| {
            if *at <= f {
                due.push(*act);
                false
            } else {
                true
            }
        });
        let joined = self.joined();
        for act in due {
            match act {
                Act::State(s) => {
                    debug!(state = format_args!("{s:#018x}"), countdown = self.arena.countdown, "arena state");
                    self.arena.state = s;
                }
                Act::Event(sym, module, filter) => {
                    if module == MOD_ANNOUNCER && sym != super::announcer::STEAL_SOUND {
                        let a = &mut self.arena;
                        // One line at a time: one due while another is
                        // still playing waits for it to finish.
                        let gap = (super::announcer::LINE_GAP_S * frame_hz() as f32) as u64;
                        if let Some(last) = a.last_said.filter(|l| f < l + gap) {
                            a.schedule.push((last + gap, act));
                            continue;
                        }
                        // No line again within `REPEAT_S`.
                        if a.said_lately(sym, f) {
                            debug!(line = format_args!("{sym:#018x}"), "announcer line said lately: skipped");
                            continue;
                        }
                        a.said.retain(|(c, _)| *c != sym);
                        a.said.push((sym, f));
                        a.last_said = Some(f);
                    }
                    if sym == EV_RETURN_TO_LOBBY && !self.arena.private {
                        self.public_match_over();
                    }
                    let ev = component_event(sym, module, handles.for_module(module), filter);
                    if sym == EV_RETURN_TO_LOBBY && !self.arena.private {
                        self.return_ev = Some(ev.to_vec());
                    }
                    for a in &joined {
                        if let Some(p) = self.peers.get_mut(a) {
                            p.t.queue_reliable(COMPONENT_EVENT, &ev);
                        }
                    }
                }
                Act::Countdown(secs) => {
                    self.arena.countdown = secs;
                    self.arena.countdown_running = secs > 0.0;
                }
                Act::Phase(ph) => {
                    debug!(phase = ?ph, "arena phase");
                    self.arena.phase = ph;
                    if ph == Phase::Playing {
                        self.arena.play_began = Some(Instant::now());
                    }
                    // Each launch spawns players at their team slots: every
                    // game gets the same roster again first (a private
                    // restart reloads the match, and games that lost it
                    // spawned a whole team on one spot, with scoreboards
                    // that differed from player to player).
                    if ph == Phase::Launch {
                        self.roster_dirty = true;
                    }
                }
                Act::Live => {
                    self.arena.disc_live = true;
                    // Only a launch with the disc in the middle is a joust
                    // (the host, 2026-12-09); after a goal it waits on a
                    // team's spawn.
                    self.arena.joust_open = self.arena.flag(VAR_DISC_SPAWN).unwrap_or(2) == 2;
                    self.arena.last_disc = None;
                    self.arena.tracker.reset();
                    // Native republishes "no owner" at main_loop_enter.
                    self.arena.disc_owner = u32::MAX;
                }
                Act::ArmGoals => {
                    self.arena.goals_armed = true;
                    self.arena.round_live = true;
                    self.arena.round_clock = self.arena.clock;
                }
                Act::LaunchFx(fx) => {
                    // Launch count: the server releases the goal pin and
                    // holds the disc on its spawn.
                    if fx.is_some() {
                        // Out of the goal: clients that took the pinned disc
                        // only move to the spawn if the count moves on too.
                        if self.arena.frozen.is_some() {
                            self.arena.bump_resets();
                            debug!(resets = self.arena.disc_resets, "goal pin released: disc to its spawn");
                        }
                        self.arena.frozen = None;
                        self.arena.parked = None;
                        self.arena.server_disc = true;
                        self.arena.disc_live = false;
                    }
                    self.arena.launch_fx = fx;
                }
                Act::Flag(h, v) => self.arena.set_flag(h, v),
                Act::Var(h, v) => self.arena.set_var(h, v),
                Act::Reset(keep) => self.private_reset(keep),
                Act::EndRound => {
                    let mercy = !self.arena.overtime;
                    info!(blue = self.arena.blue, orange = self.arena.red, mercy, "round over");
                    self.arena.end_round(f, mercy);
                    info!(blue_rounds = self.arena.blue_rounds, orange_rounds = self.arena.red_rounds, over = self.arena.phase == Phase::Over, "rounds");
                }
                Act::NewRound => {
                    let a = &mut self.arena;
                    if !a.rules.carry_points() {
                        [a.blue, a.red] = a.rules.start_scores();
                    }
                    a.clock = a.rules.round_secs();
                    a.round_clock = a.clock;
                    a.set_flag(VAR_MERCY_WIN, 0);
                    // A disc left loose at time up: the server takes it back.
                    if std::mem::take(&mut a.disc_loose) {
                        a.server_disc = true;
                        a.disc_live = false;
                        a.disc_owner = u32::MAX;
                        a.holder_state = None;
                        a.last_disc = None;
                    }
                    // Out of the goal and onto the spawn for the walk.
                    a.frozen = None;
                    a.parked = None;
                    a.bump_resets();
                    a.tracker.reset();
                    info!(round = a.rounds_played + 1, "next round");
                }
            }
        }
        // Native sends these every other 120 Hz frame (60/s); at 180 or 200 Hz
        // one per rules frame would be 3x that.
        let fx_due = (f * 60 / frame_hz()) != (f.saturating_sub(1) * 60 / frame_hz());
        if let Some((light, fx)) = self.arena.launch_fx.filter(|_| fx_due) {
            for (sym, module) in [(EV_RESTART_DISC, MOD_MATCH), (light, MOD_DISC_FX), (fx, MOD_DISC_FX)] {
                let ev = component_event(sym, module, handles.for_module(module), FILTER_ALL);
                for a in &joined {
                    if let Some(p) = self.peers.get_mut(a) {
                        p.t.queue_reliable(COMPONENT_EVENT, &ev);
                    }
                }
            }
        }
        // Possession: frames the disc is in someone's hand (not in flight).
        let holding = self.arena.tracker.holding().filter(|_| self.arena.phase == Phase::Playing);
        for p in self.peers.values_mut() {
            if holding.is_some_and(|h| p.slot == Some(usize::from(h))) {
                p.stats.add(Stat::PossessionTime, 1);
                p.extra.holding();
            } else {
                p.extra.possession_run = 0;
            }
        }
        // Every 3 s of play. While time stands still (paused, or counting
        // back in) the rules frame doesn't move, so the wire frame paces
        // them instead: otherwise a pause begun on a stats frame would send
        // them every frame until play resumed.
        // A private match's pre-match too (native 2026-12-08: every 3 s
        // there, empty after a restart), so its scoreboard shows the reset.
        let stats_phase = matches!(self.arena.phase, Phase::Playing | Phase::Goal) || (self.arena.private && self.arena.phase == Phase::Waiting);
        let paced = if frozen { wf % (3 * frame_hz()) == 0 } else { f % (3 * frame_hz()) == 0 };
        let soon = self.arena.stats_soon > 0 && {
            self.arena.stats_soon -= 1;
            self.arena.stats_soon == 0
        };
        if stats_phase && (paced || soon) {
            self.send_stats();
        }
        if std::mem::take(&mut self.arena.awards_due) {
            self.send_stats();
            self.send_top_awards();
            self.send_arena_profile_updates();
        }
        if self.arena.countdown_running && !frozen {
            self.arena.countdown = (self.arena.countdown - dt).max(0.0);
            self.arena.countdown_running = self.arena.countdown > 0.0;
        }
        let a = &self.arena;
        let in_play = a.clock_runs() && a.phase == Phase::Playing;
        let running = if a.private {
            // Goal stops time off: the clock keeps going through the goal
            // celebration and relaunch.
            // Overtime runs its own 2:00 clock while in play.
            a.round_live && (in_play || (!a.overtime && !a.rules.goal_stops_time() && matches!(a.phase, Phase::Goal | Phase::Launch)))
        } else {
            in_play
        };
        if running && !frozen {
            self.arena.clock = (self.arena.clock - dt).max(0.0);
            if self.arena.clock <= 0.0 {
                // This frame's schedule already ran: what time up starts
                // begins next frame, or its first frame's acts land on the
                // second's and the first state (round_over_enter) is never
                // replicated.
                let f = f + 1;
                let a = &mut self.arena;
                if !a.private && a.blue == a.red && a.public().sudden_death {
                    let again = a.overtime;
                    a.start_sudden_death(f);
                    info!(score = a.blue, again, "time up, tied: sudden death");
                } else if !a.private {
                    info!(blue = a.blue, orange = a.red, "match over");
                    a.end_match(f);
                } else if a.blue == a.red && (a.overtime || a.rules.overtime(a.rounds_played + 1 >= a.total_rounds)) {
                    // Tied: the draw and overtime calls, everyone back to the
                    // launchers, then a launch; the next goal wins the round.
                    // A scoreless overtime round goes again.
                    let again = a.overtime;
                    a.start_sudden_death(f);
                    info!(score = a.blue, again, "time up, tied: overtime");
                } else {
                    info!(blue = a.blue, orange = a.red, "time up: round over");
                    a.end_round(f, false);
                    info!(blue_rounds = a.blue_rounds, orange_rounds = a.red_rounds, over = a.phase == Phase::Over, "rounds");
                }
            }
        }
        // Back to waiting if a match never started and a team emptied.
        if self.arena.phase == Phase::Countdown && !self.arena.private {
            let (b, o) = self.team_counts();
            if b < self.arena.min_per_team || o < self.arena.min_per_team {
                self.arena.schedule.clear();
                self.arena.phase = Phase::Waiting;
                self.arena.state = ST_PRE_MATCH;
                self.arena.countdown = self.arena.public().pre_match_secs;
                self.arena.countdown_running = false;
                info!("a team emptied before launch: waiting again");
            }
        }
        // Server-side disc, only while the server owns it (native: not
        // while a player holds it).
        // The disc state's timestamp: real µs since the session began, the
        // base the clients' own disc stamps use (theirs run ~2.7 s ahead of
        // it; native's server ran ~2.6 s ahead of its client). Counting ticks
        // drifted 30 s behind in 2 minutes and restarted on a rematch, and
        // a client then ignored the holder's disc until it grabbed it itself.
        // Native (two-client capture): the server's stamp runs well ahead
        // of every client's (93 s vs 57 s / 40 s), so a client always takes
        // the server's disc as newer than its own last one. Ours ran ~2.8 s
        // behind, and after a goal the last holder ignored the server's disc
        // (pin and relaunch) and kept flying its own.
        self.arena.disc_us = u64::from(Self::session_stamp(self.started.elapsed().as_micros() as u64));
        // A holder that left or went silent in play loses the disc to the
        // server (not during a pause: time stands still for the holder too).
        if self.arena.disc_free() && !self.arena.server_disc {
            if frozen {
                self.arena.disc_heard = Instant::now();
            } else {
                let holder = if self.arena.granted != u32::MAX { self.arena.granted } else { self.arena.disc_owner };
                let gone = holder != u32::MAX && !self.handle_present(holder);
                let silent = self.arena.disc_heard.elapsed();
                // Free play nobody has touched yet: leave the disc alone.
                let untouched = holder == u32::MAX && self.arena.phase != Phase::Playing;
                if !untouched && (gone || silent > DISC_SILENCE) {
                    self.arena.park_disc();
                    debug!(holder, gone, silent_ms = silent.as_millis() as u64, at = ?self.arena.parked, moving = ?self.arena.sim.map(|s| s.v), resets = self.arena.disc_resets, "disc holder gone or silent: the server takes the disc and simulates it");
                }
            }
        }
        if self.arena.server_disc && !self.server_disc_was {
            // The server took the disc back: clients treat it as unowned
            // (their next grab says believed = none), so the table must too,
            // or every grab is declined and plays the steal sound. The
            // generation stays: clients only move theirs on a goal, and a
            // grant whose generation they don't expect is ignored by the
            // other clients.
            for e in self.touch.values_mut() {
                e.owner = u32::MAX;
            }
            // Nobody holds it now: the next grant names the next holder.
            self.arena.granted = u32::MAX;
        }
        self.server_disc_was = self.arena.server_disc;
        // Someone took it, or it went back to a spawn or into a goal.
        if !self.arena.server_disc || self.arena.frozen.is_some() || self.arena.parked.is_none() {
            self.arena.sim = None;
            self.arena.shot = None;
        }
        if self.arena.server_disc {
            let mut d = captured().disc_physics;
            // [8..16]: the state's timestamp (µs, the clients' shared clock).
            // The captured template has 0x12 in the high word; native sends
            // 0 there. With it, every client transform looks older than the
            // server's last one, so clients drop the holder's disc for good.
            d[8..16].copy_from_slice(&self.arena.disc_us.to_le_bytes());
            // High nibble (native): 1 before play and on a goal, a running
            // counter through the launch count, 2 once play starts. Low
            // nibble: the reset count (+3 per goal).
            let hi = if self.arena.launch_fx.is_some() {
                ((wf / 2) & 0xf) as u32
            } else if self.arena.disc_live {
                2
            } else {
                1
            };
            d[24..28].copy_from_slice(&((hi << 4) | (self.arena.disc_resets & 0xf)).to_le_bytes());
            let mut sim_vel = None;
            let mut entered = None;
            if let Some(mut b) = self.arena.sim {
                let now = Instant::now();
                let dt = if frozen { 0.0 } else { now.saturating_duration_since(self.arena.sim_at).as_secs_f32() };
                self.arena.sim_at = now;
                b.fly(super::walls::solid(self.info.level), super::body::disc(), dt);
                let p = b.p;
                let at = ((p[0] * 1000.0).round() as i32, (p[1] * 1000.0).round() as i32, (p[2] * 1000.0).round() as i32);
                let before = self.arena.parked.replace(at);
                if self.arena.phase == Phase::Playing && self.arena.goals_armed {
                    entered = self.arena.enters_goal(before, at);
                }
                self.arena.parked_turn = Some((b.q, b.w));
                self.arena.sim = (b.v != [0.0; 3]).then_some(b);
                sim_vel = Some(b.v);
            }
            let (x, y, depth) = match self.arena.frozen.or(self.arena.parked) {
                Some(p) => p,
                None => {
                    let base = baseline(self.info.data(), self.info.mode).and_then(|b| var_raw(&b[0], VAR_DISC_SPAWN)).unwrap_or(2);
                    disc_spawn_pos(self.arena.flag(VAR_DISC_SPAWN).unwrap_or(base as u8))
                }
            };
            msg::write_disc_transform(&mut d, x, y, depth);
            if let Some(v) = sim_vel {
                msg::write_disc_velocity(&mut d, v);
            }
            if self.arena.frozen.is_none()
                && self.arena.parked.is_some()
                && let Some((q, w)) = self.arena.parked_turn
            {
                msg::write_disc_turn(&mut d, q, w);
            }
            if self.arena.goal_flight > 0 {
                self.arena.goal_flight -= 1;
                if let Some(h) = self.arena.holder_state.as_deref().filter(|h| h.len() == d.len()) {
                    d.copy_from_slice(h);
                    d[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
                    d[8..16].copy_from_slice(&self.arena.disc_us.to_le_bytes());
                    d[24..28].copy_from_slice(&(self.arena.disc_resets & 0xf).to_le_bytes());
                }
                if self.arena.goal_flight == 0 {
                    self.arena.holder_state = None;
                }
            }
            let key = key_world_physics(wf, 0x10);
            for a in &joined {
                if let Some(p) = self.peers.get_mut(a) {
                    p.t.queue_mailbox(PHYSICS, key, &d);
                }
            }
            if self.tape.is_some() {
                self.tape_disc = Some(d.to_vec());
            }
            if let Some((goal_idx, hit)) = entered {
                self.score_flown_shot(goal_idx, hit, &d);
            }
        }
    }

    // ── Held-disc gap filling ──────────────────────────────────────────────

    /// A state of the holder's with the disc in their hand: kept, with the
    /// hand's velocity from the one before (both on the holder's own clock).
    fn note_held_disc(&mut self, from: SocketAddr, key: u64, f: &[u8]) {
        let stamp = |d: &[u8]| u32::from_le_bytes([d[8], d[9], d[10], d[11]]);
        let mut vel = [0.0; 3];
        if let Some(prev) = self.arena.disc_fill.as_ref().filter(|p| p.from == from)
            && let (Some((_, x0, y0, z0)), Some((_, x1, y1, z1))) = (msg::disc_transform(&prev.state), msg::disc_transform(f))
        {
            let dt = stamp(f).wrapping_sub(stamp(&prev.state));
            // Two states 4-150 ms apart on the holder's clock.
            if (4_000..150_000).contains(&dt) {
                let dt = dt as f32;
                vel = [(x1 - x0) as f32 / dt, (y1 - y0) as f32 / dt, (z1 - z0) as f32 / dt];
                let speed = (vel[0] * vel[0] + vel[1] * vel[1] + vel[2] * vel[2]).sqrt() * 1000.0;
                if speed > FILL_MAX_SPEED {
                    vel = vel.map(|v| v * FILL_MAX_SPEED / speed);
                }
            }
        }
        let grip = self.peers.get(&from).and_then(|p| hand_positions(p.tape_body.as_ref(), p.tape_pose.as_ref())).zip(super::replay::decode_body(f)).map(|((l, r), disc)| {
            let off = |h: [f32; 3]| [disc.pos[0] - h[0], disc.pos[1] - h[1], disc.pos[2] - h[2]];
            let (ol, or) = (off(l), off(r));
            let len = |o: [f32; 3]| o[0] * o[0] + o[1] * o[1] + o[2] * o[2];
            if len(or) <= len(ol) { (true, or) } else { (false, ol) }
        });
        // A disc far from both hands is not in one (the pose is stale).
        let grip = grip.filter(|(_, o)| (o[0] * o[0] + o[1] * o[1] + o[2] * o[2]).sqrt() < 0.5);
        self.arena.disc_fill = Some(DiscFill { from, key, state: f.to_vec(), at: Instant::now(), vel, sent_at: None, grip });
    }

    /// Every server frame: while a lossy holder's disc states are missing,
    /// the others get where the disc is likely to be (its last place moved
    /// on at the hand's speed), so it doesn't freeze and jump in the hand.
    /// Only for what others see: the holder gets none, and goals, stats and
    /// grabs go only by the holder's real states. Each prediction's stamp is
    /// behind the time it stands for, so the holder's next real state is
    /// newer and wins.
    fn fill_disc_gap(&mut self) {
        if !DISC_FILL.load(std::sync::atomic::Ordering::Relaxed) || !self.arena_level {
            return;
        }
        let a = &self.arena;
        let live = a.phase == Phase::Playing && a.frozen.is_none() && !a.server_disc;
        let Some(f) = self.arena.disc_fill.as_ref() else { return };
        let gap = f.at.elapsed();
        if !live || gap > FILL_MAX {
            if gap > FILL_MAX {
                self.arena.disc_fill = None;
            }
            return;
        }
        if gap < FILL_AFTER || f.sent_at.is_some_and(|t| t.elapsed() < FILL_EVERY) {
            return;
        }
        // Still the holder, the disc still in their hand.
        let holder = self.peers.get(&f.from).map(|p| (u32::from(p.generation.unwrap_or(0)) << 16) | p.slot.unwrap_or(usize::MAX) as u32);
        if holder != Some(self.arena.granted) {
            self.arena.disc_fill = None;
            return;
        }
        // Only while the holder's own pose still comes in. When their whole
        // game goes quiet (109 of 115 held-disc gaps in four public matches,
        // 2026-12-14), everyone sees their hand frozen: a disc moved on
        // slid out of the frozen hand and snapped back. Left alone, it stays
        // in the hand and both move on together, as on native.
        let f_at = f.at;
        if !self.peers.get(&f.from).and_then(|p| p.pose_at).is_some_and(|t| t > f_at + FILL_AFTER / 2) {
            return;
        }
        let Some(f) = self.arena.disc_fill.as_ref() else { return };
        let Some((_, x, y, z)) = msg::disc_transform(&f.state) else { return };
        let mut d: [u8; 64] = f.state.as_slice().try_into().expect("64");
        // In the hand the holder's pose shows now, where it sat in it; else
        // moved on at the hand's last speed.
        let hands = self.peers.get(&f.from).and_then(|p| hand_positions(p.tape_body.as_ref(), p.tape_pose.as_ref()));
        if let (Some((right, o)), Some((l, r))) = (f.grip, hands) {
            let h = if right { r } else { l };
            let mm = |v: f32| (v * 1000.0).round() as i32;
            msg::write_disc_transform(&mut d, mm(h[0] + o[0]), mm(h[1] + o[1]), mm(h[2] + o[2]));
        } else {
            let us = gap.as_micros() as f32;
            let at = |p: i32, v: f32| p + (v * us).round() as i32;
            msg::write_disc_transform(&mut d, at(x, f.vel[0]), at(y, f.vel[1]), at(z, f.vel[2]));
        }
        let stamp = u32::from_le_bytes([d[8], d[9], d[10], d[11]]).wrapping_add((gap - FILL_AFTER).as_micros() as u32);
        d[8..12].copy_from_slice(&stamp.to_le_bytes());
        d[24] = (d[24] & 0xf0) | (self.arena.disc_resets & 0xf) as u8;
        let (from, key) = (f.from, f.key);
        let sender = self.peers.get(&from).and_then(|p| p.slot);
        for (addr, p) in self.peers.iter_mut() {
            if *addr != from && p.stage == Stage::Joined && p.spawned() && !p.hides(sender) {
                p.t.queue_mailbox(PHYSICS, key, &d);
            }
        }
        if let Some(f) = self.arena.disc_fill.as_mut() {
            f.sent_at = Some(Instant::now());
        }
    }

    /// A state of the thrower's with the disc flying: kept, to fly on from
    /// if their next ones are late.
    fn note_flight(&mut self, from: SocketAddr, key: u64, f: &[u8]) {
        let (Ok(state), Some((_, x, y, z)), Some(v)) = (<[u8; 64]>::try_from(f), msg::disc_transform(f), msg::disc_velocity(f)) else {
            self.arena.flight_fill = None;
            return;
        };
        let p = [x as f32 / 1000.0, y as f32 / 1000.0, z as f32 / 1000.0];
        let (q, w) = msg::disc_turn(f).unwrap_or(([0.0, 0.0, 0.0, 1.0], [0.0; 3]));
        self.arena.flight_fill = Some(FlightFill { from, key, state, at: Instant::now(), b: Body { p, v, q, w }, ahead: Duration::ZERO, sent_at: None });
    }

    /// Every server frame: while a lossy thrower's disc states are missing,
    /// the others get the disc flown on in the server's physics (the game's
    /// own: straight lines, its bounces off the level), so a thrown disc
    /// doesn't stall and jump. As the held-disc fill: only for what others
    /// see (not the thrower; goals, stats and grabs go by real states), each
    /// prediction stamped behind the time it stands for so the thrower's
    /// next real state wins, and only while that player still owns it.
    fn fill_flight_gap(&mut self) {
        if !DISC_FILL.load(std::sync::atomic::Ordering::Relaxed) || !self.arena_level {
            return;
        }
        let a = &self.arena;
        let live = a.phase == Phase::Playing && a.frozen.is_none() && !a.server_disc;
        let Some(f) = self.arena.flight_fill.as_ref() else { return };
        let gap = f.at.elapsed();
        if !live || gap > FLIGHT_FILL_MAX {
            self.arena.flight_fill = None;
            return;
        }
        if gap < FILL_AFTER || f.sent_at.is_some_and(|t| t.elapsed() < FILL_EVERY) {
            return;
        }
        let owner = self.peers.get(&f.from).map(|p| (u32::from(p.generation.unwrap_or(0)) << 16) | p.slot.unwrap_or(usize::MAX) as u32);
        if owner != Some(self.arena.granted) {
            self.arena.flight_fill = None;
            return;
        }
        let walls = super::walls::solid(self.info.level);
        let Some(f) = self.arena.flight_fill.as_mut() else { return };
        // On from the last prediction (steps of at most `body::MAX_STEP`).
        while f.ahead < gap {
            let dt = (gap - f.ahead).min(Duration::from_secs_f32(super::body::MAX_STEP));
            f.b.fly(walls, super::body::disc(), dt.as_secs_f32());
            f.ahead += dt;
        }
        let mut d = f.state;
        msg::write_disc_transform(&mut d, (f.b.p[0] * 1000.0).round() as i32, (f.b.p[1] * 1000.0).round() as i32, (f.b.p[2] * 1000.0).round() as i32);
        msg::write_disc_velocity(&mut d, f.b.v);
        msg::write_disc_turn(&mut d, f.b.q, f.b.w);
        let stamp = u32::from_le_bytes([d[8], d[9], d[10], d[11]]).wrapping_add((gap - FILL_AFTER).as_micros() as u32);
        d[8..12].copy_from_slice(&stamp.to_le_bytes());
        d[24] = (d[24] & 0xf0) | (self.arena.disc_resets & 0xf) as u8;
        f.sent_at = Some(Instant::now());
        let (from, key) = (f.from, f.key);
        let sender = self.peers.get(&from).and_then(|p| p.slot);
        for (addr, p) in self.peers.iter_mut() {
            if *addr != from && p.stage == Stage::Joined && p.spawned() && !p.hides(sender) {
                p.t.queue_mailbox(PHYSICS, key, &d);
            }
        }
    }

    /// Every server frame: the disc state forwarded since the last frame
    /// goes out once more, with this frame, to everyone it went to. A copy
    /// whose first got through is the same state (not newer) and changes
    /// nothing; one whose first was lost stands in for it, so a viewer's
    /// lost packet doesn't make the disc skip.
    fn echo_disc(&mut self) {
        let Some(e) = self.arena.disc_echo.take_if(|e| self.frame > e.frame) else { return };
        if self.arena.frozen.is_some() || self.arena.server_disc {
            return;
        }
        let sender = self.peers.get(&e.from).and_then(|p| p.slot);
        for (addr, p) in self.peers.iter_mut() {
            if *addr != e.from && p.stage == Stage::Joined && p.spawned() && !p.hides(sender) {
                p.t.queue_mailbox(PHYSICS, e.key, &e.state);
            }
        }
    }

    /// Every server frame: players whose link is losing packets (the server
    /// had to resend to them within `LOSSY_HOLD`) get each other player's
    /// latest body and player state once more, with this frame. As with
    /// the disc, a copy of a state that got through changes nothing; one
    /// whose first was lost stands in for it, so the others don't stutter
    /// for them. Only to lossy links: everyone's states twice to everyone
    /// would double the server's largest traffic.
    fn echo_bodies(&mut self) {
        let now = Instant::now();
        for p in self.peers.values_mut() {
            let r = p.t.stats.resends;
            if r > p.resends_seen {
                p.lossy_until = Some(now + LOSSY_HOLD);
            }
            p.resends_seen = r;
        }
        if self.body_echo.is_empty() {
            return;
        }
        let frame = self.frame;
        let due: Vec<((SocketAddr, u64, u32, Option<bool>), (u64, Vec<u8>, u64))> = self.body_echo.iter().filter(|(_, v)| v.2 < frame).map(|(k, v)| (*k, v.clone())).collect();
        for ((from, ty, object, kind), (key, data, _)) in due {
            self.body_echo.remove(&(from, ty, object, kind));
            let sender = self.peers.get(&from).and_then(|p| p.slot);
            for (addr, p) in self.peers.iter_mut() {
                if *addr != from && p.stage == Stage::Joined && p.spawned() && !p.hides(sender) && kind.is_none_or(|k| p.xmas == k) && p.lossy_until.is_some_and(|t| now < t) {
                    p.t.queue_mailbox(ty, key, &data);
                }
            }
        }
    }

    // ── Match replay ───────────────────────────────────────────────────────

    /// Each rules frame: starts the replay when a match begins, writes a
    /// frame at the replay rate, ends it once the match is over.
    fn tape_frame(&mut self) {
        use super::replay;
        let Some(hz) = replay::rate() else { return };
        let phase = self.arena.phase;
        let in_match = matches!(phase, Phase::Launch | Phase::Playing | Phase::Goal | Phase::Over);
        if self.tape.is_none() {
            if !in_match || phase == Phase::Over || !replay::records(self.arena.private) {
                return;
            }
            let header = replay::Header {
                session: self.info.lobby.to_string(),
                private: self.arena.private,
                client: "SERVER".into(),
                ip: [0; 4],
            };
            let Some(rec) = replay::Recorder::start(header, &self.info.lobby.to_string()) else { return };
            info!(lobby = %self.info.lobby, path = %rec.path.display(), hz, "replay: recording the match");
            let summary = replay::Summary {
                recorder: format!("echo-rust-server {}", env!("CARGO_PKG_VERSION")),
                lobby: self.info.lobby.to_string(),
                map: super::filter::level_name(self.info.level),
                private: self.arena.private,
                ..Default::default()
            };
            // Flags from before the match are not this match's.
            self.gear.take_flagged();
            self.tape = Some(TapeRec { rec, n: 0, last_score: None, score: (self.arena.blue, self.arena.red), over_at: None, summary });
            // Fresh poses only: nothing from before the match.
            self.tape_disc = None;
        }
        // The match ended (and the awards played), or went back to waiting.
        let t = self.tape.as_mut().expect("tape");
        if phase == Phase::Over {
            if t.over_at.is_none() {
                t.summary.ended = if self.arena.clock <= 0.0 { "time up".into() } else { "mercy rule".into() };
            }
            let at = *t.over_at.get_or_insert(Instant::now());
            if at.elapsed() > TAPE_AFTER_MATCH {
                self.tape = None;
                return;
            }
        } else if !in_match {
            t.summary.ended = "back to waiting (players left)".into();
            self.tape = None;
            return;
        }
        t.n += 1;
        let every = (frame_hz() / u64::from(hz)).max(1) as u32;
        if t.n % every != 0 {
            return;
        }
        let players: Vec<replay::PlayerLine> = self
            .tape_roster()
            .into_iter()
            .map(|(slot, team, p)| replay::PlayerLine { slot, team, name: peer_name(p), stats: std::array::from_fn(|i| p.stats.v[i]), left: false, left_at_s: 0.0 })
            .collect();
        // Cheat check flags: for the post.
        let flagged = self.gear.take_flagged();
        for (addr, flag, detail) in flagged {
            let p = self.peers.get(&addr);
            let slot = p.and_then(|p| p.slot).map(|s| s as u16);
            let name = p.map(peer_name).unwrap_or_else(|| "a player who left".to_string());
            let clock = self.arena.clock;
            let t = self.tape.as_mut().expect("tape");
            if t.summary.flags.len() < 200 {
                t.summary.flags.push(replay::FlagLine { at_s: t.rec.elapsed_s(), clock, slot, name, check: flag.name(), detail });
            }
        }
        let t = self.tape.as_mut().expect("tape");
        // Everyone who was in it stays on the list: who's gone keeps their
        // last stats, marked left if they went before the end.
        let (at_s, over) = (t.rec.elapsed_s(), phase == Phase::Over);
        let mut list = players;
        for old in std::mem::take(&mut t.summary.players) {
            if !list.iter().any(|p| p.slot == old.slot && p.name == old.name) {
                let gone = if old.left || old.left_at_s > 0.0 { old } else { replay::PlayerLine { left: !over, left_at_s: at_s, ..old } };
                list.push(gone);
            }
        }
        list.truncate(64);
        t.summary.players = list;
        t.score = (self.arena.blue, self.arena.red);
        let last_score = t.last_score.clone();
        // The disc holder, as the server has it.
        let holder = (!self.arena.server_disc && self.arena.disc_owner != u32::MAX).then_some((self.arena.disc_owner & 0xffff) as u16);
        let hz_f = frame_hz() as f32;
        let mut players = Vec::new();
        for (slot, team, p) in self.tape_roster() {
            let Some(body) = p.tape_body.as_deref().and_then(replay::decode_body) else { continue };
            let pose = p.tape_pose.as_deref().and_then(replay::decode_pose);
            let (head, body_xf, lhand, rhand) = replay::poses(&body, pose.as_ref());
            let v = |s: Stat| p.stats.v[s as usize];
            players.push(replay::PlayerFrame {
                slot,
                team: match team {
                    TEAM_BLUE => 0,
                    TEAM_ORANGE => 1,
                    _ => 2,
                },
                id: replay_id(slot, p),
                name: peer_name(p),
                number: p.jersey.map_or(0, |j| j.min(255) as u8),
                level: 0,
                head,
                body: body_xf,
                lhand,
                rhand,
                vel: body.vel,
                possession: holder == Some(slot),
                stunned: false,
                ping: p.t.ping_us().map_or(0, |u| (u / 1000).min(9999) as u16),
                stats: replay::Stats {
                    assists: v(Stat::Assists),
                    blocks: v(Stat::Blocks),
                    catches: v(Stat::Catches),
                    goals: v(Stat::Goals),
                    interceptions: v(Stat::Interceptions),
                    passes: v(Stat::Passes),
                    points: v(Stat::Points),
                    saves: v(Stat::Saves),
                    steals: v(Stat::Steals),
                    shots_taken: v(Stat::ShotsOnGoal),
                    possession_s: v(Stat::PossessionTime) as f32 / hz_f,
                    stuns: v(Stat::Stuns),
                },
            });
        }
        let disc = self.tape_disc.as_deref().and_then(replay::decode_body).map(|b| replay::Disc { xf: replay::Xf { pos: b.pos, ori: b.ori }, vel: b.vel });
        let status = match phase {
            Phase::Waiting | Phase::Countdown => replay::status::PRE_MATCH,
            Phase::Launch => replay::status::ROUND_START,
            Phase::Playing if self.arena.overtime => replay::status::SUDDEN_DEATH,
            Phase::Playing => replay::status::PLAYING,
            Phase::Goal => replay::status::SCORE,
            Phase::Over => replay::status::POST_MATCH,
        };
        let frame = replay::Frame {
            status,
            clock: self.arena.clock,
            blue: self.arena.blue.min(255) as u8,
            orange: self.arena.red.min(255) as u8,
            paused: self.arena.paused,
            unpausing: !self.arena.paused && self.arena.resume > 0.0,
            disc,
            players,
            last_score,
        };
        self.tape.as_mut().expect("tape").rec.frame(frame);
    }

    /// The match's players and spectators: (slot, team, peer).
    fn tape_roster(&self) -> Vec<(u16, u8, &Peer)> {
        let mut v: Vec<(u16, u8, &Peer)> = self
            .peers
            .values()
            .filter(|p| p.stage == Stage::Joined)
            .filter_map(|p| Some((u16::try_from(p.slot?).ok()?, p.team, p)))
            .collect();
        v.sort_by_key(|e| e.0);
        v
    }

    // ── Match stats ────────────────────────────────────────────────────────

    /// Native, every 3 s of play: one `SR15NetReliableStatUpdate` per player
    /// (`[slot u32]` + JSON of `add` deltas since the last one, `{}` when
    /// nothing changed) and one `SR15NetReliableTeamStatUpdate` per team
    /// (running totals). These fill the scoreboard.
    fn send_stats(&mut self) {
        let joined = self.joined();
        let mut msgs: Vec<(usize, Vec<u8>)> = Vec::new();
        let mut team = [Stats::default(); 2];
        for p in self.peers.values() {
            let Some(slot) = p.slot else { continue };
            if let Some(t) = team.get_mut(usize::from(p.team)) {
                for (k, v) in p.stats.v.iter().enumerate() {
                    t.v[k] += v;
                }
            }
            // Running totals, every key native's screen list names (only
            // non-zero ones, as native omits uncredited stats).
            // The client drops it unless the high half is the player's
            // generation for that slot.
            let generation = p.generation.unwrap_or(p.genidx);
            let mut m = ((u32::from(generation) << 16) | slot as u32).to_le_bytes().to_vec();
            m.extend_from_slice(p.stats.to_json(frame_hz()).as_bytes());
            m.push(0);
            msgs.push((slot, m));
        }
        let mut team_msgs = Vec::new();
        for (i, t) in team.iter().enumerate() {
            let mut m = (i as u16).to_le_bytes().to_vec();
            // The twelve records follow the screen-stat order (`stats::STAT_NAMES`).
            for (k, h) in TEAM_STATS.iter().enumerate() {
                let (mant, exp) = if k == TS_POSSESSION {
                    ((t.v[k] as u64 * 64 / frame_hz()) as i32, -6)
                } else {
                    (t.v[k] as i32, 0)
                };
                m.extend_from_slice(&h.to_le_bytes());
                m.extend_from_slice(&mant.to_le_bytes());
                m.extend_from_slice(&if mant == 0 { 0i32 } else { exp }.to_le_bytes());
                m.extend_from_slice(&u32::from(mant != 0).to_le_bytes());
            }
            team_msgs.push(m);
        }
        if let Some((_, m)) = msgs.first() {
            debug!(players = msgs.len(), to = joined.len(), first = %String::from_utf8_lossy(&m[4..]), "stat update");
        }
        for a in &joined {
            let unseen = self.peers.get(a).map(|p| p.unseen.clone()).unwrap_or_default();
            for (_, m) in msgs.iter().filter(|(s, _)| !unseen.contains(s)) {
                self.reliable_to(*a, STAT_UPDATE, m);
            }
            for m in &team_msgs {
                self.reliable_to(*a, TEAM_STAT_UPDATE, m);
            }
        }
    }

    /// The combat match's stats: the gear's damage and kills, time on the
    /// objective, and native's update every 3 s.
    fn combat_stats(&mut self, dt: f32, now: Instant) {
        let Some(c) = self.combat.as_ref() else { return };
        if c.phase == super::combat::Phase::Waiting {
            self.gear.credits.clear();
            self.recent_hits.clear();
            self.combat_stat_clock = 0.0;
            for p in self.peers.values_mut() {
                p.cstats = CombatStats::default();
            }
            return;
        }
        let playing = c.phase == super::combat::Phase::Playing;
        let counting = c.counting();
        let mut objective: HashMap<SocketAddr, bool> = HashMap::new();
        for (a, p) in &self.peers {
            if p.stage == Stage::Joined && matches!(p.team, TEAM_BLUE | TEAM_ORANGE) {
                objective.insert(*a, !self.gear.immune(a, "disable_objectives") && self.gear.body_pos(*a).is_some_and(|q| c.on_objective(q)));
            }
        }
        let credits: Vec<super::gear::Credit> = self.gear.credits.drain(..).collect();
        // The point changed hands: the new holders on it captured it.
        let owner_now = c.capture_owner();
        if playing && owner_now != self.cap_owner && let Some(t) = owner_now {
            for (a, o) in &objective {
                if let Some(p) = self.peers.get_mut(a)
                    && *o
                    && p.team == t
                {
                    p.cstats.hill_captures += 1;
                }
            }
        }
        self.cap_owner = owner_now;
        if playing {
            for (a, o) in &objective {
                let alive = self.gear.present(*a);
                if let Some(p) = self.peers.get_mut(a) {
                    p.cstats.played += dt;
                    if *o && alive {
                        p.cstats.objective_time += dt;
                    }
                }
            }
        }
        let on_obj = |a: &SocketAddr| objective.get(a).copied().unwrap_or(false);
        for cr in credits {
            match cr {
                super::gear::Credit::Damage { by, victim, amount } => {
                    if let Some(p) = self.peers.get_mut(&victim) {
                        p.cstats.damage_taken += amount;
                    }
                    let Some(by) = by else { continue };
                    let obj = on_obj(&by) || on_obj(&victim);
                    if let Some(p) = self.peers.get_mut(&by) {
                        p.cstats.damage += amount;
                        if obj {
                            p.cstats.objective_damage += amount;
                        }
                    }
                    let hits = self.recent_hits.entry(victim).or_default();
                    hits.retain(|(a, _)| *a != by);
                    hits.push((by, now));
                }
                super::gear::Credit::Heal { by, amount } => {
                    if let Some(p) = self.peers.get_mut(&by) {
                        p.cstats.healing += amount;
                    }
                }
                super::gear::Credit::Stun { by } => {
                    if let Some(p) = self.peers.get_mut(&by) {
                        p.cstats.stuns += 1;
                    }
                }
                super::gear::Credit::Kill { by, victim, head } => {
                    let obj = by.is_some_and(|b| on_obj(&b)) || on_obj(&victim);
                    if let Some(p) = self.peers.get_mut(&victim) {
                        p.cstats.deaths += 1;
                        p.cstats.streak = 0;
                    }
                    let solo = self.recent_hits.get(&victim).is_none_or(|h| h.iter().all(|(a, t)| Some(*a) == by || now.duration_since(*t) > COMBAT_ASSIST_WINDOW));
                    let defend = on_obj(&victim) && by.and_then(|b| self.peers.get(&b)).is_some_and(|p| Some(p.team) == owner_now);
                    if let Some(p) = by.and_then(|b| self.peers.get_mut(&b)) {
                        p.cstats.kills += 1;
                        p.cstats.eliminations += 1;
                        if obj {
                            p.cstats.objective_eliminations += 1;
                        }
                        p.cstats.streak += 1;
                        p.cstats.best_streak = p.cstats.best_streak.max(p.cstats.streak);
                        p.cstats.headshot_kills += u32::from(head);
                        p.cstats.solo_kills += u32::from(solo);
                        p.cstats.hill_defends += u32::from(defend);
                    }
                    // Others who hurt the victim in the last 10 s assisted.
                    let helpers: Vec<SocketAddr> = self
                        .recent_hits
                        .remove(&victim)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|(a, t)| Some(*a) != by && now.duration_since(*t) <= COMBAT_ASSIST_WINDOW)
                        .map(|(a, _)| a)
                        .collect();
                    for a in helpers {
                        if let Some(p) = self.peers.get_mut(&a) {
                            p.cstats.assists += 1;
                        }
                    }
                }
            }
        }
        if counting {
            self.combat_stat_clock += dt;
            if self.combat_stat_clock >= COMBAT_STATS_EVERY {
                self.combat_stat_clock = 0.0;
                self.send_combat_stats();
            }
        }
    }

    /// Native combat: `SR15NetReliableStatUpdate` per player (`[slot u32]` +
    /// the running totals' JSON) and `SR15NetReliableTeamStatUpdate` per team
    /// (`[team u16]` + eight `[stat sym][m i32][e i32][players i32]` records,
    /// value `m * 2^e`, players = how many on the team have any).
    fn send_combat_stats(&mut self) {
        let mut msgs = Vec::new();
        let mut teams: [Vec<CombatStats>; 2] = [Vec::new(), Vec::new()];
        let mut slots: Vec<(usize, &Peer)> = self.peers.values().filter_map(|p| p.slot.map(|s| (s, p))).collect();
        slots.sort_by_key(|(s, _)| *s);
        for (slot, p) in slots {
            if matches!(p.team, TEAM_BLUE | TEAM_ORANGE) {
                teams[usize::from(p.team)].push(p.cstats);
            }
            let generation = p.generation.unwrap_or(p.genidx);
            let mut m = ((u32::from(generation) << 16) | slot as u32).to_le_bytes().to_vec();
            m.extend_from_slice(p.cstats.to_json().as_bytes());
            m.push(0);
            msgs.push(m);
        }
        let mut team_msgs = Vec::new();
        for (i, members) in teams.iter().enumerate() {
            let mut m = (i as u16).to_le_bytes().to_vec();
            for name in super::stats::COMBAT_TEAM_STATS {
                let mut total = 0.0;
                let mut real = false;
                let mut have = 0i32;
                for s in members {
                    let (v, r) = s.get(name);
                    real = r;
                    total += v;
                    have += i32::from(v != 0.0);
                }
                let (mant, exp) = super::stats::mantissa_exp(total, real);
                m.extend_from_slice(&crate::sns::symbol(name).to_le_bytes());
                m.extend_from_slice(&mant.to_le_bytes());
                m.extend_from_slice(&exp.to_le_bytes());
                m.extend_from_slice(&have.to_le_bytes());
            }
            team_msgs.push(m);
        }
        for a in self.joined() {
            for m in &msgs {
                self.reliable_to(a, STAT_UPDATE, m);
            }
            for m in &team_msgs {
                self.reliable_to(a, TEAM_STAT_UPDATE, m);
            }
        }
    }

    /// Native combat at match over: the MVP (`SR15NetTopAwardsMsg`, one
    /// award, from the winning team), one tier reward per player (gold, then
    /// silver, then bronze, in eliminations, objective eliminations and
    /// objective time: the best player without one yet), and each player's
    /// profile change (`SNSRefreshProfileFromServer`: their stats and XP),
    /// which the backend also keeps.
    fn send_combat_awards(&mut self) {
        let Some(c) = self.combat.as_ref() else { return };
        let winner = c.winner.map(|w| match w {
            super::combat::Winner::Blue => Some(TEAM_BLUE),
            super::combat::Winner::Orange => Some(TEAM_ORANGE),
            super::combat::Winner::Draw => None,
        });
        let winner = winner.flatten();
        let capture = c.is_capture();
        struct P {
            addr: SocketAddr,
            slot: usize,
            handle: u32,
            team: u8,
            name: Vec<u8>,
            s: CombatStats,
            xpid: Option<[u64; 2]>,
        }
        let mut players: Vec<P> = self
            .peers
            .iter()
            .filter(|(_, p)| matches!(p.team, TEAM_BLUE | TEAM_ORANGE))
            .filter_map(|(a, p)| {
                let slot = p.slot?;
                let name = p
                    .entrant_header
                    .as_deref()
                    .and_then(|h| h.get(60..96))
                    .map(|n| n.split(|&b| b == 0).next().unwrap_or(&[]).to_vec())
                    .unwrap_or_default();
                let handle = (u32::from(p.generation.unwrap_or(0)) << 16) | slot as u32;
                Some(P { addr: *a, slot, handle, team: p.team, name, s: p.cstats, xpid: p.xpid })
            })
            .collect();
        players.sort_by_key(|p| p.slot);
        if players.is_empty() {
            return;
        }
        let won = |p: &P| winner == Some(p.team);
        // Native's awards (`awards`): the MVP, then three more.
        let defs = &super::awards::COMBAT;
        let values: Vec<Vec<f32>> = players.iter().map(|p| defs.iter().map(|d| p.s.award_value(d.1)).collect()).collect();
        let chosen = super::awards::choose(defs, &values);
        let mvp = chosen.first().map(|&(i, ..)| players[i].slot);
        let picks: Vec<AwardPick> = chosen
            .iter()
            .map(|&(i, k, value)| {
                let p = &players[i];
                let (id, stat) = k.map_or((AWARD_MVP_ID, AWARD_MVP_STAT), |k| (crate::sns::symbol(defs[k].0), crate::sns::symbol(defs[k].1)));
                AwardPick { id, stat, value, slot: p.slot, handle: p.handle, team: u16::from(p.team == TEAM_ORANGE), name: p.name.clone() }
            })
            .collect();
        if !picks.is_empty() {
            let b = top_awards_msg(&picks);
            let names: Vec<&str> = chosen.iter().map(|&(_, k, _)| k.map_or("mvp", |k| defs[k].0)).collect();
            debug!(mvp = %String::from_utf8_lossy(&picks[0].name), awards = ?names, "combat top awards");
            for a in self.joined() {
                self.reliable_to(a, TOP_AWARDS, &b);
            }
        }
        // Tier rewards.
        let tier_stats: [(&str, fn(&CombatStats) -> f32); 3] = [
            ("CombatEliminations", |s| s.eliminations as f32),
            ("CombatObjectiveEliminations", |s| s.objective_eliminations as f32),
            ("CombatObjectiveTime", |s| s.objective_time),
        ];
        let mut tier_xp: HashMap<usize, u64> = HashMap::new();
        let mut rewards = Vec::new();
        for (tier, xp) in [(TIER_GOLD, 150u64), (TIER_SILVER, 100), (TIER_BRONZE, 50)] {
            for (name, get) in &tier_stats {
                let best = players
                    .iter()
                    // One reward a player: not the MVP, not twice.
                    .filter(|p| mvp != Some(p.slot) && !tier_xp.contains_key(&p.slot) && get(&p.s) > 0.0)
                    .max_by(|a, b| get(&a.s).total_cmp(&get(&b.s)).then(b.slot.cmp(&a.slot)));
                let Some(p) = best else { continue };
                let mut b = [0u8; 32];
                b[0..8].copy_from_slice(&crate::sns::symbol(name).to_le_bytes());
                b[8..16].copy_from_slice(&tier.to_le_bytes());
                b[16..24].copy_from_slice(&(p.slot as u64).to_le_bytes());
                b[24..32].copy_from_slice(&xp.to_le_bytes());
                tier_xp.insert(p.slot, xp);
                rewards.push((p.addr, b));
            }
        }
        for (to, b) in rewards {
            self.reliable_to(to, TIER_REWARD, &b);
        }
        // XP and the profile.
        let longest = players.iter().map(|p| p.s.played).fold(0.0f32, f32::max);
        let (day, week) = profile_periods(crate::store::now_secs());
        for p in &players {
            let stayed = longest > 0.0 && p.s.played >= 0.5 * longest;
            let is_mvp = mvp == Some(p.slot);
            let w = won(p);
            let xp = super::stats::combat_xp(w, stayed, is_mvp, tier_xp.get(&p.slot).copied().unwrap_or(0));
            let mut st = serde_json::Map::new();
            let mut add = |k: &str, v: serde_json::Value| {
                st.insert(k.to_string(), serde_json::json!({"op": "add", "val": v, "cnt": 1}));
            };
            let s = p.s;
            for (k, v) in [
                ("CombatObjectiveDamage", s.objective_damage),
                ("CombatObjectiveTime", s.objective_time),
                ("CombatDamage", s.damage),
                ("CombatDamageTaken", s.damage_taken),
            ] {
                if v > 0.0 {
                    add(k, serde_json::json!(v));
                }
            }
            for (k, v) in [
                ("CombatEliminations", s.eliminations),
                ("CombatObjectiveEliminations", s.objective_eliminations),
                ("CombatKills", s.kills),
                ("CombatAssists", s.assists),
                ("CombatDeaths", s.deaths),
            ] {
                if v > 0 {
                    add(k, serde_json::json!(v));
                }
            }
            if winner.is_some() && stayed {
                add(if w { "CombatWins" } else { "CombatLosses" }, serde_json::json!(1));
                if w {
                    add(if capture { "CombatPointCaptureWins" } else { "CombatPayloadWins" }, serde_json::json!(1));
                }
                add(if capture { "CombatPointCaptureGamesPlayed" } else { "CombatPayloadGamesPlayed" }, serde_json::json!(1));
            }
            if is_mvp {
                add("CombatMVPs", serde_json::json!(1));
            }
            if xp > 0 {
                add("XP", serde_json::json!(xp));
            }
            let stats = serde_json::Value::Object(st);
            let mut groups = serde_json::Map::new();
            groups.insert("combat".into(), stats.clone());
            groups.insert(day.clone(), stats.clone());
            groups.insert(week.clone(), stats);
            let delta = serde_json::json!({ "stats": groups });
            debug!(slot = p.slot, xp, won = w, mvp = is_mvp, "combat profile update");
            if let Some([platform, account]) = p.xpid {
                let mut b = platform.to_le_bytes().to_vec();
                b.extend_from_slice(&account.to_le_bytes());
                b.extend_from_slice(delta.to_string().as_bytes());
                b.push(0);
                self.reliable_to(p.addr, REFRESH_PROFILE, &b);
                let id = crate::sns::XpId { platform, account }.token();
                self.fleet_out.push(env(Em::UserServerProfileUpdateRequest(pb::SnsUserServerProfileUpdateRequestMessage {
                    user_id: Some(pb::XPlatformId { id }),
                    // nakama keeps these (its statistics boards) when the
                    // match type is a combat one and the session is its match.
                    payload: serde_json::json!({
                        "matchtype": crate::sns::symbol("echo_combat") as i64,
                        "sessionid": self.info.lobby.to_string(),
                        "update": delta,
                    })
                    .to_string(),
                })));
            }
        }
    }

    /// Native's game server sends the backend a `GOAL` remote log at each
    /// arena goal. Atlas adds them up into the match's score, which its
    /// sessions list and the website show; without them every match read
    /// 0 - 0. Atlas counts a goal for team 0 (blue) or 1 by its type's points.
    fn goal_log(&self, g: &super::stats::GoalInfo, blue_scored: bool, owner: u16) -> pb::Envelope {
        use super::stats::*;
        let goal_type = goal_type_name(g.goal_type, g.points);
        let player = |slot: Option<u16>| {
            slot.and_then(|s| self.slot_addr.get(usize::from(s)).copied().flatten()).and_then(|a| self.peers.get(&a)).map(|p| {
                let id = p.xpid.map(|[platform, account]| crate::sns::XpId { platform, account }.token()).unwrap_or_default();
                let name = p.entrant_header.as_deref().and_then(|h| h.get(60..96)).map(|n| n.split(|&b| b == 0).next().unwrap_or(&[])).unwrap_or(&[]);
                (String::from_utf8_lossy(name).into_owned(), id, i64::from(p.team == TEAM_ORANGE))
            })
        };
        let team = i64::from(!blue_scored);
        let (name, id, _) = player(g.scorer.or(Some(owner))).unwrap_or_default();
        let (prev_name, prev_id, prev_team) = player(g.assister).unwrap_or_default();
        let log = serde_json::json!({
            "message": "Goal",
            "message_type": "GOAL",
            "[session][uuid]": format!("{{{}}}", self.info.lobby.to_string().to_uppercase()),
            "[game_info][game_time]": f64::from(self.arena.round_clock - self.arena.clock),
            "[game_info][is_arena]": true,
            "[game_info][is_capture_point]": false,
            "[game_info][is_combat]": false,
            "[game_info][is_payload]": false,
            "[game_info][is_private]": self.arena.private,
            "[game_info][is_social]": false,
            "[game_info][level]": "mpl_arena_a",
            "[game_info][match_type]": if self.arena.private { "Echo_Arena_Private" } else { "Echo_Arena" },
            "[goal_type]": goal_type,
            "[player_info][displayname]": name,
            "[player_info][teamid]": team,
            "[player_info][userid]": id,
            "[prev_player][displayname]": prev_name,
            "[prev_player][teamid]": if g.assister.is_some() { prev_team } else { -1 },
            "[prev_player][userid]": prev_id,
            "[was_headbutt]": matches!(g.goal_type, GOAL_HEADBUTT | GOAL_LONG_HEADBUTT),
        });
        debug!(goal_type, team, "goal log to the backend");
        env(Em::RemoteLogSetV3(pb::SnsRemoteLogSetV3Message { user_id: None, log_level: 2, logs: vec![log.to_string()] }))
    }

    /// An arena match is over: each player's totals, win or loss, to the
    /// backend as an `SNSUserServerProfileUpdateRequest` (nakama adds them to
    /// its statistics boards, as it does a combat match's). Native's game
    /// server reports arena stats in post-match remote logs over a login
    /// session of its own, which this server does not have.
    fn send_arena_profile_updates(&mut self) {
        let a = &self.arena;
        let result = if a.private && a.blue_rounds != a.red_rounds { a.blue_rounds.cmp(&a.red_rounds) } else { a.blue.cmp(&a.red) };
        let mut out = Vec::new();
        for p in self.peers.values().filter(|p| p.stage == Stage::Joined && matches!(p.team, TEAM_BLUE | TEAM_ORANGE)) {
            let Some([platform, account]) = p.xpid else { continue };
            let delta = arena_profile_delta(&p.stats, p.team == TEAM_BLUE, result);
            out.push(env(Em::UserServerProfileUpdateRequest(pb::SnsUserServerProfileUpdateRequestMessage {
                user_id: Some(pb::XPlatformId { id: crate::sns::XpId { platform, account }.token() }),
                payload: serde_json::json!({
                    "matchtype": crate::sns::symbol("echo_arena") as i64,
                    "sessionid": self.info.lobby.to_string(),
                    "update": delta,
                })
                .to_string(),
            })));
        }
        debug!(players = out.len(), "arena profile updates");
        self.fleet_out.extend(out);
    }

    /// Native, at match over: `SR15NetTopAwardsMsg` = `[count u8]`, then
    /// arrays of `count`: award ids, stat hashes, values (u64 each), slots
    /// (u64), handles (u32), teams (u16), names (32 bytes), and a u16 each.
    /// Native sends four (MVP and three stat awards); ours sent only the MVP
    /// and the end-of-match board showed only that. Then the tier rewards.
    fn send_top_awards(&mut self) {
        let hz = frame_hz() as f32;
        let players: Vec<(usize, u32, u16, Vec<u8>, Stats, super::stats::ArenaExtra)> = self
            .peers
            .values()
            .filter(|p| matches!(p.team, TEAM_BLUE | TEAM_ORANGE))
            .filter_map(|p| {
                let slot = p.slot?;
                let name = p
                    .entrant_header
                    .as_deref()
                    .and_then(|h| h.get(60..96))
                    .map(|n| n.split(|&b| b == 0).next().unwrap_or(&[]).to_vec())
                    .unwrap_or_default();
                let handle = (u32::from(p.generation.unwrap_or(0)) << 16) | slot as u32;
                Some((slot, handle, u16::from(p.team == TEAM_ORANGE), name, p.stats, p.extra))
            })
            .collect::<Vec<_>>();
        let mut players = players;
        players.sort_by_key(|p| p.0);
        // Native's awards (`awards`): the MVP, then three more.
        let defs = &super::awards::ARENA;
        let values: Vec<Vec<f32>> = players.iter().map(|p| defs.iter().map(|d| arena_award_value(&p.4, &p.5, d.1, hz)).collect()).collect();
        let chosen = super::awards::choose(defs, &values);
        let picks: Vec<AwardPick> = chosen
            .iter()
            .map(|&(i, k, value)| {
                let p = &players[i];
                let (id, stat) = k.map_or((AWARD_MVP_ID, AWARD_MVP_STAT), |k| (crate::sns::symbol(defs[k].0), crate::sns::symbol(defs[k].1)));
                AwardPick { id, stat, value, slot: p.0, handle: p.1, team: p.2, name: p.3.clone() }
            })
            .collect();
        if picks.is_empty() {
            return;
        }
        let m = top_awards_msg(&picks);
        let names: Vec<&str> = chosen.iter().map(|&(_, k, _)| k.map_or("mvp", |k| defs[k].0)).collect();
        debug!(mvp = %String::from_utf8_lossy(&picks[0].name), awards = ?names, "top awards");
        for a in self.joined() {
            self.reliable_to(a, TOP_AWARDS, &m);
        }
        // Tier rewards: gold, silver, bronze (150/100/50 XP) in Goals,
        // Assists and Saves, golds first. One reward a player: nobody who
        // already has a top award, and nobody twice.
        let mut tiers = Vec::new();
        let mut given: Vec<usize> = picks.iter().map(|p| p.slot).collect();
        for (tier, xp) in [(TIER_GOLD, 150u64), (TIER_SILVER, 100), (TIER_BRONZE, 50)] {
            for s in [Stat::Goals, Stat::Assists, Stat::Saves] {
                let best = players.iter().filter(|p| p.4.get(s) > 0 && !given.contains(&p.0)).max_by_key(|p| (p.4.get(s), p.4.get(Stat::Points)));
                let Some(p) = best else { continue };
                let mut b = [0u8; 32];
                b[0..8].copy_from_slice(&TEAM_STATS[s as usize].to_le_bytes());
                b[8..16].copy_from_slice(&tier.to_le_bytes());
                b[16..24].copy_from_slice(&(p.0 as u64).to_le_bytes());
                b[24..32].copy_from_slice(&xp.to_le_bytes());
                given.push(p.0);
                tiers.push((p.0, b));
            }
        }
        for (slot, b) in tiers {
            if let Some(a) = self.slot_addr.get(slot).copied().flatten() {
                self.reliable_to(a, TIER_REWARD, &b);
            }
        }
    }

    // ── Replicated variables ───────────────────────────────────────────────

    fn replicate(&mut self) {
        let Some(base) = baseline(self.info.data(), self.info.mode) else { return };
        // A level hosted on another's data: its vars name the level the client
        // loaded (the captured ones name the data's).
        let relabelled: Vec<Vec<u8>>;
        let base: &[Vec<u8>] = if self.info.level == self.info.data() {
            base
        } else {
            relabelled = base.iter().map(|b| relabel_level(b, self.info.level)).collect();
            &relabelled
        };
        let frame = self.wire_frame;
        let server_frame = self.frame;
        let arena = self.arena_level;
        // The lobby's vars this server changed (the Fury's engine, the discs'
        // first grabs): on a change, and every second for those who joined since.
        let (lobby_vars, lobby_changed) = if self.social {
            // The combat room's barriers: their vars follow them (native).
            let down = self.gear.barriers_down();
            self.props.set_barriers_down(&down);
            let (v, c) = self.props.vars();
            // Versioned vars keep the baseline's high word; ours is the low one.
            let v = v
                .iter()
                .map(|&(h, x)| {
                    if super::props::lo32_var(h) {
                        (h, (var_raw(&base[0], h).unwrap_or(0) & !0xffff_ffff) | (x & 0xffff_ffff))
                    } else {
                        (h, x)
                    }
                })
                .collect();
            (v, c)
        } else {
            (Vec::new(), false)
        };
        // The christmas players' own (their Fury's engine), over the shared ones.
        let (xmas_vars, xmas_changed) = match self.xmas_props.as_mut() {
            Some(x) if self.social => {
                let (v, c) = x.vars();
                (v.to_vec(), c)
            }
            _ => (Vec::new(), false),
        };
        let has_xmas = self.xmas_props.is_some();
        let lobby_changed = lobby_changed || xmas_changed;
        let lobby_due = !(lobby_vars.is_empty() && xmas_vars.is_empty()) && (lobby_changed || server_frame % frame_hz() == 0);
        let a = &self.arena;
        // The arena's own vars; everything in `a.vars` is applied first, so
        // these win (none of them are ever put in `a.vars`).
        let dynamic = |h: u64, old: u64| -> Option<u64> {
            Some(match h {
                VAR_GAME_STATE => a.state,
                VAR_GAME_CLOCK => with_f32(old, a.clock),
                VAR_COUNTDOWN => with_f32(old, a.countdown),
                VAR_BLUE_SCORE => Val::Lo32(a.blue).resolve(old),
                VAR_RED_SCORE => Val::Lo32(a.red).resolve(old),
                VAR_TOTAL_ROUNDS => Val::Lo32(a.total_rounds).resolve(old),
                VAR_BLUE_ROUND_SCORE => Val::Lo32(a.blue_rounds).resolve(old),
                VAR_RED_ROUND_SCORE => Val::Lo32(a.red_rounds).resolve(old),
                VAR_ROUND_COUNTER => Val::Lo32(a.round_counter()).resolve(old),
                VAR_OVERTIME => old & 0xffff_ffff_0000_0000,
                VAR_DISC_OWNER => u64::from(a.disc_owner),
                _ => return None,
            })
        };
        let value = |stream: usize, h: u64, old: u64| -> Option<u64> {
            if stream == 1 {
                return a.vars1.iter().find(|(k, _)| *k == h).map(|(_, v)| v.resolve(old));
            }
            let mut new = a.vars.iter().find(|(k, _)| *k == h).map(|(_, v)| v.resolve(old));
            if let Some(v) = dynamic(h, old) {
                new = Some(v);
            }
            if let Some(&(_, b)) = a.flags.iter().find(|(k, _)| *k == h) {
                new = Some((new.unwrap_or(old) & !0xff) | u64::from(b));
            }
            new
        };
        // Every entrant's own cease fire var (`msg::entrant_hold_var`): a client
        // obeys only its own entrant's, and native sends all of them to every
        // client. Ours sent only `VAR_HOLD` (entrant 0/0's), so every late
        // joiner's client never had a cease fire: stun and block anywhere in
        // the lobby and through arena goals. Lifted (false) only in the
        // brawler room (lobby); the arena's goal hold is everyone's.
        let entrants: Vec<(u64, bool)> = self
            .peers
            .iter()
            .filter(|(_, p)| p.stage == Stage::Joined)
            .filter_map(|(addr, p)| {
                let slot = p.slot?;
                let var = msg::entrant_hold_var(p.genidx, slot);
                if var.is_none() {
                    debug!(%addr, slot, genidx = p.genidx, "no cease fire var name for this entrant");
                }
                Some((var?, !self.social || self.gear.may_fight(*addr)))
            })
            .collect();
        let tracked: Vec<(u64, u64)> = if arena {
            let raw = |h| var_raw(&base[0], h).unwrap_or(0);
            let mut hs = vec![VAR_GAME_STATE, VAR_BLUE_SCORE, VAR_RED_SCORE];
            if a.private {
                hs.extend([VAR_GAME_CLOCK, VAR_COUNTDOWN, VAR_TOTAL_ROUNDS, VAR_BLUE_ROUND_SCORE, VAR_RED_ROUND_SCORE, VAR_ROUND_COUNTER]);
            } else if a.clock_runs() {
                hs.push(VAR_GAME_CLOCK);
            } else {
                hs.push(VAR_COUNTDOWN);
            }
            // Native publishes the disc owner only once play has begun.
            if matches!(a.phase, Phase::Playing | Phase::Goal | Phase::Over) {
                hs.push(VAR_DISC_OWNER);
            }
            for h in a.flags.iter().map(|e| e.0).chain(a.vars.iter().map(|e| e.0)) {
                if !hs.contains(&h) {
                    hs.push(h);
                }
            }
            let mut t: Vec<(u64, u64)> = hs.into_iter().filter_map(|h| value(0, h, raw(h)).map(|v| (h, v))).collect();
            if let Some(&(_, hold)) = t.iter().find(|(h, _)| *h == VAR_HOLD) {
                for &(var, _) in &entrants {
                    if var != VAR_HOLD {
                        t.push((var, hold));
                    }
                }
            }
            t
        } else {
            Vec::new()
        };
        // Arena: what goes out each frame is only the vars that changed in
        // the last `VAR_REPEAT` (repeated, so one lost packet doesn't lose a
        // change), and all of them once a second. Sending them all every
        // frame (16 bytes each, every flag and var the match has set) made
        // the server's packets ~70% bigger than native's.
        let repeat = (VAR_REPEAT.as_secs_f32() * frame_hz() as f32) as u64;
        for &(h, v) in &tracked {
            if self.arena_changed.get(&h).map(|e| e.0) != Some(v) {
                self.arena_changed.insert(h, (v, server_frame));
            }
        }
        let every = server_frame % frame_hz() == 0;
        let tracked_now: Vec<(u64, u64)> =
            tracked.iter().copied().filter(|(h, _)| every || self.arena_changed.get(h).is_some_and(|e| server_frame.saturating_sub(e.1) <= repeat)).collect();
        let tracked1: Vec<(u64, u64)> = if arena && server_frame <= a.s1_until {
            a.vars1.iter().map(|&(h, v)| (h, v.resolve(var_raw(&base[1], h).unwrap_or(0)))).collect()
        } else {
            Vec::new()
        };
        let fresh = |payload: &[u8], stream: usize| -> Vec<u8> {
            let mut p = payload.to_vec();
            if !arena || p.len() < 30 {
                return p;
            }
            let n = u16::from_le_bytes([p[28], p[29]]) as usize;
            for i in 0..n {
                let o = 30 + i * 16;
                if o + 16 > p.len() {
                    break;
                }
                let h = u64::from_le_bytes(p[o..o + 8].try_into().expect("8"));
                let old = u64::from_le_bytes(p[o + 8..o + 16].try_into().expect("8"));
                if let Some(v) = value(stream, h, old) {
                    p[o + 8..o + 16].copy_from_slice(&v.to_le_bytes());
                }
            }
            p
        };
        let delta = |header: &[u8], vars: &[(u64, u64)]| -> Vec<u8> {
            let mut body = Vec::with_capacity(30 + vars.len() * 16);
            body.extend_from_slice(&header[..24]);
            body.extend_from_slice(&[0; 4]);
            body.extend_from_slice(&(vars.len() as u16).to_le_bytes());
            for (h, v) in vars {
                body.extend_from_slice(&h.to_le_bytes());
                body.extend_from_slice(&v.to_le_bytes());
            }
            body
        };
        // The sequence is one lobby-wide clock (native: frames since the
        // session began, the same for every player; a late joiner's first
        // snapshot came at 0xbdf, not at the first player's 0x13a). Ours
        // counted per player from the captured start, so a late joiner's
        // updates looked as old as the lobby's first ones and its client
        // ignored them: the cease fire (`VAR_HOLD`) never reached it, in the
        // lobby or on an arena goal, and it could stun and block anywhere.
        let stamp = |p: &mut Vec<u8>, seq_off: u64| {
            if p.len() >= 24 {
                let seq = u64::from_le_bytes(p[16..24].try_into().expect("8")).wrapping_add(seq_off);
                p[16..24].copy_from_slice(&seq.to_le_bytes());
                if p.len() >= 28 {
                    p[24..28].copy_from_slice(&(seq as u32).to_le_bytes());
                }
            }
        };
        // A combat match: every entrant's own cease fire, as native sends it
        // (all four maps' recordings): 0 while alive, 1 while dead and
        // waiting to respawn. A client obeys only its own entrant's. Ours sent
        // none, so a client kept whatever it had (the lobby's, or its
        // default): guns folded away, ordnance gone at once, no stuns and tac
        // mods that never came back, for the whole match. Native's high bytes
        // differ per match (one had them all 0); the game reads the flag.
        let mut combat_holds: Vec<(u64, u64)> = if self.combat.is_some() {
            self.peers
                .iter()
                .filter(|(_, p)| p.stage == Stage::Joined)
                .filter_map(|(addr, p)| {
                    let var = msg::entrant_hold_var(p.generation.unwrap_or(p.genidx), p.slot?);
                    if var.is_none() && server_frame % frame_hz() == 0 {
                        // Its game keeps its own cease fire: gun folded away.
                        warn!(%addr, slot = ?p.slot, generation = ?p.generation, genidx = p.genidx, "no cease fire var for this entrant");
                    }
                    Some((var?, u64::from(!self.gear.alive(*addr))))
                })
                .collect()
        } else {
            Vec::new()
        };
        combat_holds.sort_unstable();
        let mut fulls: Vec<Vec<u8>> = base.iter().enumerate().map(|(i, b)| fresh(b, i)).collect();
        // Every joined player's gun heat, 0 until they shoot (native: from the
        // moment they join, in matches and in the lobby, snapshot included).
        let heat: Vec<(u64, u64)> = if arena {
            Vec::new()
        } else {
            let joined: Vec<(SocketAddr, u32)> = self
                .peers
                .iter()
                .filter(|(_, p)| p.stage == Stage::Joined)
                .filter_map(|(a, p)| Some((*a, u32::try_from(p.slot?).ok()?)))
                .collect();
            self.gear.heat_vars(&joined)
        };
        // The lobby's: only the heat vars that changed since the last frame.
        let heat_changed: Vec<(u64, u64)> = heat.iter().copied().filter(|x| !self.heat_sent.contains(x)).collect();
        self.heat_sent = heat.clone();
        // The lobby's cease fire (`VAR_HOLD`), per player: lifted (0) only in
        // the brawler room, where the client then lets them stun and block.
        // Native's version in the high word (`LOBBY_HOLD_VERSION`), baseline included.
        let holds: Vec<(u64, u64)> = if self.social {
            entrants.iter().map(|&(var, fight)| (var, msg::LOBBY_HOLD_VERSION | u64::from(!fight))).collect()
        } else {
            Vec::new()
        };
        if let Some(f) = fulls.first_mut() {
            if self.social {
                *f = msg::with_var(f, VAR_HOLD, msg::LOBBY_HOLD_VERSION | 1);
                for &(var, v) in &holds {
                    *f = msg::with_var_added(f, var, v);
                }
                for &(var, v) in &heat {
                    *f = msg::with_var_added(f, var, v);
                }
            } else if arena {
                // The goal hold, for every entrant (`tracked` has them).
                for &(var, _) in &entrants {
                    if let Some(&(_, v)) = tracked.iter().find(|(h, _)| *h == var) {
                        *f = msg::with_var_added(f, var, v);
                    }
                }
            } else {
                for &(var, v) in combat_holds.iter().chain(&heat) {
                    *f = msg::with_var_added(f, var, v);
                }
            }
        }
        let gear = &self.gear;
        // The combat mode's vars: those that changed every frame, all of them
        // twice a second (late joiners, lost packets).
        let combat_vars = self.combat.as_ref().map(|c| {
            let mut all: Vec<(u64, u64)> = c.vars().into_iter().map(|(h, v)| (h, v.resolve(var_raw(&base[0], h).unwrap_or(0)))).collect();
            // Each player's gun heat (native sends it with the mode's vars).
            all.extend_from_slice(&heat);
            let every = server_frame % (frame_hz() / 2).max(1) == 0;
            let changed: Vec<(u64, u64)> = all.iter().copied().filter(|(h, v)| every || self.combat_sent.get(h) != Some(v)).collect();
            (all, changed)
        });
        if let Some((all, _)) = &combat_vars {
            self.combat_sent = all.iter().copied().collect();
        }
        let second = server_frame % frame_hz() == 0;
        for (addr, p) in self.peers.iter_mut() {
            if p.stage != Stage::Joined || !p.rep_ready {
                continue;
            }
            let slot = p.slot.unwrap_or(0) as u64;
            // The full set goes out unreliably: again every half second until
            // the client confirms it. A client without it stays on the loading
            // screen for good (2026-12-15: a 0.7.0 host with 15-26% packet
            // loss; arena sent it once).
            let first = !p.rep_sent;
            if first {
                p.rep_waiting.clear();
            }
            let full = first || (!p.rep_waiting.is_empty() && server_frame.saturating_sub(p.rep_full_at) >= frame_hz() / 2);
            if full {
                p.rep_full_at = server_frame;
                for (stream, b) in fulls.iter().enumerate() {
                    let id = stream as u32;
                    if !first && !p.rep_waiting.iter().any(|w| w.0 == id) {
                        continue; // this one arrived
                    }
                    let mut body = b.clone();
                    stamp(&mut body, server_frame);
                    if body.len() >= 20 {
                        // A client that never confirms: keep the latest few.
                        if p.rep_waiting.len() >= 32 {
                            p.rep_waiting.remove(0);
                        }
                        p.rep_waiting.push((id, u32::from_le_bytes([body[16], body[17], body[18], body[19]])));
                    }
                    p.t.queue_mailbox(REPLICATED_VARS, key_replicated(stream, frame, slot), &body);
                }
                p.rep_sent = true;
                p.rep_seq += 1;
                // The baseline has the cease fire on: send ours again next frame.
                p.fight_sent = None;
                p.holds_sent = None;
            } else if arena {
                // Every frame: the vars that changed lately (the clock), and
                // once a second all of them.
                let mut body = delta(&base[0], &tracked_now);
                stamp(&mut body, server_frame);
                p.t.queue_mailbox(REPLICATED_VARS, key_replicated(0, frame, slot), &body);
                if !tracked1.is_empty() && base.len() > 1 {
                    let mut body = delta(&base[1], &tracked1);
                    stamp(&mut body, server_frame);
                    p.t.queue_mailbox(REPLICATED_VARS, key_replicated(1, frame, slot), &body);
                }
                p.rep_seq += 1;
            } else if let Some((_, vars)) = combat_vars.as_ref() {
                let mut vars = vars.clone();
                if second || p.holds_sent.as_ref() != Some(&combat_holds) {
                    vars.extend_from_slice(&combat_holds);
                    p.holds_sent = Some(combat_holds.clone());
                }
                let mut body = delta(&base[0], &vars);
                stamp(&mut body, server_frame);
                p.t.queue_mailbox(REPLICATED_VARS, key_replicated(0, frame, slot), &body);
                p.rep_seq += 1;
            } else if self.social {
                let fight = gear.may_fight(*addr);
                if p.fight_sent != Some(fight) {
                    debug!(%addr, fight, slot = ?p.slot, genidx = p.genidx, pos = ?gear.body_pos(*addr), "lobby cease fire {}", if fight { "lifted" } else { "on" });
                }
                let changed = p.holds_sent.as_ref() != Some(&holds);
                if lobby_due || changed || second || !heat_changed.is_empty() {
                    let mut vars = if lobby_due || changed || second { lobby_vars.clone() } else { Vec::new() };
                    if lobby_due || changed || second {
                        if has_xmas && p.xmas {
                            vars.retain(|(h, _)| !xmas_vars.iter().any(|(x, _)| x == h));
                            vars.extend_from_slice(&xmas_vars);
                        }
                        vars.extend_from_slice(&holds);
                    }
                    vars.extend_from_slice(if second { &heat } else { &heat_changed });
                    let mut body = delta(&base[0], &vars);
                    stamp(&mut body, server_frame);
                    p.t.queue_mailbox(REPLICATED_VARS, key_replicated(0, frame, slot), &body);
                    p.rep_seq += 1;
                    p.fight_sent = Some(fight);
                    p.holds_sent = Some(holds.clone());
                } else if base[0].len() >= 24 {
                    // Native (netrec 2026-11-18 21:05, both players): one every
                    // frame, a 24-byte header when nothing changed, so the
                    // sequence and the mailbox keys run on without gaps.
                    let mut body = base[0][..24].to_vec();
                    stamp(&mut body, server_frame);
                    p.t.queue_mailbox(REPLICATED_VARS, key_replicated(0, frame, slot), &body);
                    p.rep_seq += 1;
                }
            }
        }
    }

    /// The quarter court (`props`): a goal's score update to everyone, and
    /// the round start 3 s on, as native's server sends them.
    fn lobby_goal(&mut self) {
        if let Some(g) = self.props.take_goal() {
            let handle = self.peers.get(&g.by).and_then(|p| Some((u32::from(p.generation.unwrap_or(p.genidx)) << 16) | p.slot? as u32));
            let mut rec = [0u8; 28];
            rec[0..2].copy_from_slice(&1u16.to_le_bytes());
            rec[2..4].copy_from_slice(&g.points.to_le_bytes());
            rec[4..6].copy_from_slice(&g.goal_type.to_le_bytes());
            rec[6..10].copy_from_slice(&handle.unwrap_or(u32::MAX).to_le_bytes());
            rec[10..14].copy_from_slice(&u32::MAX.to_le_bytes());
            rec[16..20].copy_from_slice(&g.speed.to_le_bytes());
            rec[20..24].copy_from_slice(&g.distance.to_le_bytes());
            rec[24..28].copy_from_slice(&self.started.elapsed().as_secs_f32().to_le_bytes());
            info!(by = %g.by, handle = ?handle, points = g.points, speed = g.speed, distance = g.distance, "quarter court goal: team 1");
            for a in self.joined() {
                self.reliable_to(a, POST_SCORE, &rec);
            }
        }
        if self.props.take_round_start() {
            let ev = component_event(msg::EV_ENABLE_SCORING, msg::MOD_LOBBY_SCORING, msg::LOBBY_SCORING_HANDLE, FILTER_ALL);
            for a in self.joined() {
                self.reliable_to(a, COMPONENT_EVENT, &ev);
            }
        }
        // The christmas lobby's scripts that run on native's server (`xmas.rs`):
        // every christmas player gets them on the actor's handle here, as native's level
        // scripts send them (filter 13).
        for e in self.xmas_props.as_mut().map(|x| x.take_events()).unwrap_or_default() {
            let Some(handle) = msg::social_handle(e.actor) else {
                warn!(actor = format_args!("{:#018x}", e.actor), "christmas lobby: no net handle for a script's actor");
                continue;
            };
            debug!(sym = format_args!("{:#018x}", e.sym), handle, "christmas lobby: script event to all");
            let ev = component_event(e.sym, e.module, handle, FILTER_ALL_ALT);
            for a in self.joined().into_iter().filter(|a| self.in_xmas(*a)).collect::<Vec<_>>() {
                self.reliable_to(a, COMPONENT_EVENT, &ev);
            }
        }
    }

    // ── Private match: terminal rules, buttons, teams ──────────────────────

    fn send_event(&mut self, sym: u64, module: u64) {
        let ev = component_event(sym, module, self.handles.for_module(module), FILTER_ALL);
        for a in self.joined() {
            self.reliable_to(a, COMPONENT_EVENT, &ev);
        }
    }

    /// `SR15NetUIIncSettingMsg` / `SR15NetUIDecSettingMsg` from the terminal.
    fn on_rules_press(&mut self, from: SocketAddr, d: &[u8], inc: bool) {
        if !self.arena.private {
            debug!(%from, "rules press outside a private match");
            return;
        }
        let Some((page, row)) = rules::parse_press(d) else { return };
        // Native echoes every press, clamped or not, stamped with its clock.
        let mut echo = d[..24].to_vec();
        echo.extend_from_slice(&wire_clock().1.to_le_bytes());
        for a in self.joined() {
            self.reliable_to(a, UI_CHANGED_SETTINGS, &echo);
        }
        let Some(i) = Rules::index(page, row) else {
            debug!(page, row, "unknown rules row");
            return;
        };
        let changed = self.arena.rules.press(i, inc);
        if changed {
            self.apply_rule(i);
            self.unready_teams("rules press");
        }
        self.send_event(EV_SETTING_CHANGED, MOD_MATCH);
        if (page, row) == (1, 2) {
            self.send_event(EV_RULES_PANEL_1_2, MOD_RULES_PANEL);
        }
        debug!(page, row, inc, value = self.arena.rules.v[i], changed, "rules press");
    }

    /// A rule set through the client's HTTP API. The client sends its whole
    /// rule set, repeatedly, stepping changed values one at a time; each
    /// one is applied outright.
    fn on_api_rule(&mut self, from: SocketAddr, d: &[u8]) {
        if !self.arena.private {
            return;
        }
        let Some((i, v)) = rules::parse_api(d) else { return };
        if !self.arena.rules.set(i, v) {
            return;
        }
        self.apply_rule(i);
        self.unready_teams("rules set (API)");
        self.send_event(EV_SETTING_CHANGED, MOD_MATCH);
        if i == rules::ROW_RESPAWN_TIME {
            self.send_event(EV_RULES_PANEL_1_2, MOD_RULES_PANEL);
        }
        info!(%from, rule = rules::API_NAMES[i], value = self.arena.rules.v[i], "rules set (API)");
    }

    /// The host sets one of this match's rules (`game-rule`, for one game
    /// while it runs; the others keep theirs): as if set on its RULES
    /// screen. Arena only. The value as it took (clamped to the rule's
    /// range).
    pub fn host_rule(&mut self, name: &str, value: i32) -> Result<i32, String> {
        if !self.arena_level || self.social {
            return Err("not an arena match".into());
        }
        let Some(i) = rules::API_NAMES.iter().position(|n| n.eq_ignore_ascii_case(name.trim())) else {
            return Err(format!("no such rule (one of: {})", rules::API_NAMES.join(", ")));
        };
        if self.arena.rules.set(i, value) {
            self.apply_rule(i);
            self.unready_teams("rules set by the host");
            self.send_event(EV_SETTING_CHANGED, MOD_MATCH);
            if i == rules::ROW_RESPAWN_TIME {
                self.send_event(EV_RULES_PANEL_1_2, MOD_RULES_PANEL);
            }
        }
        Ok(self.arena.rules.v[i])
    }

    /// The host gives this match its own balance changes (`game-balance`,
    /// replacing any it had; empty: the server's alone). Everyone in it gets
    /// the block again at once, as for `rules-reload`. How many were sent it.
    /// The host's `open-doors`: how many events went out (0: not Gauss).
    pub fn host_open_doors(&mut self) -> usize {
        let outs = self.combat.as_ref().map(super::combat::Combat::open_doors).unwrap_or_default();
        let n = outs.len();
        self.combat_outs(outs);
        n
    }

    pub fn host_balance(&mut self, changes: serde_json::Map<String, serde_json::Value>) -> usize {
        self.own_balance = changes;
        self.arena.own_public = super::balance::arena_for_match(&self.own_balance);
        let send: Vec<SocketAddr> = self.joined().into_iter().filter(|a| !self.balance_wait.contains_key(a)).collect();
        for &a in &send {
            self.send_balance(a);
        }
        send.len()
    }

    /// The host's rules were loaded again (`rules-reload`). Everyone gets
    /// the new balance block (the game takes one mid-session, as it does
    /// when EchoCombat is first seen). Public matches read their values as
    /// they go. A private match takes each starting value the host changed
    /// onto its RULES screen, as if pressed there; rows the host left alone
    /// keep what the players chose.
    fn rules_changed(&mut self) {
        self.rules_gen = super::balance::generation();
        self.arena.own_public = super::balance::arena_for_match(&self.own_balance);
        let joined = self.joined();
        let waiting: Vec<SocketAddr> = joined.iter().copied().filter(|a| self.balance_wait.contains_key(a)).collect();
        for a in joined {
            if !waiting.contains(&a) {
                self.send_balance(a);
            }
        }
        let new = super::msg::arena_private_rules();
        let old = std::mem::replace(&mut self.private_defaults, new.clone());
        if !self.arena.private {
            info!(lobby = %self.info.lobby, "rules reloaded: a public match takes them as it goes");
            return;
        }
        let mut changed = Vec::new();
        for i in 0..RULES.len() {
            if old.v[i] != new.v[i] && self.arena.rules.set(i, new.v[i]) {
                self.apply_rule(i);
                changed.push(rules::API_NAMES[i]);
            }
        }
        if !changed.is_empty() {
            self.unready_teams("rules reloaded");
            self.send_event(EV_SETTING_CHANGED, MOD_MATCH);
            self.send_event(EV_RULES_PANEL_1_2, MOD_RULES_PANEL);
        }
        info!(lobby = %self.info.lobby, ?changed, "rules reloaded: the host's changes on this private match's RULES screen");
    }

    /// A private match's rules changed before it started: both teams must
    /// ready again on the new rules (a team ready on the old ones no longer
    /// counts).
    fn unready_teams(&mut self, why: &str) {
        let a = &mut self.arena;
        if !a.private || a.phase != Phase::Waiting || a.ready == [false; 2] {
            return;
        }
        a.ready = [false; 2];
        a.set_var(VAR_BLUE_READY, Val::Lo8(0));
        a.set_var(VAR_ORANGE_READY, Val::Lo8(0));
        info!(why, "private match: rules changed, both teams unready");
    }

    /// Publish rule `i` (setting var and what it drives).
    fn apply_rule(&mut self, i: usize) {
        let a = &mut self.arena;
        let v = a.rules.v[i];
        a.set_var1(RULES[i].var, a.rules.s1_value(i));
        for (h, val) in a.rules.s0_values(i) {
            a.set_var(h, val);
        }
        match RULES[i].target {
            Target::RoundTime if a.phase == Phase::Waiting => {
                a.clock = a.rules.round_secs();
                a.round_clock = a.clock;
            }
            Target::Score(true, _) => a.blue = v as u32,
            Target::Score(false, _) => a.red = v as u32,
            Target::DiscSpawn => a.set_flag(VAR_DISC_SPAWN, rules::disc_spawn(v)),
            Target::TotalRounds => a.total_rounds = v as u32,
            Target::RoundsWon(true) => a.blue_rounds = v as u32,
            Target::RoundsWon(false) => a.red_rounds = v as u32,
            _ => {}
        }
        a.s1_until = self.frame + frame_hz();
    }

    /// Component events a client sends: the private terminal's buttons.
    fn on_client_event(&mut self, from: SocketAddr, d: &[u8]) {
        if d.len() < 18 {
            return;
        }
        let sym = u64::from_le_bytes(d[0..8].try_into().expect("8"));
        let module = u64::from_le_bytes(d[8..16].try_into().expect("8"));
        if let Some(c) = self.combat.as_mut()
            && c.is_private()
            && matches!(sym, BTN_READY_BLUE | BTN_READY_ORANGE | BTN_RESTART_BLUE | BTN_RESTART_ORANGE)
        {
            // A private combat match's terminal (native mp_combat_server_state:
            // a team's own players, spectators and moderators may press its
            // buttons, and the press goes on to everyone else).
            let team = usize::from(matches!(sym, BTN_READY_ORANGE | BTN_RESTART_ORANGE));
            let sender = self.peers.get(&from).map_or(TEAM_SPECTATOR, |p| p.team);
            if !(usize::from(sender) == team || matches!(sender, TEAM_SPECTATOR | TEAM_MODERATOR)) {
                info!(%from, team, sender, "private combat match: the other team's button, ignored");
                return;
            }
            let counted = if matches!(sym, BTN_READY_BLUE | BTN_READY_ORANGE) {
                c.team_ready(team).inspect(|now| info!(%from, team, ready = now, "private combat match: team ready")).is_some()
            } else {
                c.restart_request(team) && {
                    info!(%from, team, "private combat match: team asked for a restart");
                    true
                }
            };
            if counted {
                self.relay_reliable(from, COMPONENT_EVENT, d, false);
            }
            return;
        }
        if let Some(c) = self.combat.as_mut()
            && c.is_private()
            && let Some(outs) = c.rules_press(sym)
        {
            // The RULES page (EchoCombat opens it in Combat): native's
            // game-mode script takes the presses on the server.
            self.combat_outs(outs);
            return;
        }
        if let Some(c) = self.combat.as_mut()
            && c.is_private()
            && matches!(sym, BTN_REMATCH | BTN_LOBBY)
        {
            let outs = if sym == BTN_REMATCH { c.rematch() } else { c.return_to_lobby() };
            info!(%from, rematch = sym == BTN_REMATCH, n = outs.len(), "private combat match: end button");
            self.combat_outs(outs);
            return;
        }
        // A gun venting (an overheat or a manual vent) or taken from its
        // stand: the server's heat meter follows the client (native).
        if (self.combat.is_some() || self.social) && matches!(sym, super::gear::VENT_START_A | super::gear::VENT_START_B | super::gear::VENT_END | super::gear::VENT_MANUAL | super::gear::GUN_TAKEN) {
            self.gear.vent_event(from, sym, Instant::now());
        }
        if self.combat.is_some() {
            // Native relays a client's filter-13 events (the war room, doors,
            // barriers: the level scripts each client runs) to the others,
            // byte for byte; filter-5 ones are for the server alone.
            let filter = if d.len() >= 20 { u16::from_le_bytes([d[18], d[19]]) } else { 0 };
            if d.len() == 24 && filter == FILTER_ALL_ALT {
                self.relay_reliable(from, COMPONENT_EVENT, d, false);
                if sym == super::combat::EV_GEAR_ACTIVE
                    && let Some(c) = self.combat.as_mut()
                {
                    // Native's server answers with the show event (the
                    // others' guns come on).
                    let outs = c.gear_active();
                    debug!(%from, n = outs.len(), "combat gear active: show sent");
                    self.combat_outs(outs);
                }
            }
            // The level scripts' reaction to the server-only ones (native's
            // doors, the war room's objects, area triggers set level vars).
            if filter == FILTER_ALL
                && let Some(c) = self.combat.as_mut()
            {
                c.client_event(sym, module, u16::from_le_bytes([d[16], d[17]]));
            }
            return;
        }
        if self.social {
            // Walking into / out of the brawler room.
            for o in self.gear.area_event(from, sym, Instant::now()) {
                self.send_gear(from, o);
            }
            // The lobby's toys: the Fury controller's trigger.
            self.props.on_event(from, sym, u16::from_le_bytes([d[16], d[17]]));
            if self.in_xmas(from)
                && let Some(x) = self.xmas_props.as_mut()
            {
                x.fury_event(from, sym);
                if let Some(actor) = msg::social_actor(u16::from_le_bytes([d[16], d[17]])) {
                    x.snowball_event(sym, actor, Instant::now());
                }
            }
            // Like combat (native relays a client's filter-13 events, the
            // level scripts each client runs, byte for byte to the others):
            // the lobby's scripts (punch zone, cease fire) sync through them
            // too. Ours dropped every one in the lobby, so a client's script
            // never told the others, and only the first player behaved.
            let filter = if d.len() >= 20 { u16::from_le_bytes([d[18], d[19]]) } else { 0 };
            debug!(%from, sym = format_args!("{sym:#018x}"), module = format_args!("{module:#018x}"), handle = u16::from_le_bytes([d[16], d[17]]), filter, "lobby client event");
            if d.len() == 24 && filter == FILTER_ALL_ALT {
                self.relay_reliable(from, COMPONENT_EVENT, d, false);
            }
            if sym == EV_STORM_ASK {
                // The christmas snowstorm terminal: the server's script
                // tells every peer, the presser too.
                let handle = u16::from_le_bytes([d[16], d[17]]);
                info!(%from, handle, "christmas lobby: snowstorm terminal pressed");
                let all = component_event(EV_STORM_ALL, module, handle, FILTER_ALL);
                self.relay_reliable(from, COMPONENT_EVENT, &all, true);
            }
            // A client's gear went active (native lobby 2026-12-08): the
            // server shows the gear on 0x47 and 0x46, that frame and the next,
            // as in matches. Ours sent it only in matches.
            if sym == super::combat::EV_GEAR_ACTIVE {
                self.lobby_gear_show();
                self.lobby_gear_show_again = true;
            }
            return;
        }
        // Arena too (native private match, 2026-12-08): a client's filter-13
        // events go to the others byte for byte. A launch tube a player fires
        // (`0x7e0e1c8017a3e6be` on the tube's handle) is one: ours dropped it,
        // so only that player saw the tube move. The celebration arrival
        // (`EV_CLIENT_AT_CELEBRATION`) is the other native relayed; the
        // terminal's buttons are filter 5 and stay the server's.
        let filter = if d.len() >= 20 { u16::from_le_bytes([d[18], d[19]]) } else { 0 };
        if d.len() == 24 && filter == FILTER_ALL_ALT {
            self.relay_reliable(from, COMPONENT_EVENT, d, false);
        }
        if !self.arena.private {
            return;
        }
        // The terminal sends these on its own module; the client's HTTP API
        // may use another, so any module is accepted (and logged).
        if module != MOD_RULES_PANEL {
            debug!(%from, sym = format_args!("{sym:#018x}"), module = format_args!("{module:#018x}"), "client event off the terminal module");
        }
        // Each button names its team (orange's or blue's terminal, or the
        // API on a team's behalf), so a moderator or spectator can use them.
        let side = match sym {
            BTN_READY_BLUE | BTN_RESTART_BLUE | BTN_PAUSE_BLUE => Some(0),
            BTN_READY_ORANGE | BTN_RESTART_ORANGE | BTN_PAUSE => Some(1),
            _ => None,
        };
        let team = match side {
            Some(0) => TEAM_BLUE,
            Some(_) => TEAM_ORANGE,
            None => self.peers.get(&from).map(|p| p.team).unwrap_or(TEAM_SPECTATOR),
        };
        match sym {
            BTN_READY_ORANGE | BTN_READY_BLUE => {
                let Some(i) = side else { return };
                if self.arena.phase != Phase::Waiting || self.arena.ready[i] {
                    return;
                }
                self.arena.ready[i] = true;
                self.forward_press(from, sym);
                self.arena.set_var(if i == 0 { VAR_BLUE_READY } else { VAR_ORANGE_READY }, Val::Lo8(1));
                info!(%from, team, button = format_args!("{sym:#018x}"), "private match: team ready");
                self.check_team_requests();
            }
            BTN_PAUSE | BTN_PAUSE_BLUE => self.toggle_pause(team),
            // Rematch: the whole private match again, in place.
            BTN_REMATCH if self.arena.phase == Phase::Over => {
                info!(%from, "private match: rematch");
                self.arena.private_restart(self.arena.tick, true);
            }
            EV_CLIENT_AT_CELEBRATION => debug!(%from, "client reached the post-match celebration"),
            // Lobby after the match (native 2026-12-08): everyone is sent
            // back, the match waits to return, the podium goes. Before the
            // end, only the presser leaves (`nevt_return_to_lobby`).
            BTN_LOBBY => {
                let ev = component_event(EV_RETURN_TO_LOBBY, MOD_MATCH, self.handles.for_module(MOD_MATCH), FILTER_ALL);
                if self.arena.phase == Phase::Over {
                    info!(%from, "private match: Lobby pressed, everyone returns");
                    self.relay_reliable(from, COMPONENT_EVENT, &ev, true);
                    let f = self.arena.tick;
                    self.arena.at(f, Act::State(ST_MATCH_END[6]));
                    self.arena.at(f, Act::Flag(VAR_POST_MATCH, 0));
                } else {
                    info!(%from, "private match: player returns to the lobby");
                    self.reliable_to(from, COMPONENT_EVENT, &ev);
                }
            }
            BTN_RESTART_ORANGE | BTN_RESTART_BLUE => {
                let Some(i) = side else { return };
                self.arena.restart_req[i] = true;
                self.forward_press(from, sym);
                self.arena.set_var(if i == 0 { VAR_BLUE_RESTART_REQUEST } else { VAR_ORANGE_RESTART_REQUEST }, Val::Lo8(1));
                info!(%from, team, button = format_args!("{sym:#018x}"), "private match: restart requested");
                self.check_team_requests();
            }
            _ => debug!(%from, sym = format_args!("{sym:#018x}"), "unknown terminal button"),
        }
    }

    /// A team's READY or RESTART press, on to every other player (native
    /// private arena, 2026-12-08: the button's own event on the match
    /// module, a frame later, to all but the presser; a repeated RESTART
    /// too). Ours only set the request var, so the other team's terminal
    /// never showed that a restart was asked for.
    fn forward_press(&mut self, from: SocketAddr, sym: u64) {
        let ev = component_event(sym, MOD_MATCH, self.handles.for_module(MOD_MATCH), FILTER_ALL);
        self.relay_reliable(from, COMPONENT_EVENT, &ev, false);
    }

    /// Run a ready or restart once every team with players has asked (an
    /// empty team doesn't hold the other up).
    fn check_team_requests(&mut self) {
        if !self.arena.private {
            return;
        }
        let (b, o) = self.team_counts();
        let all = |req: [bool; 2]| (b > 0 || o > 0) && (b == 0 || req[0]) && (o == 0 || req[1]);
        let f = self.arena.tick;
        if all(self.arena.restart_req) {
            info!("private match: restart");
            self.arena.restart_req = [false; 2];
            self.arena.paused = false;
            self.arena.resume = 0.0;
            self.arena.private_restart(f, false);
        } else if self.arena.phase == Phase::Waiting && all(self.arena.ready) {
            info!("private match: all teams ready, start");
            self.arena.private_start(f);
        }
    }

    fn toggle_pause(&mut self, team: u8) {
        let who = match team {
            TEAM_BLUE => SYM_BLUE,
            TEAM_ORANGE => SYM_ORANGE,
            _ => SYM_NONE,
        };
        let a = &mut self.arena;
        if !a.paused {
            info!(team, "private match: pause");
            a.paused = true;
            a.resume = 0.0;
            a.pause_time = 0.0;
            a.pre_pause_flags = a.flags.clone();
            a.set_var(VAR_PAUSED_BY, Val::Raw(who));
            a.set_var(VAR_PAUSE_STATE, Val::Raw(SYM_PAUSING));
            a.soon.push(Act::Var(VAR_PAUSE_STATE, Val::Raw(SYM_PAUSED)));
            a.soon.push(Act::Var(VAR_RESUME_COUNT, Val::F32(RESUME_SECS)));
            a.soon.push(Act::Flag(VAR_ROUND_BEGUN, 1));
            a.soon.push(Act::Flag(VAR_LAUNCH_GATES, 1));
            a.stats_soon = (frame_hz() / 2) as u32;
            self.send_event(EV_PAUSED, MOD_MATCH);
        } else {
            info!(team, "private match: unpause");
            a.paused = false;
            a.resume = RESUME_SECS;
            a.set_var(VAR_UNPAUSED_BY, Val::Raw(who));
            a.set_var(VAR_PAUSE_STATE, Val::Raw(SYM_UNPAUSED));
            let restore = |flags: &[(u64, u8)], h| flags.iter().find(|(k, _)| *k == h).map(|e| e.1);
            let begun = restore(&a.pre_pause_flags, VAR_ROUND_BEGUN).unwrap_or(1);
            let gates = restore(&a.pre_pause_flags, VAR_LAUNCH_GATES).unwrap_or(1);
            a.set_flag(VAR_ROUND_BEGUN, begun);
            a.soon.push(Act::Flag(VAR_LAUNCH_GATES, gates));
            a.soon.push(Act::Event(EV_REALLY_RESTART, u64::MAX, FILTER_ALL));
            // The round restart clears the clients' scoreboards: fill them
            // again right after, not once the resume count is over.
            a.stats_soon = (frame_hz() / 2) as u32;
            self.send_event(EV_ROUND_RESTART, MOD_MATCH);
        }
    }

    /// Restart: rules, scores and vars back to the baseline, everyone gets
    /// the full var set again.
    fn private_reset(&mut self, keep_rules: bool) {
        let a = &mut self.arena;
        let schedule = std::mem::take(&mut a.schedule);
        let mut fresh = Arena::new(a.min_per_team, true);
        fresh.schedule = schedule;
        fresh.tick = a.tick;
        fresh.countdown = a.countdown;
        // The disc goes free, as at the first start; the restart walk
        // respawns it in the centre (`evt_restart_disc`, spawn 2).
        a.bump_resets();
        fresh.disc_resets = a.disc_resets;
        // The server publishes the disc (at the centre, with the bumped
        // count) until a client has snapped to it and grabs it; otherwise
        // the client keeps its old disc wherever the match ended.
        fresh.server_disc = true;
        let rules = a.rules.clone();
        *a = fresh;
        // The old match may have ended under a cease fire (round or match
        // over). Clients keep a var against an older version of it, so the
        // full set (the baseline's) never lifts it: they could not stun until
        // the next goal's relaunch. Lift it with a tracked value.
        self.arena.set_flag(VAR_HOLD, 0);
        // A rematch from the podium: the post-match flag the same way.
        self.arena.set_flag(VAR_POST_MATCH, 0);
        // The restart reloads the match in every game: the roster (teams,
        // team slots) again.
        self.roster_dirty = true;
        for p in self.peers.values_mut() {
            p.rep_sent = false;
            p.stats = Stats::default();
            p.extra = super::stats::ArenaExtra::default();
        }
        // Everyone's scoreboard to zero now (native, private restart
        // 2026-12-08: each player's `{}` and zeroed team totals at once, and
        // again a frame later). Ours sent none until the next round played,
        // so the old match's stats stayed up.
        self.send_stats();
        self.arena.stats_soon = 1;
        if keep_rules {
            // Rematch: the same rules again (re-derive what each one sets).
            self.arena.rules = rules;
            for i in 0..RULES.len() {
                if self.arena.rules.v[i] != RULES[i].default {
                    self.apply_rule(i);
                }
            }
        }
    }

    /// `SR15NetUserAssignTeamRequest` `[slot u32][team u16]`.
    fn on_assign_team(&mut self, from: SocketAddr, d: &[u8]) {
        if d.len() < 6 {
            return;
        }
        let mut want = u8::try_from(u16_at(d, 4)).unwrap_or(u8::MAX);
        let Some(p) = self.peers.get(&from) else { return };
        let (Some(slot), old) = (p.slot, p.team) else { return };
        // A spectator's switch asks for one team; that one full (blue at 5
        // with orange at 4), they go on the other instead of staying out.
        if matches!(old, TEAM_SPECTATOR | TEAM_MODERATOR) && matches!(want, TEAM_BLUE | TEAM_ORANGE) && !self.team_ok(from, want) {
            let other = if want == TEAM_BLUE { TEAM_ORANGE } else { TEAM_BLUE };
            if self.team_ok(from, other) {
                want = other;
            }
        }
        let ok = match want {
            TEAM_BLUE | TEAM_ORANGE => self.team_ok(from, want),
            TEAM_SPECTATOR | TEAM_MODERATOR => true,
            // The social lobby's combat area: back to no team.
            TEAM_SOCIAL => self.social,
            _ => false,
        };
        let team = if ok && want != old {
            self.move_team(from, slot, old, want);
            info!(%from, slot, old, team = want, "team change");
            want
        } else {
            debug!(%from, slot, old, want, "team change refused");
            old
        };
        let reply = self.assign_team_reply(from, team);
        self.reliable_to(from, ASSIGN_TEAM_RESPONSE, &reply);
        if team != old {
            self.publish_owner_state();
        }
    }

    /// `SR15NetUserAssignTeamResponse`: the team with the player's team slot
    /// (their scoreboard row) above it, `team | team_slot << 3`, then 2.
    /// Native (private arena, 2026-12-08): 09 onto orange's second row, 00
    /// onto an empty blue, 08 onto blue's second row, 01 onto an empty orange.
    fn assign_team_reply(&self, who: SocketAddr, team: u8) -> [u8; 2] {
        let row = self.peers.get(&who).map_or(0, |p| p.team_slot);
        if matches!(team, TEAM_BLUE | TEAM_ORANGE) && row < 32 {
            [team | (row as u8) << 3, 2]
        } else {
            [team, 2]
        }
    }
}

impl Session {
    /// A public match (not the social lobby, not private).
    fn public_match(&self) -> bool {
        !self.social && self.combat.as_ref().map_or(!self.arena.private, |c| !c.is_private())
    }

    /// Whether `who` may be on `team` (blue or orange): it has room, and in a
    /// public match it would not end up with more players than the other
    /// team (counting neither with `who`).
    fn team_ok(&self, who: SocketAddr, team: u8) -> bool {
        let n = |t: u8| self.peers.iter().filter(|(a, q)| **a != who && q.stage == Stage::Joined && q.team == t).count();
        let other = if team == TEAM_BLUE { TEAM_ORANGE } else { TEAM_BLUE };
        n(team) < max_per_team() && (!self.public_match() || n(team) <= n(other))
    }

    /// Players in team slot 5 or past (joined as a team's sixth, or moved
    /// onto a full team) take a free slot under 5 once one opens. The
    /// game's scoreboard has a row for slots 0 to 4 only, and spawns by
    /// slot: left past them, a player was missing from the scoreboard for
    /// the rest of the match even after the team shrank.
    fn compact_team_slots(&mut self) {
        // No two players of a team on one team slot (one spawn point, one
        // scoreboard row). A player who has a slot of their own keeps it:
        // renumbering everyone after a team switch moved the others' rows
        // with no team change for them, and names went missing from the
        // scoreboard. Only a second player on a slot, or one past the fifth,
        // takes the lowest free one.
        for team in [TEAM_BLUE, TEAM_ORANGE] {
            let mut on: Vec<(u16, usize, SocketAddr)> = self
                .peers
                .iter()
                .filter(|(_, p)| p.stage == Stage::Joined && p.team == team)
                .map(|(a, p)| (p.team_slot, p.slot.unwrap_or(usize::MAX), *a))
                .collect();
            on.sort();
            let mut kept: Vec<u16> = Vec::new();
            let mut moving = Vec::new();
            for (ts, _, a) in on {
                if ts < TEAM_SPAWNS && !kept.contains(&ts) {
                    kept.push(ts);
                } else {
                    moving.push((ts, a));
                }
            }
            for (old, a) in moving {
                let free = (0..).find(|s| !kept.contains(s)).unwrap_or(0);
                // Past the fifth with no row free under it: stays put.
                if old >= TEAM_SPAWNS && free >= TEAM_SPAWNS && !kept.contains(&old) {
                    kept.push(old);
                    continue;
                }
                kept.push(free);
                if let Some(p) = self.peers.get_mut(&a) {
                    debug!(addr = %a, team, from = old, to = free, "team slot moved");
                    p.team_slot = free;
                }
            }
        }
    }

    /// `from` (in `slot`) onto `want`, told to everyone.
    fn move_team(&mut self, from: SocketAddr, slot: usize, old: u8, want: u8) {
        let used: Vec<u16> = self.peers.values().filter(|q| q.stage == Stage::Joined && q.team == want).map(|q| q.team_slot).collect();
        let team_slot = (0..).find(|s| !used.contains(s)).unwrap_or(0);
        let Some(p) = self.peers.get_mut(&from) else { return };
        p.team = want;
        p.team_slot = team_slot;
        p.requested_team = Some(want);
        p.team_changed_at = Some(Instant::now());
        let tc = team_changed(slot, want, Some(old));
        self.reliable_to_those_seeing(slot, ENTRANT_TEAM_CHANGED, &tc);
        self.roster_dirty = true;
    }

    /// A player back in the match they left less than `REJOIN_WINDOW` ago
    /// (known by their platform id once their game sends it): their stats
    /// back, and their old team if they came back on the other one and it
    /// has room (and, in a public match, would not outnumber the other).
    fn restore_rejoiner(&mut self, addr: SocketAddr) {
        let Some(x) = self.peers.get(&addr).and_then(|p| p.xpid) else { return };
        let Some(d) = self.departed.remove(&x) else { return };
        if d.at.elapsed() > REJOIN_WINDOW || self.close_at.is_some() {
            return;
        }
        let Some(p) = self.peers.get_mut(&addr) else { return };
        p.stats = d.stats;
        p.extra = d.extra;
        p.cstats = d.cstats;
        let (slot, team) = (p.slot, p.team);
        info!(%addr, away = ?d.at.elapsed(), old_team = d.team, team, "rejoined: stats back");
        if let Some(slot) = slot
            && matches!(team, TEAM_BLUE | TEAM_ORANGE)
            && team != d.team
            && self.team_ok(addr, d.team)
        {
            self.move_team(addr, slot, team, d.team);
            let reply = self.assign_team_reply(addr, d.team);
            self.reliable_to(addr, ASSIGN_TEAM_RESPONSE, &reply);
            self.publish_owner_state();
            info!(%addr, slot, team = d.team, "rejoined: back on their old team");
        }
    }
}

const RESUME_SECS: f32 = 14.5;

/// How long after the launch a disc away from the spawn is taken for a
/// game's stale copy, and how far away (mm).
const STALE_COPY_WINDOW: Duration = Duration::from_millis(1500);
const STALE_COPY_MM: i64 = 3_000;

fn stale_copy(play_began: Option<Instant>, at: (i32, i32, i32), spawn: (i32, i32, i32)) -> bool {
    let d = |a: i32, b: i32| i64::from(a) - i64::from(b);
    let far = d(at.0, spawn.0).pow(2) + d(at.1, spawn.1).pow(2) + d(at.2, spawn.2).pow(2) > STALE_COPY_MM.pow(2);
    far && play_began.is_some_and(|t| t.elapsed() < STALE_COPY_WINDOW)
}

/// Where the server holds the disc for a `VAR_DISC_SPAWN` value. Native: 2 at
/// the centre, 1 (after blue scored) at (0, 4536, 27500) on orange's side;
/// 0 is taken as the mirror on blue's side.
fn disc_spawn_pos(spawn: u8) -> (i32, i32, i32) {
    match spawn {
        1 => (0, 4536, 27_500),
        0 => (0, 4536, -27_500),
        _ => (0, 0, 0),
    }
}

/// An entrant's slot entry in the lobby data (`SNSLobbyEntrantDatav2`), as
/// the others get it (with its value) or the entrant itself (without).
fn entrant_slot_entry(slot: usize, with_value: bool) -> Vec<u8> {
    let mut b = (slot as u64).to_le_bytes().to_vec();
    b.extend_from_slice(&ENTRANT_DATA_SLOT_KEY.to_le_bytes());
    if with_value {
        b.extend_from_slice(&(slot as u16).to_le_bytes());
    }
    b
}

/// The `afk` entry native's server sets for an entrant as it joins.
fn entrant_afk(slot: usize) -> Vec<u8> {
    let mut b = (slot as u64).to_le_bytes().to_vec();
    b.extend_from_slice(&ENTRANT_KEY_AFK.to_le_bytes());
    b.extend_from_slice(&ENTRANT_AFK_VALUE);
    b
}

/// `SNSLobbyEntrantTeamChanged`: `[slot u64][new u16][old u16][u32 0]`.
fn team_changed(slot: usize, team: u8, old: Option<u8>) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[0..8].copy_from_slice(&(slot as u64).to_le_bytes());
    b[8..10].copy_from_slice(&u16::from(team).to_le_bytes());
    b[10..12].copy_from_slice(&old.map_or(u16::MAX, u16::from).to_le_bytes());
    b
}

#[cfg(test)]
mod server_mute_tests {
    use super::*;
    use crate::engine::transport::SessionCrypto;

    pub(super) fn joined_peer(entrant: Uuid) -> Peer {
        let c = SessionCrypto {
            out_flags: 0,
            out_aes: [0; 32],
            out_mac: [0; 32],
            out_rnd: [0; 32],
            out_seq: 0,
            in_flags: 0,
            in_aes: [0; 32],
            in_mac: [0; 32],
            in_rnd: [0; 32],
            in_seq: 0,
        };
        let mut p = Peer::new(Transport::new(&c));
        p.stage = Stage::Joined;
        p.entrant_id = entrant;
        p
    }

    fn arena_with(teams: &[(u8, u8)]) -> (Session, Vec<SocketAddr>) {
        let mut s = Session::new(SessionInfo { lobby: Uuid::nil(), mode: 0, level: msg::LEVEL_ARENA }, 1);
        let mut addrs = Vec::new();
        for (i, (slot, team)) in teams.iter().enumerate() {
            let a: SocketAddr = format!("10.0.1.{}:1", i + 1).parse().unwrap();
            let mut p = joined_peer(Uuid::from_u128(100 + i as u128));
            p.team = *team;
            p.slot = Some(usize::from(*slot));
            p.xpid = Some([1, 100 + i as u64]);
            s.slot_addr[usize::from(*slot)] = Some(a);
            s.peers.insert(a, p);
            addrs.push(a);
        }
        (s, addrs)
    }

    /// Public matches: a joiner keeps the matchmaker's team, even the
    /// bigger one (a party joining one by one); nobody switches onto a team
    /// that would outnumber the other. Private matches let both happen.
    #[test]
    fn public_matches_keep_teams_even() {
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_BLUE), (2, TEAM_ORANGE)]);
        assert!(s.public_match());
        // A blue player who asked for blue joined just now: a party arriving.
        let q = s.peers.get_mut(&a[1]).unwrap();
        q.requested_team = Some(TEAM_BLUE);
        q.joined_at = Some(Instant::now());
        let new: SocketAddr = "10.0.2.1:1".parse().unwrap();
        let mut p = joined_peer(Uuid::from_u128(9));
        p.stage = Stage::AwaitingAccept;
        p.requested_team = Some(TEAM_BLUE);
        s.peers.insert(new, p);
        s.assign_team(new);
        assert_eq!(s.peers[&new].team, TEAM_BLUE, "2v1: the matchmaker's team, with its party");
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_BLUE), (2, TEAM_ORANGE)]);
        // 2v1: orange's player can't switch to blue (3v0).
        let ask = |team: u16| [&2u32.to_le_bytes()[..], &team.to_le_bytes()].concat();
        s.on_assign_team(a[2], &ask(u16::from(TEAM_BLUE)));
        assert_eq!(s.peers[&a[2]].team, TEAM_ORANGE);
        // A blue player may go to orange (1v2).
        s.on_assign_team(a[0], &ask(u16::from(TEAM_ORANGE)));
        assert_eq!(s.peers[&a[0]].team, TEAM_ORANGE);
        // Private: as asked.
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_BLUE), (2, TEAM_ORANGE)]);
        s.arena.private = true;
        s.on_assign_team(a[2], &ask(u16::from(TEAM_BLUE)));
        assert_eq!(s.peers[&a[2]].team, TEAM_BLUE);
        // A spectator asking for a full team goes on the one with room.
        let full: Vec<(u8, u8)> = (0..max_per_team() as u8).map(|i| (i, TEAM_BLUE)).chain([(9, TEAM_ORANGE), (10, TEAM_SPECTATOR)]).collect();
        let (mut s, a) = arena_with(&full);
        let watcher = *a.last().unwrap();
        s.on_assign_team(watcher, &ask(u16::from(TEAM_BLUE)));
        assert_eq!(s.peers[&watcher].team, TEAM_ORANGE, "blue full: orange");
    }

    /// Public arena: a lone joiner who would put their team 2 ahead plays
    /// on the other (the 3v4 that became 5v3); one level with it, or 1
    /// ahead, keeps the team asked for. Private and Combat matches: as asked.
    #[test]
    fn a_lone_joiner_cannot_make_a_public_arena_match_lopsided() {
        let join = |s: &mut Session, n: u128, team: u8| {
            let addr: SocketAddr = format!("10.0.5.{n}:1").parse().unwrap();
            let mut p = joined_peer(Uuid::from_u128(300 + n));
            p.stage = Stage::AwaitingAccept;
            p.requested_team = Some(team);
            s.peers.insert(addr, p);
            s.assign_team(addr);
            s.peers[&addr].team
        };
        let three_four = [(0, TEAM_BLUE), (1, TEAM_BLUE), (2, TEAM_BLUE), (3, TEAM_ORANGE), (4, TEAM_ORANGE), (5, TEAM_ORANGE), (6, TEAM_ORANGE)];
        let (mut s, _) = arena_with(&three_four);
        assert_eq!(join(&mut s, 1, TEAM_ORANGE), TEAM_BLUE, "3v4: not 3v5");
        let (mut s, _) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_BLUE), (2, TEAM_BLUE), (3, TEAM_ORANGE), (4, TEAM_ORANGE), (5, TEAM_ORANGE)]);
        assert_eq!(join(&mut s, 2, TEAM_ORANGE), TEAM_ORANGE, "3v3: 3v4 is fine");
        let (mut s, _) = arena_with(&three_four);
        s.arena.private = true;
        assert_eq!(join(&mut s, 3, TEAM_ORANGE), TEAM_ORANGE, "private: as asked");
    }

    /// A party of three the matchmaker put on orange, joining one by one
    /// into an empty public match, stays together; a joiner past a full
    /// team still goes on the other.
    #[test]
    fn a_party_joining_one_by_one_stays_on_its_team() {
        let (mut s, _) = arena_with(&[]);
        assert!(s.public_match());
        for i in 0..3u16 {
            let addr: SocketAddr = format!("10.0.3.{i}:1").parse().unwrap();
            let mut p = joined_peer(Uuid::from_u128(100 + u128::from(i)));
            p.stage = Stage::AwaitingAccept;
            p.slot = Some(usize::from(i));
            p.requested_team = Some(TEAM_ORANGE);
            s.peers.insert(addr, p);
            s.assign_team(addr);
            let q = s.peers.get_mut(&addr).unwrap();
            q.stage = Stage::Joined;
            q.joined_at = Some(Instant::now());
            assert_eq!(s.peers[&addr].team, TEAM_ORANGE, "party member {i}");
        }
        let full: Vec<(u8, u8)> = (0..max_per_team() as u8).map(|i| (i, TEAM_ORANGE)).collect();
        let (mut s, _) = arena_with(&full);
        let late: SocketAddr = "10.0.4.1:1".parse().unwrap();
        let mut p = joined_peer(Uuid::from_u128(200));
        p.stage = Stage::AwaitingAccept;
        p.requested_team = Some(TEAM_ORANGE);
        s.peers.insert(late, p);
        s.assign_team(late);
        assert_eq!(s.peers[&late].team, TEAM_BLUE, "orange full: on blue");
    }

    /// God voice never goes out as a player's voice: a slot someone is in
    /// gives way to a free one.
    fn voips(s: &Session, at: SocketAddr) -> Vec<(u64, Vec<u8>)> {
        s.peers[&at].t.queued_mailbox.iter().filter(|(ty, _, _)| *ty == VOIP).map(|(_, k, d)| (*k, d.clone())).collect()
    }

    /// God voice goes out from every team player's seat (never a
    /// spectator's), each player hearing it from the others'.
    #[test]
    fn god_voice_speaks_from_every_team_seat() {
        let (mut s, a) = arena_with(&[(0, TEAM_SPECTATOR), (1, TEAM_BLUE), (2, TEAM_ORANGE)]);
        s.god_voice(crate::engine::god::SLOT_FREE, &[0x78, 1]);
        let from = |s: &Session, at| voips(s, at).iter().map(|(_, d)| d[0]).collect::<Vec<_>>();
        assert_eq!(from(&s, a[0]), [1, 2], "the spectator hears both seats");
        assert_eq!(from(&s, a[1]), [2]);
        assert_eq!(from(&s, a[2]), [1]);
        assert_eq!(voips(&s, a[0])[0].0, 0x1734 + 2 * VOICE_SLOT_STRIDE);
    }

    /// While god voice speaks nobody else's voice goes out; after it, theirs
    /// carries on numbered past god voice's, so their game does not skip it.
    #[test]
    fn players_are_held_back_then_carry_on_after_god_voice() {
        let (mut s, a) = arena_with(&[(1, TEAM_BLUE), (2, TEAM_ORANGE)]);
        s.on_mailbox(a[1], VOIP, 0x1734 + 40, &[2, 0, 0, 0, 40, 0, 0x78]);
        assert_eq!(voips(&s, a[0])[0].1[4], 40, "untouched before");
        for i in 0..5 {
            s.god_voice(crate::engine::god::SLOT_FREE, &[0x78, i]);
        }
        let before = voips(&s, a[0]).len();
        s.on_mailbox(a[1], VOIP, 0x1734 + 41, &[2, 0, 0, 0, 41, 0, 0x78]);
        assert_eq!(voips(&s, a[0]).len(), before, "held back while god voice speaks");
        s.god_spoke = Some(Instant::now() - GOD_HOLD);
        s.on_mailbox(a[1], VOIP, 0x1734 + 42, &[2, 0, 0, 0, 42, 0, 0x78]);
        let (key, d) = voips(&s, a[0]).last().cloned().unwrap();
        // 41..45 went out from slot 2 as god voice: theirs goes on at 46.
        assert_eq!(u16::from_le_bytes([d[4], d[5]]), 46);
        assert_eq!(key, 0x1734 + 46 + 3 * VOICE_SLOT_STRIDE);
        s.on_mailbox(a[1], VOIP, 0x1734 + 43, &[2, 0, 0, 0, 43, 0, 0x78]);
        assert_eq!(voips(&s, a[0]).last().unwrap().1[4], 47, "and on from there");
    }

    /// God voice speaks as a spectator the server adds in a free slot: the
    /// players are told of it, get its voice and their own state restated
    /// as its, a joiner can't take its slot, and it leaves when idle.
    #[test]
    fn god_voice_spectator_comes_and_goes() {
        if !GOD_AS_SPECTATOR {
            return;
        }
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_ORANGE)]);
        s.god_voice(crate::engine::god::SLOT_FREE, &[0x78, 1]);
        let g = s.god.as_ref().expect("added");
        assert_eq!(g.slot, MAX_SLOTS - 1);
        assert_eq!(&g.entrant[0x3c..0x42], b"SERVER");
        let owner = String::from_utf8_lossy(&s.owner_state()).to_string();
        assert!(owner.contains(&format!("{{\"team\":{TEAM_SPECTATOR},\"teamslot\":0}}")), "{owner}");
        let told = s.peers[&a[0]].t.queued_reliable.iter().filter(|(ty, _)| *ty == ENTRANT_STATE).count();
        assert_eq!(told, 1, "players are told of the spectator");
        // A player's own state comes back as the spectator's, at their head.
        let mut st = [0u8; 64];
        st[0..2].copy_from_slice(&0u16.to_le_bytes());
        st[10] = 0x5a;
        s.on_mailbox(a[0], PLAYER_STATE, 1, &st);
        s.god_voice(crate::engine::god::SLOT_FREE, &[0x78, 2]);
        let mine: Vec<&Vec<u8>> = s.peers[&a[0]].t.queued_mailbox.iter().filter(|(ty, _, _)| *ty == PLAYER_STATE).map(|(_, _, d)| d).collect();
        assert_eq!(mine.len(), 1);
        assert_eq!(u16::from_le_bytes([mine[0][0], mine[0][1]]) as usize, MAX_SLOTS - 1);
        assert_eq!(mine[0][10], 0x5a);
        let voice = &s.peers[&a[1]].t.queued_mailbox.iter().rfind(|(ty, _, _)| *ty == VOIP).unwrap().2;
        assert_eq!(&voice[0..4], &[(MAX_SLOTS - 1) as u8, 0, 0, 0], "the voice names the spectator (slot, generation)");
        // Idle: it leaves.
        s.god.as_mut().unwrap().heard = Instant::now() - GOD_IDLE;
        s.god_expire();
        assert!(s.god.is_none());
        assert!(s.peers[&a[1]].t.queued_reliable.iter().any(|(ty, _)| *ty == ENTRANT_REMOVED));
    }

    /// A loadout of `n` slots, as a client with that many writes it.
    fn loadout_of(n: usize, item: u64) -> Vec<u8> {
        let mut d = vec![0u8; 0x84 + n * 16];
        d[0x44..0x4c].copy_from_slice(&0x2fc2_8196_587d_528e_u64.to_le_bytes());
        d[0x74..0x78].copy_from_slice(&(n as u32).to_le_bytes());
        for i in 0..n {
            let o = 0x84 + i * 16;
            d[o..o + 8].copy_from_slice(&(1000 + i as u64).to_le_bytes());
            d[o + 8..o + 16].copy_from_slice(&(item + i as u64).to_le_bytes());
        }
        d
    }

    /// A loadout that is not PC's 452 bytes (another slot count, as the
    /// Quest build may send) is kept, shown to the others and saved.
    #[test]
    fn loadouts_of_any_slot_count_are_kept_relayed_and_saved() {
        for n in [18, 20, 22] {
            let (mut s, a) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_ORANGE)]);
            let relayed = |s: &Session| s.peers[&a[1]].t.queued_reliable.iter().filter(|(ty, _)| *ty == LOADOUT_RESPONSE).count();
            let first = loadout_of(n, 50);
            s.on_loadout(a[0], &first);
            assert_eq!(s.peers[&a[0]].loadout.as_deref(), Some(&first[..]), "{n} slots: kept");
            assert_eq!(relayed(&s), 1, "{n} slots: shown to the other player");
            assert!(s.peers[&a[0]].loadout_save_at.is_none(), "the first one is not a change");
            let edited = loadout_of(n, 70);
            s.on_loadout(a[0], &edited);
            assert!(s.peers[&a[0]].loadout_save_at.is_some(), "{n} slots: the edit is saved");
            let Some(Em::GameServerSaveLoadout(m)) = loadout_save("lobby", &s.peers[&a[0]], "test").and_then(|e| e.message) else {
                panic!("{n} slots: no save");
            };
            assert_eq!(m.loadout_instances[0].items.len(), n);
            assert_eq!(m.loadout_instances[0].items[n - 1].equipped_item, 70 + n as u64 - 1);
        }
    }

    /// `SR15NetItemEquippedNotification` from the player in `slot`.
    fn equip(slot: u16, slot_type: u64, item: u64) -> Vec<u8> {
        let mut d = u64::from(slot).to_le_bytes().to_vec();
        for v in [0x2fc2_8196_587d_528e, slot_type, item] {
            d.extend_from_slice(&v.to_le_bytes());
        }
        d
    }

    /// A reliable message from a player.
    fn hear(s: &mut Session, from: SocketAddr, ty: u64, d: &[u8]) {
        s.on_message(from, DecodedMessage { size_bytes: d.len() as u32, type_: ty, mailbox: 0, data: d.to_vec() }, true);
    }

    /// The loadout saves due now: each one's (slot, item) pairs and number.
    fn due_saves(s: &mut Session) -> Vec<(Vec<(u64, u64)>, i32)> {
        for p in s.peers.values_mut() {
            p.loadout_save_at = p.loadout_save_at.map(|t| t - LOADOUT_SAVE_DELAY);
        }
        s.save_loadouts();
        saves_out(s)
    }

    fn saves_out(s: &mut Session) -> Vec<(Vec<(u64, u64)>, i32)> {
        let mut out = Vec::new();
        for e in std::mem::take(&mut s.fleet_out) {
            if let Some(Em::GameServerSaveLoadout(m)) = e.message {
                let items = m.loadout_instances.iter().flat_map(|i| &i.items).map(|i| (i.slot_type, i.equipped_item)).collect();
                out.push((items, m.jersey_number));
            }
        }
        out
    }

    fn sent_to(s: &Session, who: SocketAddr, ty: u64) -> Vec<Vec<u8>> {
        s.peers[&who].t.queued_reliable.iter().filter(|(t, _)| *t == ty).map(|(_, d)| d.to_vec()).collect()
    }

    /// An equip counts with no save request after it (native recording
    /// netrec-info-20261118: 10 equips, no request): it is stored within a
    /// moment, and everyone else sees it as it happens.
    #[test]
    fn an_equip_alone_is_saved_and_shown_to_the_others() {
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_ORANGE)]);
        s.on_loadout(a[0], &loadout_of(20, 50));
        let e = equip(0, 1003, 999);
        hear(&mut s, a[0], ITEM_EQUIPPED, &e);
        assert_eq!(sent_to(&s, a[1], ITEM_EQUIPPED), [e], "the other player sees it");
        assert!(sent_to(&s, a[0], ITEM_EQUIPPED).is_empty(), "not back to its sender");
        let at = s.peers[&a[0]].loadout_save_at.expect("a save is due");
        assert!(at <= Instant::now() + Duration::from_millis(300), "at once");
        assert_eq!(due_saves(&mut s), [(vec![(1003, 999)], -1)]);
        // Someone who joins later is told the new item.
        hear(&mut s, a[1], LOADOUT_REQUEST, &[0; 4]);
        let last = sent_to(&s, a[1], LOADOUT_RESPONSE).pop().unwrap();
        assert!(msg::parse_loadout(&last).unwrap().items.iter().any(|i| (i.slot_type, i.equipped_item) == (1003, 999)));
    }

    /// A steady run of equips is stored as it goes, not only once it stops.
    #[test]
    fn a_run_of_equips_does_not_put_off_the_save() {
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE)]);
        s.on_loadout(a[0], &loadout_of(20, 50));
        hear(&mut s, a[0], ITEM_EQUIPPED, &equip(0, 1003, 900));
        let first = s.peers[&a[0]].loadout_save_at;
        hear(&mut s, a[0], ITEM_EQUIPPED, &equip(0, 1003, 901));
        hear(&mut s, a[0], ITEM_EQUIPPED, &equip(0, 1004, 902));
        assert_eq!(s.peers[&a[0]].loadout_save_at, first);
        assert_eq!(due_saves(&mut s), [(vec![(1003, 901), (1004, 902)], -1)], "the latest item of each slot");
    }

    /// The player's game takes a change into its own profile, which its next
    /// match starts from, only on SaveLoadoutSuccess: without one it goes
    /// back to the cosmetics it signed in with.
    #[test]
    fn a_saved_change_is_confirmed_to_the_players_game() {
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_ORANGE)]);
        s.on_loadout(a[0], &loadout_of(20, 50));
        hear(&mut s, a[0], ITEM_EQUIPPED, &equip(0, 1003, 999));
        hear(&mut s, a[0], SAVE_LOADOUT_REQUEST, &[0; 4]);
        assert_eq!(due_saves(&mut s).len(), 1);
        let mut want = loadout_of(20, 50);
        msg::equip_in_loadout(&mut want, 1003, 999);
        assert_eq!(sent_to(&s, a[0], msg::SAVE_LOADOUT_SUCCESS), [want], "the whole loadout, as its game wrote it");
        assert!(sent_to(&s, a[1], msg::SAVE_LOADOUT_SUCCESS).is_empty());
    }

    /// A game that comes in with an old loadout only stores what its player
    /// changes: its other, older items must not replace newer stored ones.
    #[test]
    fn a_save_holds_only_what_the_player_changed() {
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_ORANGE)]);
        s.on_loadout(a[0], &loadout_of(20, 50));
        let number = |n: u32| [&0u64.to_le_bytes()[..], &n.to_le_bytes()[..]].concat();
        hear(&mut s, a[0], LOADOUT_NUMBER, &number(7));
        assert!(due_saves(&mut s).is_empty(), "nothing changed yet");
        hear(&mut s, a[0], LOADOUT_NUMBER, &number(8));
        assert_eq!(due_saves(&mut s), [(vec![], 8)], "a new number stores no items");
        let mut edited = loadout_of(20, 50);
        msg::equip_in_loadout(&mut edited, 1005, 777);
        s.on_loadout(a[0], &edited);
        assert_eq!(due_saves(&mut s), [(vec![(1005, 777)], 8)], "a changed response stores what differs");
        s.drop_peer(a[0], None);
        assert_eq!(saves_out(&mut s), [(vec![(1005, 777)], 8)], "and so does leaving");
        s.drop_peer(a[1], None);
        assert!(saves_out(&mut s).is_empty(), "nothing for a player who changed nothing");
    }

    /// An equip before the game's first loadout is kept and stored, and
    /// confirmed once the loadout is there.
    #[test]
    fn an_equip_before_the_first_loadout_is_kept() {
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE)]);
        hear(&mut s, a[0], ITEM_EQUIPPED, &equip(0, 1003, 999));
        assert_eq!(due_saves(&mut s), [(vec![(1003, 999)], -1)]);
        assert!(sent_to(&s, a[0], msg::SAVE_LOADOUT_SUCCESS).is_empty(), "nothing to confirm it with yet");
        let mut l = loadout_of(20, 50);
        msg::equip_in_loadout(&mut l, 1003, 999);
        s.on_loadout(a[0], &l);
        assert_eq!(due_saves(&mut s).len(), 1);
        assert_eq!(sent_to(&s, a[0], msg::SAVE_LOADOUT_SUCCESS), [l]);
    }

    /// A save request with no equip before it: the game is asked what it
    /// wears, and what differs is stored.
    #[test]
    fn a_save_request_without_an_equip_asks_for_the_loadout() {
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE)]);
        s.on_loadout(a[0], &loadout_of(20, 50));
        hear(&mut s, a[0], SAVE_LOADOUT_REQUEST, &[0; 4]);
        assert_eq!(sent_to(&s, a[0], LOADOUT_REQUEST), [vec![0; 4]]);
        let mut l = loadout_of(20, 50);
        msg::equip_in_loadout(&mut l, 1019, 5);
        s.on_loadout(a[0], &l);
        assert_eq!(due_saves(&mut s), [(vec![(1019, 5)], -1)]);
        // The same for the next change, and none while an equip is being saved.
        hear(&mut s, a[0], SAVE_LOADOUT_REQUEST, &[0; 4]);
        assert_eq!(sent_to(&s, a[0], LOADOUT_REQUEST).len(), 2);
        hear(&mut s, a[0], ITEM_EQUIPPED, &equip(0, 1003, 999));
        hear(&mut s, a[0], SAVE_LOADOUT_REQUEST, &[0; 4]);
        assert_eq!(sent_to(&s, a[0], LOADOUT_REQUEST).len(), 2);
    }

    /// Nobody changes another player's cosmetics by naming their slot.
    #[test]
    fn an_equip_naming_someone_else_is_dropped() {
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_ORANGE)]);
        s.on_loadout(a[0], &loadout_of(20, 50));
        hear(&mut s, a[0], ITEM_EQUIPPED, &equip(1, 1003, 999));
        assert!(sent_to(&s, a[1], ITEM_EQUIPPED).is_empty());
        assert!(due_saves(&mut s).is_empty());
    }

    /// An edited loadout is saved shortly after, again 20 s and 40 s after
    /// the last edit (over the client's own equip logs), then no more; a new
    /// edit starts that over. The event drive wakes for each re-save.
    #[test]
    fn edited_loadouts_are_saved_again_at_20_and_40_seconds() {
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_ORANGE)]);
        let saves = |s: &mut Session| {
            s.save_loadouts();
            std::mem::take(&mut s.fleet_out).into_iter().filter(|e| matches!(e.message, Some(Em::GameServerSaveLoadout(_)))).count()
        };
        s.on_loadout(a[0], &loadout_of(20, 50));
        s.on_loadout(a[0], &loadout_of(20, 70));
        assert_eq!(saves(&mut s), 0, "not before the save delay");
        let back = |s: &mut Session, by: Duration| {
            let p = s.peers.get_mut(&a[0]).unwrap();
            p.loadout_save_at = p.loadout_save_at.map(|t| t - by);
            p.loadout_edited_at = p.loadout_edited_at.map(|t| t - by);
        };
        back(&mut s, LOADOUT_SAVE_DELAY);
        assert_eq!(saves(&mut s), 1, "the edit");
        assert_eq!(saves(&mut s), 0);
        let now = Instant::now();
        let due = s.peers[&a[0]].next_resave_at().expect("a re-save is due");
        assert!(due > now + Duration::from_secs(17) && due <= now + Duration::from_secs(20));
        assert!(s.next_deadline(now).is_some_and(|d| d <= due), "the event drive wakes for it");
        back(&mut s, Duration::from_secs(20));
        assert_eq!(saves(&mut s), 1, "20 s");
        assert_eq!(saves(&mut s), 0);
        back(&mut s, Duration::from_secs(20));
        assert_eq!(saves(&mut s), 1, "40 s");
        back(&mut s, Duration::from_secs(60));
        assert_eq!(saves(&mut s), 0, "no more after 40 s");
        assert_eq!(s.peers[&a[0]].next_resave_at(), None);
        // A new edit starts the schedule over.
        s.on_loadout(a[0], &loadout_of(20, 90));
        assert_eq!(s.peers[&a[0]].loadout_resaves_left, LOADOUT_RESAVES.len());
        // The other player, who changed nothing, is never saved.
        assert_eq!(s.peers[&a[1]].next_resave_at(), None);
    }

    /// A game asking for its gear tables before VeilNet showed EchoCombat
    /// waits for it (then gets EchoCombat's), or gets the stock ones at the
    /// deadline: never stock first and EchoCombat's after.
    #[test]
    fn gear_tables_wait_for_veilnet() {
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_ORANGE)]);
        let sent = |s: &Session, who: SocketAddr| s.peers[&who].t.queued_reliable.iter().filter(|(ty, _)| *ty == BALANCE_UPDATE).count();
        s.balance_wait.insert(a[0], Instant::now() + BALANCE_WAIT);
        assert!(s.mark_echocombat(a[0]));
        assert!(s.balance_wait.is_empty(), "answered");
        assert!(!s.stock_balance.contains(&a[0]), "not stock");
        assert!(sent(&s, a[0]) <= 1, "one table, not two");
        // No hello: stock at the deadline.
        s.balance_wait.insert(a[1], Instant::now() - Duration::from_millis(1));
        s.service();
        assert!(s.balance_wait.is_empty(), "the deadline answered it");
    }

    /// THREAT SCANNER's pings reach the user's teammates only.
    #[test]
    fn threat_scanner_pings_go_to_teammates() {
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_BLUE), (2, TEAM_ORANGE)]);
        let ping = |s: &Session, who: SocketAddr| s.peers[&who].t.queued_reliable.iter().any(|(ty, _)| *ty == SENSOR_PING);
        s.relay_team(a[0], SENSOR_PING, &[1; 16]);
        assert!(ping(&s, a[1]), "teammate");
        assert!(!ping(&s, a[0]), "not back to its user");
        assert!(!ping(&s, a[2]), "not the other team");
    }

    /// A player who drops and comes back to the same match gets their stats
    /// and their old team back.
    #[test]
    fn a_rejoiner_gets_their_team_and_stats_back() {
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_ORANGE), (2, TEAM_ORANGE)]);
        s.peers.get_mut(&a[1]).unwrap().stats.add(Stat::Goals, 2);
        let id = s.peers[&a[1]].xpid;
        s.drop_peer(a[1], None);
        // Back (1v1), on blue this time.
        let back: SocketAddr = "10.0.3.1:1".parse().unwrap();
        let mut p = joined_peer(Uuid::from_u128(77));
        p.team = TEAM_BLUE;
        p.slot = Some(5);
        p.xpid = id;
        s.slot_addr[5] = Some(back);
        s.peers.insert(back, p);
        s.restore_rejoiner(back);
        assert_eq!(s.peers[&back].stats.get(Stat::Goals), 2);
        assert_eq!(s.peers[&back].team, TEAM_ORANGE);
        // Only once.
        assert!(s.departed.is_empty());
        // Someone else with no history: nothing changes.
        let other: SocketAddr = "10.0.3.2:1".parse().unwrap();
        let mut p = joined_peer(Uuid::from_u128(78));
        p.team = TEAM_BLUE;
        p.slot = Some(6);
        p.xpid = Some([1, 999]);
        s.peers.insert(other, p);
        s.restore_rejoiner(other);
        assert_eq!(s.peers[&other].team, TEAM_BLUE);
        assert_eq!(s.peers[&other].stats.get(Stat::Goals), 0);
    }

    /// Public overtime, as native ran it (netrec-20261209_042429_16536): the
    /// round counter stays 0 through OT 2 while the overtime round var counts
    /// 1, 2; the launch gates stay open at time up; and the first time the
    /// draw call comes a frame after pre_sudden_death_enter.
    #[test]
    fn public_overtime_matches_native() {
        let mut a = Arena::new(1, false);
        a.blue = 2;
        a.red = 2;
        a.start_sudden_death(1000);
        assert_eq!(a.round_counter(), 0, "OT 1");
        assert_eq!(a.ot_rounds, 1);
        let at = |a: &Arena, f: u64| a.schedule.iter().filter(|(t, _)| *t == f).map(|(_, x)| format!("{x:?}")).collect::<Vec<_>>();
        assert!(!at(&a, 1000).iter().any(|x| x.contains(&format!("{VAR_LAUNCH_GATES}"))), "gates shut at time up");
        assert!(at(&a, 1001).iter().any(|x| x.contains(&format!("{}", ST_PRE_SUDDEN_DEATH[0]))));
        assert!(at(&a, 1002).iter().any(|x| x.contains(&format!("{}", ST_PRE_SUDDEN_DEATH[1]))));
        assert!(at(&a, 1002).iter().any(|x| x.contains(&format!("{EV_SD_CALLED}"))));
        assert!(at(&a, 1003).iter().any(|x| x.contains(&format!("{}", ST_SD_NEW_ROUND[0]))));
        // The walk's transition_to_launch enter and update a frame apart.
        let walk = |st: u64| a.schedule.iter().find(|(_, x)| matches!(x, Act::State(s) if *s == st)).map(|(t, _)| *t).expect("walk state");
        assert_eq!(walk(ST_GOAL[7]), walk(ST_GOAL[6]) + 1);
        a.start_sudden_death(5000);
        assert_eq!(a.round_counter(), 0, "OT 2");
        assert_eq!(a.ot_rounds, 2);
        a.end_round(12000, false);
        assert_eq!(a.round_counter(), 0);
    }

    /// A finished public match is locked for the backend at once (so the
    /// matchmaker sends nobody more) but told Ended only once everyone has
    /// gone: on Ended the backend disconnects whoever is still in the match
    /// 2 s later (party members, who leave after their leader). Late
    /// joiners can't keep pushing the end back: at most `LATE_JOIN_GRACE`
    /// past the first end.
    #[test]
    fn a_finished_match_ends_for_the_backend_once_everyone_left() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: 0, level: msg::LEVEL_SOCIAL };
        let mut s = Session::new(info, 1);
        let code = |s: &Session, c: pb::lobby_session_event_message::Code| s.fleet_out.iter().filter(|e| matches!(&e.message, Some(Em::LobbySessionEvent(ev)) if ev.code == c as i32)).count();
        let (a, b): (SocketAddr, SocketAddr) = ("10.0.0.1:6794".parse().unwrap(), "10.0.0.2:6794".parse().unwrap());
        s.peers.insert(a, joined_peer(Uuid::new_v4()));
        s.peers.insert(b, joined_peer(Uuid::new_v4()));
        s.public_match_over();
        assert_eq!(code(&s, pb::lobby_session_event_message::Code::Locked), 1);
        assert_eq!(code(&s, pb::lobby_session_event_message::Code::Ended), 0, "players still in it");
        s.drop_peer(a, None);
        assert_eq!(code(&s, pb::lobby_session_event_message::Code::Ended), 0, "the party member is still leaving");
        s.drop_peer(b, None);
        assert_eq!(code(&s, pb::lobby_session_event_message::Code::Ended), 1);
        assert!(s.backend_told_ended());
        s.fleet_out.clear();
        let cap = s.close_cap.expect("cap");
        // As if the first end were now and its cap a second off.
        s.close_at = Some(Instant::now());
        s.close_cap = Some(Instant::now() + Duration::from_secs(1));
        s.return_ev = Some(vec![7; 4]);
        let addr: SocketAddr = "10.0.0.9:6794".parse().unwrap();
        let mut p = joined_peer(Uuid::new_v4());
        p.stage = Stage::Handshake;
        s.peers.insert(addr, p);
        let mut req = vec![0u8; 41];
        req[37..41].copy_from_slice(&2u32.to_le_bytes());
        s.on_join_request(addr, &req);
        assert!(s.close_at.is_some_and(|t| t <= Instant::now() + Duration::from_secs(2)), "not past the cap");
        assert!(cap > Instant::now() + LATE_JOIN_GRACE);
    }

    /// A spectator's game sent back to the lobby rejoined the finished match
    /// within a second, again and again (VM 2026-12-18): it is sent back
    /// again without moving the close, and spectators left over no longer
    /// hold the match open the way players get to.
    #[test]
    fn a_game_sent_back_from_a_finished_match_does_not_hold_it_open() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: 0, level: msg::LEVEL_SOCIAL };
        let mut s = Session::new(info, 1);
        let watcher: SocketAddr = "10.0.0.5:23614".parse().unwrap();
        let mut w = joined_peer(Uuid::new_v4());
        w.team = TEAM_SPECTATOR;
        s.peers.insert(watcher, w);
        s.public_match_over();
        s.return_ev = Some(vec![7; 4]);
        let due = s.close_at.expect("closing");
        assert_eq!(s.close_due(due), Some(due), "a spectator alone does not get the players' wait");
        s.drop_peer(watcher, None);
        assert!(s.closing() && s.peers.is_empty() && s.backend_told_ended());
        let back: SocketAddr = "10.0.0.5:23999".parse().unwrap();
        let mut p = joined_peer(Uuid::new_v4());
        p.stage = Stage::Handshake;
        s.peers.insert(back, p);
        let mut req = vec![0u8; 41];
        req[37..41].copy_from_slice(&2u32.to_le_bytes());
        let close = s.close_at;
        s.on_join_request(back, &req);
        assert_ne!(s.peers[&back].stage, Stage::Handshake, "let in (refused, it showed Server is locked)");
        assert_eq!(s.close_at, close, "the close not moved");
        // Someone new still gets in and is sent back.
        let fresh: SocketAddr = "10.0.0.6:6794".parse().unwrap();
        let mut p = joined_peer(Uuid::new_v4());
        p.stage = Stage::Handshake;
        s.peers.insert(fresh, p);
        s.on_join_request(fresh, &req);
        assert_ne!(s.peers[&fresh].stage, Stage::Handshake, "on its way in");
    }

    /// Someone the matchmaker sends after a public match ended is let in,
    /// sent back to the lobby once loaded, and the session waits for them.
    #[test]
    fn a_late_joiner_is_sent_back_to_the_lobby() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: 0, level: msg::LEVEL_SOCIAL };
        let mut s = Session::new(info, 1);
        s.public_match_over();
        s.return_ev = Some(vec![7; 4]);
        let addr: SocketAddr = "10.0.0.9:6794".parse().unwrap();
        let mut p = joined_peer(Uuid::new_v4());
        p.stage = Stage::Handshake;
        s.peers.insert(addr, p);
        let mut req = vec![0u8; 41];
        req[37..41].copy_from_slice(&2u32.to_le_bytes());
        s.on_join_request(addr, &req);
        assert_eq!(s.peers[&addr].stage, Stage::AwaitingAccept, "let in");
        assert!(s.close_at.is_some_and(|t| t > Instant::now() + Duration::from_secs(15)), "waits for them");
        s.send_join_sequence(addr);
        assert!(s.peers[&addr].t.queued_reliable.iter().any(|(ty, d)| *ty == COMPONENT_EVENT && d == &vec![7u8; 4]));
    }

    /// A finished public match ends its session a little after everyone is
    /// sent back to the lobby.
    #[test]
    fn a_finished_public_match_ends_its_session() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: 0, level: msg::LEVEL_SOCIAL };
        let mut s = Session::new(info, 1);
        assert!(!s.finished());
        s.public_match_over();
        assert!(!s.finished(), "the grace first");
        s.close_at = Some(Instant::now() - Duration::from_millis(1));
        assert!(s.finished());
    }

    /// Players sent back to the lobby but still connected at the end of the
    /// grace are not disconnected: they get `LEAVE_WAIT` to leave on their
    /// own, and the server wakes for that, not at once over and over.
    #[test]
    fn players_still_leaving_are_not_disconnected_at_the_grace() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: 0, level: msg::LEVEL_ARENA };
        let mut s = Session::new(info, 1);
        let addr: SocketAddr = "10.0.0.5:6794".parse().unwrap();
        s.peers.insert(addr, server_mute_tests::joined_peer(Uuid::from_u128(5)));
        s.return_ev = Some(vec![7; 4]);
        let ended = Instant::now() - Duration::from_millis(1);
        s.close_at = Some(ended);
        assert!(!s.finished(), "still leaving: not kicked");
        let now = Instant::now();
        assert_eq!(s.close_due(now), Some(ended + LEAVE_WAIT));
        assert!(s.next_deadline(now).is_some_and(|t| t > now), "no busy wake");
        // Past the wait: the session ends on whoever is left.
        s.close_at = Some(Instant::now() - LEAVE_WAIT - Duration::from_millis(1));
        assert!(s.finished());
        // Gone: due at the grace as before.
        s.peers.clear();
        s.close_at = Some(ended);
        assert!(s.finished());
        // No lobby event was sent (nothing to leave for): no wait.
        s.peers.insert(addr, server_mute_tests::joined_peer(Uuid::from_u128(5)));
        s.return_ev = None;
        assert!(s.finished());
    }

    /// Only spectators in a match: it ends 30 s on when nobody has played
    /// yet (unless a player joins a team in time), at once when every player
    /// has left. The social lobby never ends this way.
    #[test]
    fn spectator_only_matches_end() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let spectator = |n: u128| {
            let mut p = joined_peer(Uuid::from_u128(n));
            p.team = TEAM_SPECTATOR;
            p
        };
        let player = |n: u128| {
            let mut p = joined_peer(Uuid::from_u128(n));
            p.team = TEAM_BLUE;
            p
        };
        let (a, b): (SocketAddr, SocketAddr) = ("10.0.0.1:1".parse().unwrap(), "10.0.0.2:1".parse().unwrap());
        let arena = || Session::new(SessionInfo { lobby: Uuid::nil(), mode: 0, level: msg::LEVEL_ARENA }, 1);

        // Spectators first, nobody plays: ends after 30 s.
        let mut s = arena();
        s.peers.insert(a, spectator(1));
        s.watch_spectators(at(0));
        s.watch_spectators(at(29));
        assert!(s.close_at.is_none());
        s.watch_spectators(at(30));
        assert!(s.close_at.is_some());

        // A player joins a team in time: it goes on.
        let mut s = arena();
        s.peers.insert(a, spectator(1));
        s.watch_spectators(at(0));
        s.peers.insert(b, player(2));
        s.watch_spectators(at(20));
        s.watch_spectators(at(60));
        assert!(s.close_at.is_none());
        // ... then every player leaves: it ends at once.
        s.peers.remove(&b);
        s.watch_spectators(at(61));
        assert_eq!(s.close_at, Some(at(61) + PUBLIC_END_GRACE));
        // The spectators (and anyone joining now) get the return to lobby.
        assert!(s.return_ev.as_deref().is_some_and(|e| e[..8] == msg::EV_RETURN_TO_LOBBY.to_le_bytes()));

        // The social lobby is never closed for it.
        let mut s = Session::new(SessionInfo { lobby: Uuid::nil(), mode: 0, level: msg::LEVEL_SOCIAL }, 1);
        s.peers.insert(a, spectator(1));
        s.watch_spectators(at(0));
        s.watch_spectators(at(100));
        assert!(s.close_at.is_none());
    }

    /// A server-muted peer's voice reaches nobody; others still hear each
    /// other, and lifting the mute lets it through again.
    #[test]
    fn a_muted_peers_voice_is_not_relayed() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: 0, level: msg::LEVEL_SOCIAL };
        let mut s = Session::new(info, 1);
        let (a, b): (SocketAddr, SocketAddr) = ("10.0.0.1:1".parse().unwrap(), "10.0.0.2:1".parse().unwrap());
        let (ea, eb) = (Uuid::from_u128(1), Uuid::from_u128(2));
        s.peers.insert(a, joined_peer(ea));
        s.peers.insert(b, joined_peer(eb));
        let heard = |s: &Session, at: SocketAddr| s.peers[&at].t.queued_mailbox.iter().filter(|m| m.0 == VOIP).count();

        assert_eq!(s.set_muted(&[ea], true), 1);
        assert_eq!(s.set_muted(&[ea], true), 0, "muting twice changes nothing");
        s.on_mailbox(a, VOIP, 0, &[1, 2, 3]);
        assert_eq!(heard(&s, b), 0, "muted voice dropped");
        s.on_mailbox(b, VOIP, 0, &[1, 2, 3]);
        assert_eq!(heard(&s, a), 1, "the muted player still hears others");

        assert_eq!(s.set_muted(&[ea], false), 1);
        s.on_mailbox(a, VOIP, 0, &[1, 2, 3]);
        assert_eq!(heard(&s, b), 1, "lifted mute relays again");
    }

    /// A server-wide mute by player id (the VM app's right click): their
    /// voice reaches no one, in any session; unmuting lets it through again.
    #[test]
    fn a_server_wide_mute_drops_that_players_voice() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: 0, level: msg::LEVEL_SOCIAL };
        let mut s = Session::new(info, 1);
        let (a, b): (SocketAddr, SocketAddr) = ("10.0.0.1:1".parse().unwrap(), "10.0.0.2:1".parse().unwrap());
        s.peers.insert(a, joined_peer(Uuid::from_u128(11)));
        s.peers.insert(b, joined_peer(Uuid::from_u128(12)));
        // Platform 4 is OVR_ORG; an account no other test uses.
        s.peers.get_mut(&a).unwrap().xpid = Some([4, 987_654_321_001]);
        let heard = |s: &Session, at: SocketAddr| s.peers[&at].t.queued_mailbox.iter().filter(|m| m.0 == VOIP).count();

        assert_eq!(set_server_mute("OVR_ORG-987654321001", true), Some(true));
        assert_eq!(set_server_mute("not an id", true), None);
        s.on_mailbox(a, VOIP, 0, &[1, 2, 3]);
        assert_eq!(heard(&s, b), 0, "muted voice dropped");
        assert_eq!(s.status()["players"].as_array().unwrap().iter().filter(|p| p["muted"] == true).count(), 1);
        s.on_mailbox(b, VOIP, 0, &[1, 2, 3]);
        assert_eq!(heard(&s, a), 1, "the muted player still hears others");

        assert_eq!(set_server_mute("OVR_ORG-987654321001", false), Some(true));
        s.on_mailbox(a, VOIP, 0, &[1, 2, 3]);
        assert_eq!(heard(&s, b), 1, "unmuted voice relays again");
    }

    /// Team-only voice: on (a private match's default) teammates hear each
    /// other and the other team does not, through every round; once the
    /// match is over everyone hears everyone. Off, voice reaches all.
    #[test]
    fn team_only_voice_lasts_until_the_match_is_over() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: MODE_ARENA_PRIVATE, level: LEVEL_ARENA };
        let mut s = Session::new(info, 1);
        let (a, b, c): (SocketAddr, SocketAddr, SocketAddr) = ("10.0.0.1:1".parse().unwrap(), "10.0.0.2:1".parse().unwrap(), "10.0.0.3:1".parse().unwrap());
        for (addr, n, team) in [(a, 1, TEAM_BLUE), (b, 2, TEAM_BLUE), (c, 3, TEAM_ORANGE)] {
            let mut p = joined_peer(Uuid::from_u128(n));
            p.team = team;
            s.peers.insert(addr, p);
        }
        let heard = |s: &Session, at: SocketAddr| s.peers[&at].t.queued_mailbox.iter().filter(|m| m.0 == VOIP).count();
        s.arena.rules.set(rules::ROW_TEAM_VOICE, 1);
        // Before the match everyone hears everyone.
        s.on_mailbox(a, VOIP, 0, &[1, 2, 3]);
        assert_eq!((heard(&s, b), heard(&s, c)), (1, 1), "before the match: everyone");
        s.arena.phase = Phase::Playing;
        assert!(s.team_only_voice());
        s.on_mailbox(a, VOIP, 0, &[1, 2, 3]);
        assert_eq!((heard(&s, b), heard(&s, c)), (2, 1), "teammate only");
        // A spectator hears both teams (their game's F6/F7 picks one).
        let w: SocketAddr = "10.0.0.4:1".parse().unwrap();
        let mut p = joined_peer(Uuid::from_u128(4));
        p.team = TEAM_SPECTATOR;
        s.peers.insert(w, p);
        s.on_mailbox(a, VOIP, 0, &[1, 2, 3]);
        s.on_mailbox(c, VOIP, 0, &[1, 2, 3]);
        assert_eq!(heard(&s, w), 2, "spectator: blue and orange");
        assert_eq!((heard(&s, b), heard(&s, c)), (3, 1), "players: still team-only");
        s.peers.remove(&w);
        for q in s.peers.values_mut() {
            q.t.queued_mailbox.retain(|m| m.0 != VOIP);
        }
        s.on_mailbox(a, VOIP, 0, &[1, 2, 3]);
        s.on_mailbox(a, VOIP, 0, &[1, 2, 3]);
        assert_eq!((heard(&s, b), heard(&s, c)), (2, 0));
        s.peers.get_mut(&c).unwrap().t.queued_mailbox.push((VOIP, 0, vec![]));

        s.arena.phase = Phase::Goal; // between rounds of a best of 3
        s.on_mailbox(a, VOIP, 0, &[1, 2, 3]);
        assert_eq!((heard(&s, b), heard(&s, c)), (3, 1), "still team-only between rounds");

        s.arena.end_match(1000);
        s.on_mailbox(a, VOIP, 0, &[1, 2, 3]);
        assert_eq!((heard(&s, b), heard(&s, c)), (4, 2), "match over: everyone");

        // A player on the heard-by-all list reaches the other team too.
        s.arena.phase = Phase::Playing;
        s.peers.get_mut(&a).unwrap().xpid = Some([4, 30583]);
        set_heard_by_all("OVR_ORG-30583", true);
        s.on_mailbox(a, VOIP, 0, &[1, 2, 3]);
        assert_eq!((heard(&s, b), heard(&s, c)), (5, 3), "heard by all");
        set_heard_by_all("OVR_ORG-30583", false);
        s.on_mailbox(a, VOIP, 0, &[1, 2, 3]);
        assert_eq!((heard(&s, b), heard(&s, c)), (6, 3), "back to team-only");

        s.arena.rules.set(rules::ROW_TEAM_VOICE, 0);
        s.on_mailbox(c, VOIP, 0, &[1, 2, 3]);
        assert_eq!((heard(&s, a), heard(&s, b)), (1, 7), "rule off: everyone");
    }

    /// However team slots got there, no two of a team's players end on one
    /// spawn point, and all are on one of the five.
    #[test]
    fn team_slots_are_unique_and_in_order() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: MODE_ARENA_PRIVATE, level: LEVEL_ARENA };
        let mut s = Session::new(info, 1);
        for (n, team, ts) in [(1u16, TEAM_ORANGE, 0u16), (2, TEAM_ORANGE, 0), (3, TEAM_ORANGE, 4), (4, TEAM_BLUE, 2), (5, TEAM_BLUE, 2)] {
            let mut p = joined_peer(Uuid::from_u128(n.into()));
            p.team = team;
            p.team_slot = ts;
            p.slot = Some(n.into());
            s.peers.insert(format!("10.0.0.{n}:1").parse().unwrap(), p);
        }
        s.compact_team_slots();
        for team in [TEAM_BLUE, TEAM_ORANGE] {
            let mut ts: Vec<u16> = s.peers.values().filter(|p| p.team == team).map(|p| p.team_slot).collect();
            ts.sort();
            ts.dedup();
            assert_eq!(ts.len(), s.peers.values().filter(|p| p.team == team).count(), "team {team}");
            assert!(ts.iter().all(|&t| t < TEAM_SPAWNS), "team {team}");
        }
    }

    /// A player switching teams leaves the others' team slots (their
    /// scoreboard rows) as they were; the switcher takes a free one.
    #[test]
    fn a_team_switch_moves_only_the_switcher() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: MODE_ARENA_PRIVATE, level: LEVEL_ARENA };
        let mut s = Session::new(info, 1);
        for (n, team, ts) in [(1u16, TEAM_BLUE, 0u16), (2, TEAM_BLUE, 1), (3, TEAM_BLUE, 2), (4, TEAM_ORANGE, 0)] {
            let mut p = joined_peer(Uuid::from_u128(n.into()));
            p.team = team;
            p.team_slot = ts;
            p.slot = Some(n.into());
            s.peers.insert(format!("10.0.0.{n}:1").parse().unwrap(), p);
        }
        let addr = |i: u8| format!("10.0.0.{i}:1").parse::<SocketAddr>().unwrap();
        s.move_team(addr(1), 1, TEAM_BLUE, TEAM_ORANGE);
        s.compact_team_slots();
        let p = |i: u8| (s.peers[&addr(i)].team, s.peers[&addr(i)].team_slot);
        assert_eq!(p(1), (TEAM_ORANGE, 1));
        assert_eq!((p(2), p(3), p(4)), ((TEAM_BLUE, 1), (TEAM_BLUE, 2), (TEAM_ORANGE, 0)));
    }

    /// A restart after a round ended under the cease fire lifts it, so
    /// players can stun again from the first round (it used to last until
    /// the next goal's relaunch).
    #[test]
    fn a_restart_lifts_the_cease_fire() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: MODE_ARENA_PRIVATE, level: LEVEL_ARENA };
        let mut s = Session::new(info, 1);
        let a: SocketAddr = "10.0.0.1:1".parse().unwrap();
        s.peers.insert(a, joined_peer(Uuid::from_u128(1)));
        s.arena.set_flag(VAR_HOLD, 1);
        assert!(s.cease_fire_for(a));
        s.roster_dirty = false;
        s.private_reset(true);
        assert_eq!(s.arena.flag(VAR_HOLD), Some(0));
        assert!(s.roster_dirty, "the roster goes out again after a restart");
        assert!(!s.cease_fire_for(a));
    }

    /// Just after the launch a disc far from the spawn is a stale copy; near
    /// it, or later, a player's disc counts.
    #[test]
    fn a_stale_disc_copy_just_after_the_launch_is_ignored() {
        let now = Some(Instant::now());
        assert!(stale_copy(now, (0, 0, 10_000), (0, 0, 0)));
        assert!(!stale_copy(now, (500, 300, 800), (0, 0, 0)));
        assert!(!stale_copy(Some(Instant::now() - Duration::from_secs(3)), (0, 0, 10_000), (0, 0, 0)));
        assert!(!stale_copy(None, (0, 0, 10_000), (0, 0, 0)));
    }

    /// Private matches start with team-only voice on, and the screen's
    /// TEAM ONLY VOICE switch (row 4.2) turns it off at once, before the
    /// match has started.
    #[test]
    fn private_team_voice_starts_on_and_switches_off_live() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: MODE_ARENA_PRIVATE, level: LEVEL_ARENA };
        let mut s = Session::new(info, 1);
        assert!(s.arena.private && s.arena.phase == Phase::Waiting);
        assert!(!s.team_only_voice(), "open to everyone before the match");
        s.arena.phase = Phase::Countdown;
        assert!(s.team_only_voice(), "on once Start was pressed");
        let a: SocketAddr = "10.0.0.1:1".parse().unwrap();
        s.peers.insert(a, joined_peer(Uuid::from_u128(1)));
        let mut press = vec![0u8; 24];
        press[4] = 1;
        press[16..20].copy_from_slice(&4u32.to_le_bytes());
        press[20..24].copy_from_slice(&2u32.to_le_bytes());
        s.on_rules_press(a, &press, true);
        assert!(!s.team_only_voice(), "switched off before the start");
    }

    /// A private match's rules changed after a team readied: both teams
    /// ready again (ready on the old rules no longer counts).
    #[test]
    fn a_rule_change_unreadies_both_teams() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: MODE_ARENA_PRIVATE, level: LEVEL_ARENA };
        let mut s = Session::new(info, 1);
        let a: SocketAddr = "10.0.0.1:1".parse().unwrap();
        s.peers.insert(a, joined_peer(Uuid::from_u128(1)));
        s.arena.ready = [true, false];
        s.arena.set_var(VAR_BLUE_READY, Val::Lo8(1));
        let mut press = vec![0u8; 24];
        press[4] = 1;
        // Round minutes, page 0 row 0.
        s.on_rules_press(a, &press, false);
        assert_eq!(s.arena.ready, [false; 2]);
        assert!(s.arena.vars.contains(&(VAR_BLUE_READY, Val::Lo8(0))));
        assert!(s.arena.vars.contains(&(VAR_ORANGE_READY, Val::Lo8(0))));
        // Once playing, a rule change leaves the (spent) flags alone.
        s.arena.ready = [true, true];
        s.arena.phase = Phase::Playing;
        s.on_rules_press(a, &press, true);
        assert_eq!(s.arena.ready, [true, true]);
    }

    /// A private restart zeroes everyone's scoreboard at once (native: each
    /// player's `{}` and zero team totals), and pre-match keeps sending them.
    #[test]
    fn a_private_restart_zeroes_the_scoreboard() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: MODE_ARENA_PRIVATE, level: LEVEL_ARENA };
        let mut s = Session::new(info, 1);
        let a: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let mut p = joined_peer(Uuid::from_u128(1));
        p.slot = Some(0);
        p.stats.v[0] = 4;
        s.peers.insert(a, p);
        s.private_reset(false);
        let q = &s.peers[&a].t.queued_reliable;
        let stat: Vec<&Vec<u8>> = q.iter().filter(|m| m.0 == STAT_UPDATE).map(|m| &m.1).collect();
        assert_eq!(stat.len(), 1, "sent at once");
        assert_eq!(&stat[0][4..], b"{}\0");
        assert_eq!(q.iter().filter(|m| m.0 == TEAM_STAT_UPDATE).count(), 2);
        assert_eq!(s.arena.stats_soon, 1, "and again a frame later");
    }

    /// Public matches leave voice open unless the host turned
    /// `team_only_voice_public` on.
    #[test]
    fn public_voice_is_open_by_default() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: 0, level: LEVEL_ARENA };
        let s = Session::new(info, 1);
        assert!(!s.arena.private);
        assert!(!s.team_only_voice());
    }

    /// A mute can arrive before the entrant's peer exists; it applies once
    /// that entrant joins.
    /// Lobby: a client's filter-13 event (its level scripts) reaches the
    /// other players byte for byte, not the sender; filter 5 stays here.
    #[test]
    fn lobby_relays_filter_13_client_events_to_the_others() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: 0, level: msg::LEVEL_SOCIAL };
        let mut s = Session::new(info, 1);
        let (a, b): (SocketAddr, SocketAddr) = ("10.0.0.1:1".parse().unwrap(), "10.0.0.2:1".parse().unwrap());
        s.peers.insert(a, joined_peer(Uuid::from_u128(1)));
        s.peers.insert(b, joined_peer(Uuid::from_u128(2)));
        let events = |s: &Session, at: SocketAddr| s.peers[&at].t.queued_reliable.iter().filter(|m| m.0 == COMPONENT_EVENT).map(|m| m.1.clone()).collect::<Vec<_>>();
        let ev13 = hex_bytes("7a5aa1f228cc059cc4b6bab2ee99ea6a6c000d0000000000");
        let ev5 = hex_bytes("c06471ffde095d63c4b6bab2ee99ea6a6c00050000000000");
        s.on_client_event(a, &ev13);
        s.on_client_event(a, &ev5);
        assert_eq!(events(&s, b), vec![ev13.clone()], "filter 13 relayed as is, filter 5 not");
        assert!(events(&s, a).is_empty(), "not back to the sender");
    }

    /// VeilNet from another port than the player's game (a router's remap):
    /// still that player's, unless two players share the IP.
    #[test]
    fn veilnet_from_another_port_is_the_players() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: 0, level: msg::LEVEL_SOCIAL };
        let mut s = Session::new(info, 1);
        let game: SocketAddr = "81.20.181.109:1024".parse().unwrap();
        let veil: SocketAddr = "81.20.181.109:6794".parse().unwrap();
        s.peers.insert(game, joined_peer(Uuid::from_u128(1)));
        assert_eq!(s.veil_peer(game), Some(game));
        assert_eq!(s.veil_peer(veil), Some(game));
        assert_eq!(s.veil_peer("10.9.9.9:6794".parse().unwrap()), None, "a stranger");
        s.peers.insert("81.20.181.109:2000".parse().unwrap(), joined_peer(Uuid::from_u128(2)));
        assert_eq!(s.veil_peer(veil), None, "two players behind one IP: can't tell");
        assert_eq!(s.veil_peer(game), Some(game));
    }

    /// The christmas lobby's snowstorm terminal: the press (server-only)
    /// comes back to everyone, the presser too, as the "all" event on the
    /// same object.
    #[test]
    fn christmas_snowstorm_press_reaches_everyone() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: 0, level: msg::LEVEL_SOCIAL };
        let mut s = Session::new(info, 1);
        let (a, b): (SocketAddr, SocketAddr) = ("10.0.0.1:1".parse().unwrap(), "10.0.0.2:1".parse().unwrap());
        s.peers.insert(a, joined_peer(Uuid::from_u128(1)));
        s.peers.insert(b, joined_peer(Uuid::from_u128(2)));
        let events = |s: &Session, at: SocketAddr| s.peers[&at].t.queued_reliable.iter().filter(|m| m.0 == COMPONENT_EVENT).map(|m| m.1.clone()).collect::<Vec<_>>();
        let press = component_event(EV_STORM_ASK, 0x1234, 0xf8, FILTER_ALL);
        s.on_client_event(a, &press);
        let all = component_event(EV_STORM_ALL, 0x1234, 0xf8, FILTER_ALL).to_vec();
        assert_eq!(events(&s, a), vec![all.clone()]);
        assert_eq!(events(&s, b), vec![all]);
    }

    /// Stock and christmas players share a lobby: the set that differs and
    /// the christmas scripts stay on their own side, the rest goes to both.
    #[test]
    fn christmas_and_stock_players_share_a_lobby() {
        use super::super::props::{FURY_SET, Props};
        let info = SessionInfo { lobby: Uuid::nil(), mode: 0, level: msg::LEVEL_SOCIAL };
        let mut s = Session::new(info, 1);
        s.xmas_props = Some(Props::christmas());
        let a: Vec<SocketAddr> = (1..=4).map(|i| format!("10.0.2.{i}:1").parse().unwrap()).collect();
        for (i, at) in a.iter().enumerate() {
            let mut p = joined_peer(Uuid::from_u128(i as u128 + 1));
            p.slot = Some(i);
            p.joined_at = Some(Instant::now() - Duration::from_secs(600));
            s.slot_addr[i] = Some(*at);
            s.peers.insert(*at, p);
        }
        let say = |s: &mut Session, at: SocketAddr, id: u32| {
            let m = DecodedMessage { size_bytes: 16, type_: VEILNET, mailbox: 0, data: super::super::veilnet::packet(super::super::veilnet::LOBBY_IN, id).to_vec() };
            s.on_message(at, m, true);
        };
        // 0 and 1 christmas, 2 stock, 3 says nothing.
        say(&mut s, a[0], 1);
        say(&mut s, a[1], 1);
        say(&mut s, a[2], 0);
        assert!(s.veil_inbox.is_empty() && !s.veil_over_game(a[0]), "not an EchoCombat packet");
        let took = |s: &mut Session, at: SocketAddr| {
            let p = s.peers.get_mut(&at).unwrap();
            std::mem::take(&mut p.t.queued_mailbox).into_iter().filter(|m| m.0 == PHYSICS).map(|m| m.2).collect::<Vec<_>>()
        };
        let count = |bodies: &[Vec<u8>], set: u32| {
            bodies.iter().filter(|b| b[4..8] == set.to_le_bytes()).map(|b| u32::from_le_bytes(b[16..20].try_into().unwrap()) / 80).collect::<Vec<_>>()
        };
        s.frame = 0;
        s.xmas_props.as_mut().unwrap().lend(s.props.shared_disc());
        // One whose game has not said which lobby it loads, and is not in
        // the level yet, gets the shared sets only.
        s.peers.get_mut(&a[3]).unwrap().joined_at = Some(Instant::now());
        s.send_props(0, 0);
        assert!(count(&took(&mut s, a[3]), FURY_SET).is_empty());
        s.peers.get_mut(&a[3]).unwrap().joined_at = Some(Instant::now() - Duration::from_secs(600));
        a[..3].iter().for_each(|a| drop(took(&mut s, *a)));
        s.send_props(0, 0);
        for (i, want) in [28, 28, 18, 18].into_iter().enumerate() {
            let got = took(&mut s, a[i]);
            assert_eq!(count(&got, FURY_SET), vec![want], "player {i}'s own set, once");
            assert_eq!(count(&got, super::super::props::QC_SET).len(), 1, "player {i}: the shared set");
        }
        // A held object of the set that differs, and a shared one.
        for (set, want) in [(FURY_SET, [0, 1, 0, 0]), (super::super::props::QC_SET, [0, 1, 1, 1])] {
            let mut d = vec![0u8; 64];
            d[4..8].copy_from_slice(&set.to_le_bytes());
            s.relay_mailbox(a[0], PHYSICS, 5, &d);
            for i in 0..4 {
                let p = s.peers.get_mut(&a[i]).unwrap();
                let n = std::mem::take(&mut p.t.queued_mailbox).iter().filter(|m| m.0 == PHYSICS).count();
                assert_eq!(n, want[i], "set {set:08x} to player {i}");
            }
        }
        // The same entry of that set, held on one side: free on the other.
        let grab = |s: &mut Session, i: usize, set: u32| {
            let seq = s.touch_seq.get(&(i, u64::from(set))).copied().unwrap_or(0) + 1;
            let mut r = [0u8; 0x30];
            r[0..4].copy_from_slice(&set.to_le_bytes());
            r[4..6].copy_from_slice(&seq.to_le_bytes());
            r[8..12].copy_from_slice(&(i as u32).to_le_bytes());
            r[0x0c..0x10].copy_from_slice(&(i as u32).to_le_bytes());
            r[0x10..0x14].copy_from_slice(&u32::MAX.to_le_bytes());
            r[0x14..0x18].copy_from_slice(&12u32.to_le_bytes());
            r[0x28] = 1;
            let before = s.peers[&a[i]].t.queued_reliable.len();
            s.on_touch(a[i], &r);
            s.peers[&a[i]].t.queued_reliable[before..].iter().any(|m| m.0 == TOUCH_GRANTED)
        };
        assert!(grab(&mut s, 0, FURY_SET), "christmas entry, free");
        assert!(!grab(&mut s, 1, FURY_SET), "in the other christmas player's hand");
        assert!(grab(&mut s, 2, FURY_SET), "stock's entry of that number is another object");
        assert!(!grab(&mut s, 3, FURY_SET), "in the other stock player's hand");
        assert!(grab(&mut s, 0, super::super::props::QC_SET), "the shared set");
        assert!(!grab(&mut s, 2, super::super::props::QC_SET), "is one for both");
        // The disc in that set is one for both.
        let grab_disc = |s: &mut Session, i: usize| {
            let seq = s.touch_seq.get(&(i, u64::from(FURY_SET))).copied().unwrap_or(0) + 1;
            let mut r = [0u8; 0x30];
            r[0..4].copy_from_slice(&FURY_SET.to_le_bytes());
            r[4..6].copy_from_slice(&seq.to_le_bytes());
            r[8..12].copy_from_slice(&(i as u32).to_le_bytes());
            r[0x0c..0x10].copy_from_slice(&(i as u32).to_le_bytes());
            r[0x10..0x14].copy_from_slice(&u32::MAX.to_le_bytes());
            r[0x28] = 1;
            let before = s.peers[&a[i]].t.queued_reliable.len();
            s.on_touch(a[i], &r);
            s.peers[&a[i]].t.queued_reliable[before..].iter().any(|m| m.0 == TOUCH_GRANTED)
        };
        // A state of `entries`, each (entry, generation), as a game sends it.
        let state = |entries: &[(u8, u8)]| {
            use super::super::props::{Record, message_of};
            let mut head = [0u8; 16];
            head[4..8].copy_from_slice(&FURY_SET.to_le_bytes());
            let recs: Vec<Record> = entries
                .iter()
                .map(|&(e, g)| {
                    let mut r = [0u8; std::mem::size_of::<Record>()];
                    r[0] = g;
                    r[1] = (e & 31) << 3;
                    r[2] = e >> 5;
                    r
                })
                .collect();
            message_of(&head, &recs)
        };
        let send = |s: &mut Session, i: usize, d: Vec<u8>| {
            a.iter().for_each(|a| drop(took(s, *a)));
            s.on_mailbox(a[i], PHYSICS, 5, &d);
            a.iter().map(|a| count(&took(s, *a), FURY_SET)).collect::<Vec<_>>()
        };
        let none: Vec<u32> = Vec::new();
        assert!(grab_disc(&mut s, 0), "a christmas player takes the disc");
        assert!(!grab_disc(&mut s, 2), "out of a stock player's reach");
        // Its state goes to both lobbies, the snowball beside it only to the
        // christmas one; a stock player's of the same disc nowhere.
        assert_eq!(send(&mut s, 0, state(&[(0, 1), (12, 1)])), [none.clone(), vec![2], vec![1], vec![1]]);
        assert_eq!(send(&mut s, 2, state(&[(0, 0)])), vec![none.clone(); 4]);
        assert_eq!(send(&mut s, 1, state(&[(12, 0)])), vec![none.clone(); 4], "nor another christmas player's of that snowball");
        // Taken back by the server, the old holder's late states stop there;
        // the next holder's go through.
        s.xmas_props.as_mut().unwrap().expire(Instant::now() + Duration::from_secs(5));
        s.props_taken_back();
        assert_eq!(send(&mut s, 0, state(&[(12, 1)])), vec![none.clone(); 4]);
        assert!(grab(&mut s, 1, FURY_SET));
        assert_eq!(send(&mut s, 0, state(&[(12, 1)])), vec![none.clone(); 4]);
        assert_eq!(send(&mut s, 1, state(&[(12, 3)])), [vec![1], none.clone(), none.clone(), none.clone()]);
        // That snowball breaks: its holder's game tells the server, and
        // every christmas player is told, one who joins later too.
        let ball = super::super::xmas::SNOWBALLS.iter().find(|b| b.0 == 12).unwrap();
        let event = component_event(super::super::xmas::EV_SNOWBALL_DESTROYED[1], 0x6aea_99ee_b2ba_b6c4, msg::social_handle(ball.1).unwrap(), 5);
        s.on_client_event(a[1], &event);
        s.props_taken_back();
        assert_eq!(send(&mut s, 1, state(&[(12, 3)])), vec![none.clone(); 4], "the server's again");
        for late in [0, 1] {
            for (i, at) in a.iter().enumerate() {
                let p = s.peers.get_mut(at).unwrap();
                p.t.queued_mailbox.clear();
                // The last one's first full set of vars, then the next update.
                (p.rep_ready, p.rep_sent) = (true, i != 0 || late == 1);
                p.rep_waiting.clear();
            }
            s.replicate();
            let told = |s: &Session, i: usize| s.peers[&a[i]].t.queued_mailbox.iter().filter(|m| m.0 == REPLICATED_VARS).any(|m| var_raw(&m.2, ball.2) == Some(1));
            assert!(told(&s, 1) && (late == 0 || told(&s, 0)));
            assert!(!told(&s, 2) && !told(&s, 3), "not in the stock lobby");
        }
        // The shared objects are in the christmas lobby only once everyone is.
        let room = |s: &mut Session, stock: &[usize]| {
            for (i, at) in a.iter().enumerate() {
                s.peers.get_mut(at).unwrap().xmas = !stock.contains(&i);
            }
            s.set_props_room();
            s.props.in_christmas_room()
        };
        assert!(!room(&mut s, &[2, 3]) && !room(&mut s, &[3]));
        assert!(room(&mut s, &[]));
        // One still loading, whose lobby is not known yet, changes nothing.
        s.peers.get_mut(&a[3]).unwrap().joined_at = Some(Instant::now());
        assert!(room(&mut s, &[3]));
        s.peers.get_mut(&a[3]).unwrap().joined_at = Some(Instant::now() - Duration::from_secs(600));
        assert!(!room(&mut s, &[2, 3]), "stock players keep the stock surfaces");
        // The scripts' events: the christmas players only.
        s.xmas_props.as_mut().unwrap().step(Instant::now() + Duration::from_secs(60)); // the train's whistle
        s.lobby_goal();
        let events = |s: &Session, at: SocketAddr| s.peers[&at].t.queued_reliable.iter().filter(|m| m.0 == COMPONENT_EVENT).count();
        assert!(events(&s, a[0]) > 0 && events(&s, a[1]) > 0);
        assert_eq!((events(&s, a[2]), events(&s, a[3])), (0, 0));
        // It loaded the stock lobby after all (its map failed to mount).
        say(&mut s, a[1], 0);
        assert!(!s.in_xmas(a[1]));
        // A server without the season keeps everyone in the stock lobby.
        s.xmas_props = None;
        assert!(!s.in_xmas(a[0]));
        a.iter().for_each(|a| drop(took(&mut s, *a)));
        s.props = Props::new();
        s.send_props(0, 0);
        assert_eq!(count(&took(&mut s, a[0]), FURY_SET), vec![18]);
    }

    /// Two games touch one object at once: the first has it, and the second,
    /// which had not heard, is declined (native) instead of taking it back.
    /// Its owner's states reach the others under the server's generation;
    /// nobody else's do, nor do they stop the server sending its own.
    #[test]
    fn an_object_two_games_touch_stays_with_the_first() {
        use super::super::props::{self, QC_SET};
        let info = SessionInfo { lobby: Uuid::nil(), mode: 0, level: msg::LEVEL_SOCIAL };
        let mut s = Session::new(info, 1);
        let a: Vec<SocketAddr> = (0..3).map(|i| format!("10.0.0.{}:1", i + 1).parse().unwrap()).collect();
        for (i, at) in a.iter().enumerate() {
            let mut p = joined_peer(Uuid::from_u128(i as u128 + 1));
            p.slot = Some(i);
            p.generation = Some(0);
            p.equipment = Some(vec![1; 56]);
            s.peers.insert(*at, p);
            s.slot_addr[i] = Some(*at);
        }
        let ask = |s: &mut Session, i: usize, believed: u32| {
            let seq = s.touch_seq.get(&(i, u64::from(QC_SET))).copied().unwrap_or(0) + 1;
            let mut r = [0u8; 0x30];
            r[0..4].copy_from_slice(&QC_SET.to_le_bytes());
            r[4..6].copy_from_slice(&seq.to_le_bytes());
            r[8..12].copy_from_slice(&(i as u32).to_le_bytes());
            r[0x0c..0x10].copy_from_slice(&(i as u32).to_le_bytes());
            r[0x10..0x14].copy_from_slice(&believed.to_le_bytes());
            r[0x14..0x18].copy_from_slice(&3u32.to_le_bytes());
            s.on_touch(a[i], &r);
            s.peers[&a[i]].t.queued_reliable.last().unwrap().0 == TOUCH_GRANTED
        };
        let mut head = [0u8; 16];
        head[4..8].copy_from_slice(&QC_SET.to_le_bytes());
        let state = |g: u8| {
            let mut r: props::Record = [0; std::mem::size_of::<props::Record>()];
            (r[0], r[1]) = (g, 3 << 3);
            props::message_of(&head, &[r])
        };
        let heard = |s: &mut Session, i: usize, d: &[u8]| {
            s.on_mailbox(a[i], PHYSICS, 5, d);
            let to = s.peers.get_mut(&a[2]).unwrap();
            std::mem::take(&mut to.t.queued_mailbox).iter().filter(|m| m.0 == PHYSICS).map(|m| props::generation_of(&props::records(&m.2)[0])).collect::<Vec<_>>()
        };
        let sent = |s: &mut Session| s.props.broadcast(0, 0, true).iter().filter(|b| b.1[4..8] == QC_SET.to_le_bytes()).flat_map(|b| props::records(&b.1)).any(|r| props::entry_of(&r) == 3);
        assert!(heard(&mut s, 0, &state(0)).is_empty(), "not granted yet");
        assert!(sent(&mut s), "still the server's");
        assert!(ask(&mut s, 0, u32::MAX));
        assert!(!sent(&mut s));
        assert!(!ask(&mut s, 1, u32::MAX), "too late");
        assert_eq!(heard(&mut s, 0, &state(1)), [1]);
        assert!(heard(&mut s, 1, &state(1)).is_empty());
        // The owner throws it: its game says so a round trip later.
        assert!(ask(&mut s, 0, 0));
        assert_eq!(heard(&mut s, 0, &state(1)), [2], "the server's own count");
        // Caught by one who knew whose it was.
        assert!(ask(&mut s, 1, 0));
        assert!(heard(&mut s, 0, &state(2)).is_empty());
        // A wrong idea of the owner, long after: granted.
        s.touch.values_mut().for_each(|t| t.changed = Instant::now().checked_sub(TOUCH_SETTLE * 2));
        assert!(ask(&mut s, 0, u32::MAX));
    }

    /// The lobby's objects are stamped as the arena's disc: from the
    /// session's start and in 32 bits, on a machine up for days too.
    #[test]
    fn lobby_objects_carry_the_discs_stamp() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: 0, level: msg::LEVEL_SOCIAL };
        let mut s = Session::new(info, 1);
        let up = 40 * 24 * 3600 * 1_000_000u64;
        let first = u64::from(s.prop_stamp(up));
        assert!((DISC_STAMP_LEAD_US..DISC_STAMP_LEAD_US + 5_000_000).contains(&first), "{first}");
        assert_eq!(u64::from(s.prop_stamp(up + 25_000)), first + 25_000, "by the frames' own time");
    }

    /// Native's lobby entrant data (netrec-lobby-native-20261118, slot-4
    /// joiner; netrec-native-srv-1201): the newcomer gets its own header, its
    /// empty slot entry and each earlier entrant's slot entry and data; a
    /// client's own data goes to everyone, the sender too, under its slot,
    /// without the client's 2-byte trailer.
    #[test]
    fn lobby_entrant_data_matches_native() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: 0, level: msg::LEVEL_SOCIAL };
        let mut s = Session::new(info, 1);
        let (a, b): (SocketAddr, SocketAddr) = ("10.0.0.1:1".parse().unwrap(), "10.0.0.2:1".parse().unwrap());
        let mut pa = joined_peer(Uuid::from_u128(1));
        pa.slot = Some(0);
        s.peers.insert(a, pa);
        let data = |s: &Session, at: SocketAddr| s.peers[&at].t.queued_reliable.iter().filter(|m| m.0 == ENTRANT_DATA).map(|m| m.1.clone()).collect::<Vec<_>>();
        s.on_entrant_data(a, &hex_bytes("0000000000000000e1e491a8b1d0e8c87d061f480cf31c191528a176ce52e9700000"));
        let echo = hex_bytes("0000000000000000e1e491a8b1d0e8c87d061f480cf31c191528a176ce52e970");
        assert_eq!(data(&s, a), vec![echo.clone()], "the sender hears its own, trailer dropped");
        let mut pb = joined_peer(Uuid::from_u128(2));
        pb.slot = Some(4);
        s.peers.insert(b, pb);
        s.send_entrant_data_on_join(b);
        let got = data(&s, b);
        assert_eq!(ENTRANT_DATA, 0x8f05_b673_5e91_6658);
        assert_eq!(got[0].len(), 80);
        assert_eq!(&got[0][..16], &hex_bytes("0400000000000000cc24f15e6e1a0fb1")[..]);
        assert_eq!(got[1], hex_bytes("0400000000000000c332fe567a1e19a0"));
        assert_eq!(got[2], hex_bytes("0400000000000000e1e491a8b1d0e8c87d061f480cf31c191528a176ce52e970"), "native's own afk");
        assert_eq!(got[3], hex_bytes("0000000000000000c332fe567a1e19a00000"));
        assert_eq!(got[4], echo);
        let to_a = data(&s, a);
        assert_eq!(to_a[to_a.len() - 2], hex_bytes("0400000000000000c332fe567a1e19a00400"));
    }

    /// Native: a newcomer hears nothing of the others' bodies or gear until
    /// its own first equipment update; then their equipment, `spawned`.
    #[test]
    fn late_joiner_gets_bodies_only_after_its_spawn() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: 0, level: msg::LEVEL_SOCIAL };
        let mut s = Session::new(info, 1);
        let (a, b): (SocketAddr, SocketAddr) = ("10.0.0.1:1".parse().unwrap(), "10.0.0.2:1".parse().unwrap());
        let mut pa = joined_peer(Uuid::from_u128(1));
        pa.slot = Some(0);
        pa.equipment = Some(vec![1; 56]);
        let mut pb = joined_peer(Uuid::from_u128(2));
        pb.slot = Some(1);
        pb.joined_at = Some(Instant::now());
        s.peers.insert(a, pa);
        s.peers.insert(b, pb);
        s.relay_mailbox(a, PLAYER_STATE, 5, &[0; 64]);
        s.relay_mailbox(a, PHYSICS, 5, &[0; 64]);
        assert!(s.peers[&b].t.queued_mailbox.is_empty(), "no bodies before the spawn");
        s.on_equipment(a, &[2; 56]);
        assert!(!s.peers[&b].t.queued_reliable.iter().any(|m| m.0 == EQUIPMENT), "no gear before the spawn");
        s.on_equipment(b, &[3; 56]);
        let rel = &s.peers[&b].t.queued_reliable;
        assert!(rel.iter().any(|m| m.0 == EQUIPMENT && m.1 == vec![2; 56]), "the others' gear at the spawn");
        assert!(rel.iter().any(|m| m.0 == ENTRANT_DATA && m.1 == hex_bytes("01000000000000008e527a499e9fc42f")));
        assert!(rel.iter().any(|m| m.0 == ENTRANT_DATA && m.1 == hex_bytes("01000000000000007d061f480cf31c19c4bedaed35d9f32d")));
        s.relay_mailbox(a, PLAYER_STATE, 5, &[0; 64]);
        assert_eq!(s.peers[&b].t.queued_mailbox.len(), 1);
        // Every later update (each spawn, each round) gets the others' gear
        // again, as native; `spawned` only the first time.
        s.peers.get_mut(&b).unwrap().t.queued_reliable.clear();
        s.on_equipment(b, &[4; 56]);
        let rel = &s.peers[&b].t.queued_reliable;
        assert!(rel.iter().any(|m| m.0 == EQUIPMENT && m.1 == vec![2; 56]), "the others' gear again");
        assert!(!rel.iter().any(|m| m.0 == ENTRANT_DATA));
    }

    /// EchoCombat's map buttons: the lobby shows the new level and "not in
    /// game" at once, the server reloads on it `MAP_LEAVE` later and is in
    /// game again; the players stay, their spawn and replication start over.
    #[test]
    fn a_rejection_of_a_joined_player_kicks_them() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: MODE_COMBAT_PRIVATE, level: super::super::combat::LEVEL_DYSON };
        let mut s = Session::new(info, 1);
        let a: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let eid = Uuid::from_u128(7);
        s.peers.insert(a, joined_peer(eid));
        s.on_accept(&[eid.to_string()], true, 0);
        assert!(s.peers.contains_key(&a), "an accept changes nothing");
        s.on_accept(&[eid.to_string()], false, pb::lobby_entrants_reject_message::Code::Disconnected as i32);
        assert!(s.peers.contains_key(&a), "the backend losing its own link to the player is not a kick");
        s.on_accept(&[eid.to_string()], false, pb::lobby_entrants_reject_message::Code::Kicked as i32);
        assert!(!s.peers.contains_key(&a), "kicked");
        let kicked = s.fleet_out.iter().any(|e| {
            matches!(&e.message, Some(Em::LobbyEntrantRemoved(r)) if r.code == pb::lobby_entrant_removed_message::Code::Kicked as i32)
        });
        assert!(kicked, "the backend is told");
    }

    #[test]
    fn status_lists_the_match_and_its_players() {
        let mut s = Session::new(SessionInfo { lobby: Uuid::from_u128(9), mode: crate::sns::symbol("echo_arena"), level: msg::LEVEL_ARENA }, 1);
        let mut p = joined_peer(Uuid::from_u128(7));
        p.slot = Some(0);
        p.team = TEAM_ORANGE;
        let mut header = vec![0u8; 96];
        header[60..65].copy_from_slice(b"Kitty");
        p.entrant_header = Some(header);
        s.peers.insert("10.0.0.1:1".parse().unwrap(), p);
        s.arena.blue = 2;
        s.arena.red = 3;
        let v = s.status();
        assert_eq!(v["lobby"], Uuid::from_u128(9).to_string());
        assert_eq!(v["mode"], "Arena (public)");
        assert_eq!(v["map"], "Arena");
        assert_eq!((v["score"]["blue"].as_u64(), v["score"]["orange"].as_u64()), (Some(2), Some(3)));
        assert_eq!(v["players"][0]["name"], "Kitty");
        assert_eq!(v["players"][0]["team"], "orange");
    }

    /// A sixth player left in team slot 5 moves into the first slot that
    /// frees up, so the scoreboard lists them again.
    #[test]
    fn a_sixth_player_moves_up_when_a_slot_frees() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: crate::sns::symbol("echo_arena_private"), level: msg::LEVEL_ARENA };
        let mut s = Session::new(info, 1);
        for (i, ts) in [(1u128, 0u16), (2, 2), (3, 5), (4, 6)] {
            let mut p = joined_peer(Uuid::from_u128(i));
            p.team = TEAM_BLUE;
            p.team_slot = ts;
            s.peers.insert(format!("10.0.0.{i}:1").parse().unwrap(), p);
        }
        s.compact_team_slots();
        let slot = |i: u8| s.peers[&format!("10.0.0.{i}:1").parse::<SocketAddr>().unwrap()].team_slot;
        assert_eq!((slot(1), slot(2), slot(3), slot(4)), (0, 2, 1, 3));
    }

    /// Players past a team's five spawn points share them (the game has
    /// no spawn for team slot 5 and up), still on their own team.
    #[test]
    fn players_past_the_fifth_share_the_teams_spawn_points() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: crate::sns::symbol("echo_arena_private"), level: msg::LEVEL_ARENA };
        let mut s = Session::new(info, 1);
        let mut p = joined_peer(Uuid::from_u128(1));
        p.slot = Some(0);
        p.team = TEAM_ORANGE;
        p.team_slot = 6;
        s.peers.insert("10.0.0.1:1".parse().unwrap(), p);
        let st = s.owner_state();
        let v: serde_json::Value = serde_json::from_slice(&st[1..st.len() - 1]).unwrap();
        assert_eq!(v["user"][0]["team"], TEAM_ORANGE);
        assert_eq!(v["user"][0]["teamslot"], 1);
    }

    /// The entries of a `SBroadcasterReliableBatchEvent`.
    fn batch_entries(d: &[u8]) -> Vec<(u64, Vec<u8>)> {
        let (mut out, mut i) = (Vec::new(), 1);
        while i + 12 <= d.len() {
            let ty = u64::from_le_bytes(d[i..i + 8].try_into().unwrap());
            let len = u32::from_le_bytes(d[i + 8..i + 12].try_into().unwrap()) as usize;
            out.push((ty, d[i + 12..i + 12 + len].to_vec()));
            i += 12 + len;
        }
        out
    }

    /// An arena match of `teams` (slot, team), everyone's game in the match
    /// and with an entrant state, gear and a loadout of its own.
    fn arena_in_match(teams: &[(u8, u8)]) -> (Session, Vec<SocketAddr>) {
        let (mut s, addrs) = arena_with(teams);
        for a in &addrs {
            let p = s.peers.get_mut(a).unwrap();
            let slot = p.slot.unwrap();
            let mut h = vec![0u8; ENTRANT_HEADER];
            h[0x62..0x64].copy_from_slice(&(slot as u16).to_le_bytes());
            let mut state = h.clone();
            state.extend_from_slice(b"{}\0");
            p.entrant_header = Some(h);
            p.entrant_latest = Some(state);
            p.equipment = Some(vec![slot as u8; 56]);
            p.loadout = Some(vec![slot as u8; 452]);
            p.in_match_at = Some(Instant::now());
        }
        (s, addrs)
    }

    /// A newcomer in `slot`, accepted by the backend: its join sequence.
    fn join_in(s: &mut Session, slot: usize, team: u8) -> SocketAddr {
        let a: SocketAddr = format!("10.0.2.{}:1", slot + 1).parse().unwrap();
        let mut p = joined_peer(Uuid::from_u128(500 + slot as u128));
        p.stage = Stage::AwaitingAccept;
        p.slot = Some(slot);
        p.team = team;
        s.slot_addr[slot] = Some(a);
        s.peers.insert(a, p);
        s.send_join_sequence(a);
        a
    }

    fn sent(s: &Session, to: SocketAddr, ty: u64) -> Vec<Vec<u8>> {
        s.peers[&to].t.queued_reliable.iter().filter(|m| m.0 == ty).map(|m| m.1.clone()).collect()
    }

    fn owner_users(owner: &[u8]) -> serde_json::Value {
        serde_json::from_slice::<serde_json::Value>(&owner[1..owner.len() - 1]).unwrap()["user"].clone()
    }

    /// 8v8 (client logs, 2026-12-18): a game told of 12 or more entrants as
    /// it entered the match crashed in its first frame there. A newcomer's
    /// game is told of nine (the players before those watching); nothing
    /// from or about the others reaches it until it is in the match, and
    /// then they are introduced one at a time, as players joining after it.
    #[test]
    fn a_joiner_of_a_full_match_meets_nine_players_then_the_rest_one_by_one() {
        let mut teams: Vec<(u8, u8)> = (0..12u8).map(|i| (i, if i % 2 == 0 { TEAM_BLUE } else { TEAM_ORANGE })).collect();
        teams[3].1 = TEAM_SPECTATOR;
        teams[7].1 = TEAM_SPECTATOR;
        let (mut s, a) = arena_in_match(&teams);
        let j = join_in(&mut s, 12, TEAM_BLUE);
        assert_eq!(s.peers[&j].unseen, vec![11, 3, 7], "the tenth player and those watching come later");
        let batch = batch_entries(&sent(&s, j, RELIABLE_BATCH)[0]);
        let states: Vec<u16> = batch.iter().filter(|e| e.0 == ENTRANT_STATE).map(|e| u16_at(&e.1, 0x62)).collect();
        assert_eq!(states.len(), JOIN_ROSTER_MAX);
        assert!(!states.contains(&11) && !states.contains(&3) && !states.contains(&7));
        let users = owner_users(&batch.iter().find(|e| e.0 == OWNER_STATE).unwrap().1);
        assert!(users[11].is_null() && users[3].is_null() && users[7].is_null(), "their slots are empty for it");
        assert!(!users[10].is_null() && !users[12].is_null());
        let about = |s: &Session, slot: u64| sent(s, j, ENTRANT_DATA).iter().any(|d| d[..8] == slot.to_le_bytes());
        assert!(about(&s, 10) && !about(&s, 11) && !about(&s, 3));
        // The others in the match are told of the newcomer as always.
        assert!(sent(&s, a[11], ENTRANT_DATA).iter().any(|d| d[..8] == 12u64.to_le_bytes()));

        // Nothing from or about someone it has not met.
        s.peers.get_mut(&j).unwrap().t.queued_reliable.clear();
        s.relay_reliable(a[11], EMOTE, &[1; 8], true);
        s.relay_mailbox(a[11], VOIP, 5, &[0; 16]);
        s.on_equipment(a[11], &[99; 56]);
        s.move_team(a[3], 3, TEAM_SPECTATOR, TEAM_ORANGE);
        let mut stun = [0u8; 8];
        stun[0] = 11;
        s.relay_reliable_about(a[0], STUN, &stun, false, Some(11));
        s.publish_owner_state();
        assert!(sent(&s, j, EMOTE).is_empty() && sent(&s, j, STUN).is_empty() && sent(&s, j, ENTRANT_TEAM_CHANGED).is_empty());
        assert!(s.peers[&j].t.queued_mailbox.is_empty());
        assert!(owner_users(&sent(&s, j, OWNER_STATE)[0])[11].is_null());
        assert!(!owner_users(&sent(&s, a[0], OWNER_STATE).last().unwrap())[11].is_null(), "everyone else sees them");
        // From those it has met, as always.
        s.relay_reliable(a[0], EMOTE, &[2; 8], true);
        s.relay_mailbox(a[0], VOIP, 5, &[0; 16]);
        assert_eq!(sent(&s, j, EMOTE).len(), 1);
        assert_eq!(s.peers[&j].t.queued_mailbox.len(), 1);
        // One of them leaves unmet: nobody for its game to remove.
        s.drop_peer(a[7], None);
        assert!(sent(&s, j, ENTRANT_REMOVED).is_empty());
        assert!(!sent(&s, a[0], ENTRANT_REMOVED).is_empty());
        assert_eq!(s.peers[&j].unseen, vec![11, 3]);

        // Still loading: nobody is introduced.
        s.peers.get_mut(&j).unwrap().t.queued_reliable.clear();
        s.reveal_unseen();
        assert_eq!(s.peers[&j].unseen.len(), 2);
        // Spawned: its own gear answer leaves the unmet out too.
        s.on_equipment(j, &[5; 56]);
        assert!(!sent(&s, j, EQUIPMENT).contains(&vec![99; 56]));
        assert!(sent(&s, j, EQUIPMENT).contains(&vec![10; 56]));
        s.reveal_unseen();
        assert_eq!(s.peers[&j].unseen.len(), 2, "not in its first frames in the level");
        s.peers.get_mut(&j).unwrap().t.queued_reliable.clear();
        s.peers.get_mut(&j).unwrap().reveal_at = Some(Instant::now());
        s.reveal_unseen();
        assert_eq!(s.peers[&j].unseen, vec![3], "one at a time");
        let rel: Vec<u64> = s.peers[&j].t.queued_reliable.iter().map(|m| m.0).collect();
        assert_eq!(rel, vec![ENTRANT_DATA, ENTRANT_DATA, OWNER_STATE, ENTRANT_STATE, ENTRANT_TEAM_CHANGED, LOADOUT_RESPONSE, EQUIPMENT]);
        assert_eq!(u16_at(&sent(&s, j, ENTRANT_STATE)[0], 0x62), 11);
        assert_eq!(sent(&s, j, ENTRANT_TEAM_CHANGED)[0], team_changed(11, TEAM_ORANGE, None).to_vec());
        assert_eq!(sent(&s, j, EQUIPMENT)[0], vec![99; 56]);
        let users = owner_users(&sent(&s, j, OWNER_STATE)[0]);
        assert!(!users[11].is_null() && users[3].is_null());
        s.reveal_unseen();
        assert_eq!(s.peers[&j].unseen, vec![3], "the next one waits its turn");
        s.peers.get_mut(&j).unwrap().reveal_at = Some(Instant::now());
        s.reveal_unseen();
        assert!(s.peers[&j].unseen.is_empty());
        assert_eq!(sent(&s, j, ENTRANT_TEAM_CHANGED).last().unwrap(), &team_changed(3, TEAM_ORANGE, None).to_vec(), "on the team they are on now");
        // Met: their traffic reaches it from here on.
        s.relay_reliable(a[11], EMOTE, &[3; 8], true);
        assert!(sent(&s, j, EMOTE).contains(&vec![3; 8]));
    }

    /// A match filling up: all sixteen games load at once, each learning of
    /// the others as they join. None knows more than nine when it enters;
    /// each meets the rest once it is in.
    #[test]
    fn games_loading_together_each_know_nine_others_at_most() {
        let (mut s, _) = arena_with(&[]);
        let all: Vec<SocketAddr> = (0..MAX_SLOTS).map(|i| join_in(&mut s, i, if i % 2 == 0 { TEAM_BLUE } else { TEAM_ORANGE })).collect();
        for a in &all {
            let p = &s.peers[a];
            assert_eq!(MAX_SLOTS - 1 - p.unseen.len(), JOIN_ROSTER_MAX, "slot {:?}", p.slot);
            assert!(!p.hides(p.slot));
        }
        // A game in the match is told of the next joiner at once: there, one
        // more entrant is no trouble. One still loading that knows nine is not.
        s.on_equipment(all[0], &[1; 56]);
        s.reveal_unseen();
        s.drop_peer(all[15], None);
        let again = join_in(&mut s, 15, TEAM_ORANGE);
        assert!(!s.peers[&all[0]].hides(Some(15)));
        assert!(s.peers[&all[1]].hides(Some(15)), "still loading, and knows nine");
        assert_eq!(s.peers[&again].unseen.len(), MAX_SLOTS - 1 - JOIN_ROSTER_MAX);
        for a in all.iter().take(15).chain([&again]) {
            s.on_equipment(*a, &[1; 56]);
        }
        for _ in 0..MAX_SLOTS {
            for p in s.peers.values_mut() {
                p.reveal_at = Some(Instant::now());
            }
            s.reveal_unseen();
        }
        for p in s.peers.values() {
            assert!(p.unseen.is_empty(), "slot {:?} met everyone", p.slot);
            let met = p.t.queued_reliable.iter().filter(|m| m.0 == ENTRANT_TEAM_CHANGED).count();
            // (One fewer for the first: its last one left before they met.)
            assert!(met >= MAX_SLOTS - 2 - JOIN_ROSTER_MAX, "slot {:?}", p.slot);
        }
    }

    /// The social lobby is as it was: a newcomer is told of everyone.
    #[test]
    fn a_lobby_joiner_is_told_of_everyone() {
        let mut s = Session::new(SessionInfo { lobby: Uuid::nil(), mode: 0, level: msg::LEVEL_SOCIAL }, 1);
        let all: Vec<SocketAddr> = (0..MAX_SLOTS).map(|i| join_in(&mut s, i, TEAM_SOCIAL)).collect();
        assert!(all.iter().all(|a| s.peers[a].unseen.is_empty()));
    }

    /// A private match: a joiner asking for a full team (5) plays on the
    /// other one; with both full they watch.
    #[test]
    fn no_team_gets_a_sixth_player() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: crate::sns::symbol("echo_arena_private"), level: msg::LEVEL_ARENA };
        let mut s = Session::new(info, 1);
        let join = |s: &mut Session, i: u128, team: u8| -> u8 {
            let a: SocketAddr = format!("10.0.0.{i}:1").parse().unwrap();
            let mut p = joined_peer(Uuid::from_u128(i));
            p.requested_team = Some(team);
            p.team = TEAM_SPECTATOR;
            s.peers.insert(a, p);
            s.assign_team(a);
            s.peers[&a].team
        };
        for i in 1..=5 {
            assert_eq!(join(&mut s, i, TEAM_BLUE), TEAM_BLUE);
        }
        assert_eq!(join(&mut s, 6, TEAM_BLUE), TEAM_ORANGE, "blue is full");
        for i in 7..=10 {
            assert_eq!(join(&mut s, i, TEAM_ORANGE), TEAM_ORANGE);
        }
        assert_eq!(join(&mut s, 11, TEAM_BLUE), TEAM_SPECTATOR, "both full");
        assert!(!s.team_ok("10.0.0.11:1".parse().unwrap(), TEAM_ORANGE), "and can't switch onto a full team");
    }

    /// A pause, and an unpause's round restart, clear the clients'
    /// scoreboards: the stats go out again half a second after each, while
    /// the rules clock stands still, and only every 3 s, not every frame.
    #[test]
    fn the_scoreboard_is_filled_again_after_a_pause_and_an_unpause() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: crate::sns::symbol("echo_arena_private"), level: msg::LEVEL_ARENA };
        let mut s = Session::new(info, 1);
        let a: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let mut p = joined_peer(Uuid::from_u128(1));
        p.slot = Some(0);
        p.team = TEAM_BLUE;
        p.stats.add(Stat::Points, 2);
        s.peers.insert(a, p);
        s.arena.phase = Phase::Playing;
        let hz = frame_hz();
        // Paused on a stats frame: the old cadence sent them every frame.
        s.arena.tick = 3 * hz;
        s.wire_frame = 1;
        s.toggle_pause(TEAM_BLUE);
        let stats_sent = |s: &mut Session, frames: u64| -> usize {
            s.peers.get_mut(&a).unwrap().t.queued_reliable.clear();
            for _ in 0..frames {
                s.wire_frame += 1;
                s.arena_rules();
            }
            s.peers[&a].t.queued_reliable.iter().filter(|m| m.0 == STAT_UPDATE).count()
        };
        assert_eq!(stats_sent(&mut s, hz), 1, "once, half a second after the pause");
        s.toggle_pause(TEAM_BLUE);
        assert_eq!(stats_sent(&mut s, hz), 1, "and after the unpause, during the resume count");
        assert_eq!(s.arena.tick, 3 * hz, "the rules clock stood still");
    }

    /// The arena's cheat checks see the live messages: a stun and a grab
    /// from across the arena are flagged, close ones aren't, nothing is
    /// dropped, and no name goes into the replay's (posted) summary.
    #[test]
    fn arena_cheat_checks_flag_and_change_nothing() {
        use super::super::checks::Flag;
        let place = |slot: u16, object: [u8; 4], z: i32, stamp: u32| {
            let mut d = [0u8; 64];
            d[0..2].copy_from_slice(&slot.to_le_bytes());
            d[4..8].copy_from_slice(&object);
            d[8..12].copy_from_slice(&stamp.to_le_bytes());
            msg::write_disc_transform(&mut d, 0, 0, z);
            msg::write_disc_velocity(&mut d, [0.0; 3]);
            d
        };
        let setup = |victim_z: i32| {
            let (mut s, a) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_ORANGE)]);
            s.arena.phase = Phase::Playing;
            s.arena.server_disc = false;
            for (slot, z) in [(0u16, 0), (1, victim_z)] {
                let from = a[usize::from(slot)];
                s.on_mailbox(from, PHYSICS, 1, &place(slot, super::super::gear::BODY_OBJECT, z, 1));
                let mut pose = [0u8; 64];
                pose[0..2].copy_from_slice(&slot.to_le_bytes());
                s.on_mailbox(from, PLAYER_STATE, 1, &pose);
            }
            (s, a)
        };
        // A pose of zeros has both hands 3.5 m from the head, at -2 -2 -2.
        for (z, flagged) in [(-2_000, 0), (25_000, 1)] {
            let (mut s, a) = setup(z);
            let mut stun = [0u8; 16];
            stun[0] = 1; // the victim's slot; the attacker's is 0
            s.on_stun(a[0], &stun);
            assert_eq!(s.gear.check_count(a[0], Flag::StunReach), flagged, "victim at {z} mm");
            assert_eq!(s.peers[&a[0]].stats.get(Stat::Stuns), 1, "the stun counts either way");
            assert!(s.gear.take_flagged().is_empty(), "on trial: not for the posted summary");
        }
        let (mut s, a) = setup(0);
        let disc = msg::DISC_OBJECT_ID.to_le_bytes();
        s.on_mailbox(a[1], PHYSICS, 2, &place(1, disc, 30_000, 1));
        let mut held = place(0, disc, 0, 1);
        held[25] = 2;
        s.arena.granted = 0; // the server granted slot 0's grab
        s.on_mailbox(a[0], PHYSICS, 2, &held);
        assert_eq!(s.gear.check_count(a[0], Flag::DiscPull), 1, "grabbed from 30 m");
    }

    /// Arena vars: a var that stays the same goes out only in the once a
    /// second refresh; one that changes goes out with each frame for
    /// `VAR_REPEAT`, then stops.
    #[test]
    fn arena_vars_go_out_when_they_change() {
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_ORANGE)]);
        let a = a[0];
        s.peers.get_mut(&a).unwrap().rep_ready = true;
        let hz = frame_hz();
        let sent = |s: &mut Session, frame: u64| -> Option<Option<u64>> {
            s.peers.get_mut(&a).unwrap().t.queued_mailbox.clear();
            s.frame = frame;
            s.wire_frame = frame;
            s.replicate();
            s.peers[&a].t.queued_mailbox.iter().filter(|m| m.0 == REPLICATED_VARS).map(|m| var_raw(&m.2, VAR_BLUE_SCORE).map(|v| v & 0xffff_ffff)).next()
        };
        sent(&mut s, hz + 1); // the first: the full set
        let repeat = (VAR_REPEAT.as_secs_f32() * hz as f32) as u64;
        assert_eq!(sent(&mut s, hz + 2), Some(Some(0)), "just seen: repeated");
        assert_eq!(sent(&mut s, hz + 3 + repeat), Some(None), "unchanged: left out");
        assert!(sent(&mut s, 2 * hz).is_some_and(|v| v.is_some()), "the once a second refresh");
        s.arena.blue = 2;
        let f = 2 * hz + 5;
        assert_eq!(sent(&mut s, f), Some(Some(2)), "changed: sent at once");
        assert_eq!(sent(&mut s, f + 1), Some(Some(2)), "and again");
        assert_eq!(sent(&mut s, f + 2 + repeat), Some(None), "then not");
    }

    /// The full set of vars lost on the way: sent again until the client
    /// confirms that set by its number. Confirming a small update is not it.
    #[test]
    fn a_lost_full_set_goes_out_again_until_confirmed() {
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE)]);
        let a = a[0];
        s.peers.get_mut(&a).unwrap().rep_ready = true;
        let hz = frame_hz();
        // The (stream, sequence) of each message out this frame, and its size.
        let out = |s: &mut Session, frame: u64| -> Vec<(u32, u32, usize)> {
            s.peers.get_mut(&a).unwrap().t.queued_mailbox.clear();
            s.frame = frame;
            s.wire_frame = frame;
            s.replicate();
            let w = |b: &[u8], o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
            s.peers[&a].t.queued_mailbox.iter().filter(|m| m.0 == REPLICATED_VARS).map(|m| (w(&m.2, 8), w(&m.2, 16), m.2.len())).collect()
        };
        let confirm = |s: &mut Session, (stream, seq, _): (u32, u32, usize)| {
            let mut d = [0u8; 24];
            for (o, v) in [(8, stream), (12, 1), (16, 8), (20, seq)] {
                d[o..o + 4].copy_from_slice(&v.to_le_bytes());
            }
            s.on_message(a, DecodedMessage { size_bytes: 24, type_: REPLICATED_ACK, mailbox: 1, data: d.to_vec() }, false);
        };
        let first = out(&mut s, 1);
        assert_eq!(first.len(), 2, "both streams' full sets");
        let small = out(&mut s, 2);
        assert!(small[0].2 < first[0].2);
        confirm(&mut s, small[0]);
        let again = out(&mut s, 1 + hz / 2);
        assert_eq!(again.iter().map(|m| (m.0, m.2)).collect::<Vec<_>>(), first.iter().map(|m| (m.0, m.2)).collect::<Vec<_>>(), "a small update's confirmation is not the set's");
        // One stream arrives (its first copy, confirmed late): only the other goes again.
        confirm(&mut s, first[0]);
        let left = out(&mut s, 1 + hz);
        assert_eq!(left.iter().map(|m| m.0).collect::<Vec<_>>(), [1]);
        confirm(&mut s, left[0]);
        assert!(out(&mut s, 1 + 3 * hz / 2).iter().all(|m| m.2 < first[0].2), "all arrived: no more full sets");
        assert!(s.peers[&a].rep_waiting.is_empty());
    }

    #[test]
    fn a_combat_match_sends_each_entrants_cease_fire() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: MODE_COMBAT_PRIVATE, level: super::super::combat::LEVEL_DYSON };
        let mut s = Session::new(info, 1);
        let a: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let mut p = joined_peer(Uuid::from_u128(1));
        p.slot = Some(3);
        p.rep_ready = true;
        s.peers.insert(a, p);
        let var = msg::entrant_hold_var(0, 3).expect("var");
        let holds = |s: &Session| -> Vec<Option<u64>> {
            s.peers[&a].t.queued_mailbox.iter().filter(|m| m.0 == REPLICATED_VARS).map(|m| var_raw(&m.2, var)).collect()
        };
        s.replicate();
        assert!(holds(&s).contains(&Some(0)), "in the baseline: may fight");
        s.peers.get_mut(&a).unwrap().t.queued_mailbox.clear();
        s.replicate();
        assert!(holds(&s).contains(&Some(0)), "and in the next delta");
    }

    #[test]
    fn draining_locks_the_session_once() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: MODE_COMBAT_PRIVATE, level: super::super::combat::LEVEL_DYSON };
        let mut s = Session::new(info, 1);
        let locks = |s: &Session| {
            s.fleet_out
                .iter()
                .filter(|e| matches!(&e.message, Some(Em::LobbySessionEvent(ev)) if ev.code == pb::lobby_session_event_message::Code::Locked as i32))
                .count()
        };
        s.drain_lock(false);
        assert_eq!(locks(&s), 0);
        s.drain_lock(true);
        s.drain_lock(true);
        assert_eq!(locks(&s), 1, "locked once");
        assert!(s.join_locked);
    }

    #[test]
    fn a_private_combat_match_switches_maps() {
        use super::super::combat::{LEVEL_DYSON, LEVEL_GAUSS};
        let owner = |s: &Session, a: SocketAddr| -> Option<String> {
            let q = &s.peers[&a].t.queued_reliable;
            q.iter().rev().find(|m| m.0 == OWNER_STATE).map(|m| String::from_utf8_lossy(&m.1).into_owned())
        };
        let info = SessionInfo { lobby: Uuid::nil(), mode: crate::sns::symbol("echo_combat"), level: LEVEL_DYSON };
        let mut s = Session::new(info, 1);
        assert!(!s.request_map(3), "public: no");
        let info = SessionInfo { lobby: Uuid::nil(), mode: MODE_COMBAT_PRIVATE, level: LEVEL_DYSON };
        let mut s = Session::new(info, 1);
        let a: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let mut p = joined_peer(Uuid::from_u128(1));
        p.slot = Some(0);
        p.equipment = Some(vec![1; 56]);
        p.rep_ready = true;
        p.rep_sent = true;
        s.peers.insert(a, p);
        assert!(!s.request_map(4), "no such map");
        assert!(s.request_map(3));
        let o = owner(&s, a).expect("owner state");
        assert!(o.contains(&format!("\"level\":{}", LEVEL_GAUSS as i64)), "{o}");
        assert!(o.contains("\"ingame\":false"), "{o}");
        assert!(!s.request_map(1), "one at a time");
        assert_eq!(s.info.level, LEVEL_DYSON, "not yet");
        let t = Instant::now();
        s.watch_map_switch(t + MAP_LEAVE + Duration::from_millis(10));
        assert_eq!(s.info.level, LEVEL_GAUSS);
        assert!(s.combat.as_ref().is_some_and(|c| c.is_private()));
        let o = owner(&s, a).expect("owner state");
        assert!(o.contains("\"ingame\":true") && o.contains(&format!("\"level\":{}", LEVEL_GAUSS as i64)), "{o}");
        let p = &s.peers[&a];
        assert!(p.equipment.is_none() && !p.rep_ready && !p.rep_sent, "spawn and replication start over");
        assert_eq!(p.slot, Some(0), "the player stays");
        s.watch_map_switch(t + MAP_LEAVE + RELOAD_REPLICATION_WAIT + Duration::from_secs(1));
        assert!(s.peers[&a].rep_ready, "replication anyway");
    }

    /// Event drive: a quiet session has nothing timed; a map switch, the
    /// replication wait after it and the spectators-only grace each set a
    /// deadline, and the grace stops counting once the match is closing.
    #[test]
    fn next_deadline_covers_the_timers() {
        let (mut s, _) = arena_with(&[(0, TEAM_BLUE)]);
        let now = Instant::now();
        s.balance_wait.clear();
        assert_eq!(s.next_deadline(now), None, "nothing due");
        let at = now + Duration::from_secs(5);
        s.map_switch = Some((msg::LEVEL_ARENA, at));
        assert_eq!(s.next_deadline(now), Some(at));
        s.map_switch = None;
        s.reloaded_at = Some(now);
        assert!(s.next_deadline(now).is_some_and(|t| t > now + RELOAD_REPLICATION_WAIT), "after the wait, not on it");
        s.reloaded_at = None;
        s.spectators_since = Some(now);
        assert_eq!(s.next_deadline(now), Some(now + SPECTATORS_ONLY_GRACE));
        s.close_at = Some(now + Duration::from_secs(20));
        assert_eq!(s.next_deadline(now), Some(now + Duration::from_secs(20)), "closing: only the end");
    }

    /// Event drive (phase 2): state from two players inside the hold goes
    /// to a third in one early packet; the timer is not pushed back by the
    /// second arrival.
    #[test]
    fn held_relays_go_out_together() {
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_BLUE), (2, TEAM_ORANGE)]);
        let hold = Duration::from_micros(1250);
        s.set_relay_hold(Some(hold));
        s.relay_mailbox(a[0], VOIP, 1, &[1; 32]);
        let at = s.relay_flush_at.expect("armed");
        s.relay_mailbox(a[1], VOIP, 2, &[2; 32]);
        assert_eq!(s.relay_flush_at, Some(at), "one timer for the burst");
        assert_eq!(s.next_deadline(Instant::now()), Some(at));
        s.udp_out.clear();
        s.flush_relays(at - Duration::from_micros(1));
        assert!(s.udp_out.is_empty(), "not before the hold ends");
        s.flush_relays(at);
        let to = |s: &Session, x: SocketAddr| s.udp_out.iter().filter(|(t, _)| *t == x).count();
        assert_eq!(to(&s, a[2]), 1, "both records in one packet");
        assert_eq!(to(&s, a[0]), 1, "the other sender's record");
        assert!(s.relay_flush_at.is_none());
        assert!(!s.peers[&a[2]].t.relay_waiting());
        assert_eq!(s.peers[&a[2]].relay_early, 1);
    }

    /// The pacing cap: a second early packet within a client frame waits for
    /// the server frame instead.
    #[test]
    fn early_relays_are_paced_per_client_frame() {
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_ORANGE)]);
        s.set_relay_hold(Some(Duration::from_micros(1250)));
        s.relay_mailbox(a[0], VOIP, 1, &[1; 32]);
        let at = s.relay_flush_at.expect("armed");
        s.flush_relays(at);
        s.udp_out.clear();
        s.relay_mailbox(a[0], VOIP, 1, &[3; 32]);
        let at2 = s.relay_flush_at.expect("armed again");
        s.flush_relays(at2);
        assert!(s.udp_out.is_empty(), "paced: the server frame carries it");
        assert!(s.peers[&a[1]].t.relay_waiting(), "still queued for the frame");
        assert_eq!(s.peers[&a[1]].relay_paced, 1);
        // About a client frame later it may go early again.
        let later = at + RELAY_PACE_DEFAULT - RELAY_PACE_SLACK;
        s.relay_flush_at = Some(later);
        s.flush_relays(later);
        assert_eq!(s.udp_out.len(), 1);
    }

    /// No early packet when the server frame is about to go out anyway, and
    /// none at all without a hold (the tick drive).
    #[test]
    fn the_frame_carries_relays_when_it_is_close() {
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_ORANGE)]);
        s.relay_mailbox(a[0], VOIP, 1, &[1; 32]);
        assert!(s.relay_flush_at.is_none(), "tick drive: no timer");
        s.set_relay_hold(Some(Duration::from_micros(1250)));
        s.relay_mailbox(a[0], VOIP, 1, &[2; 32]);
        let at = s.relay_flush_at.expect("armed");
        let period = Duration::from_nanos(1_000_000_000 / frame_hz().max(1));
        s.last_frame_at = Some(at + RELAY_FRAME_MARGIN / 2 - period);
        s.udp_out.clear();
        s.flush_relays(at);
        assert!(s.udp_out.is_empty(), "the frame is under a margin away");
        assert!(s.peers[&a[1]].t.relay_waiting());
    }

    /// The frame clock's wake points: on the wire clock's frame grid, the
    /// first at or after the time asked for.
    #[test]
    fn wire_boundaries_are_on_the_frame_grid() {
        let tick = wire_tick_us();
        let (_, t0, _) = wire_state();
        let now = clock_now_us();
        for t in [now, now + 1, now + tick - 1, now + tick, now + 7 * tick + 3, t0, t0.saturating_sub(tick + 5)] {
            let b = wire_boundary_at_or_after(t);
            assert!(b >= t && b < t + tick, "{t} -> {b}");
            assert_eq!(b.abs_diff(t0) % tick, 0, "on the grid");
            assert_eq!(wire_boundary_at_or_after(b), b, "a boundary is its own");
        }
    }

    /// A frame after a pause (event drive: nobody was connected) starts at
    /// the current wire frame; a late one within play catches up what the
    /// players missed.
    #[test]
    fn frames_resume_without_catch_up() {
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE)]);
        let (now_frame, _) = wire_clock();
        s.wire_frame = now_frame - 50;
        s.last_frame_at = Some(Instant::now() - Duration::from_secs(5));
        s.server_frame();
        assert_eq!(s.frame_bursts, 0, "a resume is not a burst");
        assert!(s.wire_frame >= now_frame);
        assert!(s.frame_gaps.is_empty(), "the pause is not a frame gap");
        // Late within play: the missed frames go out (a burst).
        let (f, _) = wire_clock();
        s.wire_frame = f - 3;
        s.last_frame_at = Some(Instant::now() - Duration::from_millis(30));
        s.server_frame();
        assert_eq!(s.frame_bursts, 1);
        assert_eq!(s.frame_gaps.len(), 1);
        assert!(s.peers.contains_key(&a[0]));
    }

    fn hex_bytes(h: &str) -> Vec<u8> {
        (0..h.len() / 2).map(|i| u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn a_mute_before_join_applies_on_join() {
        let info = SessionInfo { lobby: Uuid::nil(), mode: 0, level: msg::LEVEL_SOCIAL };
        let mut s = Session::new(info, 1);
        let ea = Uuid::from_u128(7);
        s.set_muted(&[ea], true);
        let (a, b): (SocketAddr, SocketAddr) = ("10.0.0.1:1".parse().unwrap(), "10.0.0.2:1".parse().unwrap());
        s.peers.insert(a, joined_peer(ea));
        s.peers.insert(b, joined_peer(Uuid::from_u128(8)));
        s.on_mailbox(a, VOIP, 0, &[9]);
        assert!(s.peers[&b].t.queued_mailbox.is_empty());
    }

    /// A blue shooter (slot 0) whose thrown disc is near orange's goal, an
    /// orange goalie (slot 1), each with the given round trip (ms).
    fn shot_on_goal(shooter_rtt_ms: u32, goalie_rtt_ms: u32) -> (Session, SocketAddr, SocketAddr) {
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_ORANGE)]);
        for (addr, rtt) in [(a[0], shooter_rtt_ms), (a[1], goalie_rtt_ms)] {
            let p = s.peers.get_mut(&addr).unwrap();
            p.generation = Some(0);
            p.t.set_rtt_for_test(rtt * 1000);
        }
        s.arena.phase = Phase::Playing;
        s.arena.goals_armed = true;
        s.arena.server_disc = false;
        s.arena.granted = 0;
        s.arena.disc_owner = 0;
        // The shooter's disc, 2 m short of orange's goal (at +36 m).
        s.on_mailbox(a[0], PHYSICS, 7, &disc_state(0, 34_000, 1_000_000));
        assert_eq!(s.arena.last_disc, Some((0, 0, 34_000)));
        (s, a[0], a[1])
    }

    fn disc_state(slot: u16, depth: i32, stamp: u32) -> Vec<u8> {
        let mut d = [0u8; 64];
        d[0..2].copy_from_slice(&slot.to_le_bytes());
        d[4..8].copy_from_slice(&msg::DISC_OBJECT_ID.to_le_bytes());
        d[8..12].copy_from_slice(&stamp.to_le_bytes());
        msg::write_disc_transform(&mut d, 0, 0, depth);
        d.to_vec()
    }

    fn grab(s: &mut Session, from: SocketAddr, slot: u32, seq: u16, new_owner: u32, believed: u32, exclusive: bool) {
        let mut r = [0u8; 0x30];
        r[0..4].copy_from_slice(&msg::DISC_OBJECT_ID.to_le_bytes());
        r[4..6].copy_from_slice(&seq.to_le_bytes());
        r[8..12].copy_from_slice(&slot.to_le_bytes());
        r[0x0c..0x10].copy_from_slice(&new_owner.to_le_bytes());
        r[0x10..0x14].copy_from_slice(&believed.to_le_bytes());
        r[0x28] = u8::from(exclusive);
        s.on_touch(from, &r);
    }

    /// The server names slot 0 the holder of a thrown disc, but slot 1's
    /// game still shows nobody holding it: refused at first, then, past
    /// `STUCK_DISC`, granted. A disc in the holder's hand is never taken.
    #[test]
    fn a_disc_only_its_last_holder_can_grab_is_freed() {
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_ORANGE)]);
        s.arena.phase = Phase::Playing;
        s.arena.server_disc = false;
        grab(&mut s, a[0], 0, 1, 0, u32::MAX, true);
        assert_eq!(s.arena.granted, 0, "slot 0 grabs it");
        // In hand: slot 1, who sees nobody, is refused however long it waits.
        grab(&mut s, a[1], 1, 1, 1, u32::MAX, true);
        assert_eq!(s.arena.granted, 0);
        assert!(s.arena.stuck_since.is_none(), "a disc in hand is not stuck");
        // Slot 0 throws (its own request, not exclusive): out of hand.
        grab(&mut s, a[0], 0, 2, 0, 0, false);
        grab(&mut s, a[1], 1, 2, 1, u32::MAX, true);
        assert_eq!(s.arena.granted, 0, "refused at first");
        assert_eq!(s.peers[&a[1]].grabs_refused, 2);
        let (owner, _) = s.arena.stuck_since.expect("the mismatch is timed");
        s.arena.stuck_since = Some((owner, Instant::now() - STUCK_DISC - Duration::from_millis(10)));
        grab(&mut s, a[1], 1, 3, 1, u32::MAX, true);
        assert_eq!(s.arena.granted, 1, "freed for slot 1");
        assert_eq!(s.peers[&a[1]].grabs_refused, 0);
        assert!(s.arena.stuck_since.is_none());
    }

    /// Grab requests ahead of the expected number (one never arrived) are
    /// dropped, but after three in a row the server takes up the player's
    /// numbering; old duplicates are still dropped.
    #[test]
    fn grab_numbers_out_of_step_resync_after_three() {
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_ORANGE)]);
        s.arena.phase = Phase::Playing;
        s.arena.server_disc = false;
        for seq in [5, 6] {
            grab(&mut s, a[0], 0, seq, 0, u32::MAX, true);
            assert_eq!(s.arena.granted, u32::MAX, "seq {seq} dropped");
        }
        grab(&mut s, a[0], 0, 7, 0, u32::MAX, true);
        assert_eq!(s.arena.granted, 0, "the third resyncs and is granted");
        grab(&mut s, a[0], 0, 7, u32::MAX, 0, false);
        assert_eq!(s.touch_seq[&(0, u64::from(msg::DISC_OBJECT_ID))], 7, "a duplicate is still dropped");
    }

    /// Slot 1 grabs the disc it last saw at `seen`, believing slot 0 holds it.
    fn goalie_grabs(s: &mut Session, goalie: SocketAddr, seen: u32) {
        let mut r = [0u8; 0x30];
        r[0..4].copy_from_slice(&msg::DISC_OBJECT_ID.to_le_bytes());
        r[4..6].copy_from_slice(&1u16.to_le_bytes());
        r[8..12].copy_from_slice(&1u32.to_le_bytes());
        r[0x0c..0x10].copy_from_slice(&1u32.to_le_bytes());
        r[0x10..0x14].copy_from_slice(&0u32.to_le_bytes());
        r[0x20..0x24].copy_from_slice(&seen.to_le_bytes());
        r[0x28] = 1;
        s.on_touch(goalie, &r);
        assert_eq!(s.arena.granted, 1, "the save is granted on arrival");
    }

    /// A whole fake public match, 2 v 2, run through the server's own rules
    /// in real time and recorded: players move with real client records
    /// (player states and bodies from the native capture), blue scores,
    /// orange shoots and blue's goalie saves, the clock runs out. Checks the
    /// file as the Demo Viewer reads it, and writes it (plus the frames as
    /// API JSON) to `TAPE_OUT` when set. About a minute: run with
    /// `cargo test --release --bin echo-rust-server fake_match -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn fake_match_is_recorded() {
        use super::super::replay as tape;
        use std::path::PathBuf;
        let csv = std::fs::read_to_string("captures/native-2p-20261115/msgs.csv").expect("the native capture");
        // The capture's client records, per sending slot: (player state, body).
        let mut streams: [Vec<(Vec<u8>, Vec<u8>)>; 2] = [Vec::new(), Vec::new()];
        let mut last_state: [Option<Vec<u8>>; 2] = [None, None];
        for line in csv.lines().skip(1) {
            let f: Vec<&str> = line.split(',').collect();
            if f.len() < 8 || f[0] != "c2s" || f[7].len() != 128 {
                continue;
            }
            let d: Vec<u8> = (0..64).map(|i| u8::from_str_radix(&f[7][2 * i..2 * i + 2], 16).unwrap()).collect();
            let slot = usize::from(u16::from_le_bytes([d[0], d[1]]));
            if slot > 1 {
                continue;
            }
            if f[4] == "SR15NetPlayerStateMsg" {
                last_state[slot] = Some(d);
            } else if f[4] == "SR15NetPhysicsSimStateEvent" && d[4..8] == super::super::gear::BODY_OBJECT
                && let Some(st) = last_state[slot].take()
            {
                streams[slot].push((st, d));
            }
        }
        assert!(streams[0].len() > 2000 && streams[1].len() > 2000, "{} {}", streams[0].len(), streams[1].len());

        // Every real record decodes, and reads as a body in an arena.
        let mut hands = Vec::new();
        for (st, body) in streams.iter().flatten() {
            let b = tape::decode_body(body).expect("body");
            let p = tape::decode_pose(st).expect("pose");
            assert!(b.pos[0].abs() < 20.0 && b.pos[1].abs() < 20.0 && b.pos[2].abs() < 80.0, "{b:?}"); // the spawn rooms are at +-77.5 m
            for q in [b.ori, p.body_ori, p.l_ori, p.r_ori] {
                let n = q.iter().map(|c| c * c).sum::<f32>().sqrt();
                assert!((n - 1.0).abs() < 0.01, "unit rotation: {q:?}");
            }
            for o in [p.l_off, p.r_off] {
                hands.push(o.iter().map(|c| c * c).sum::<f32>().sqrt());
            }
        }
        // Within reach of the head (a few frames of an untracked controller
        // read 2.1 m: what the game sent, kept as it is).
        hands.sort_by(f32::total_cmp);
        let median = hands[hands.len() / 2];
        assert!((0.3..0.8).contains(&median), "median hand from the head: {median}");

        let _ = tracing_subscriber::fmt().with_env_filter("echo_rust_server::engine=debug").with_test_writer().try_init();
        let dir = std::env::var("TAPE_OUT").map(PathBuf::from).unwrap_or_else(|_| std::env::temp_dir().join("fake-match-tape"));
        tape::configure(tape::test_settings(dir.clone()));
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_BLUE), (2, TEAM_ORANGE), (3, TEAM_ORANGE)]);
        for (i, name) in ["BlueStriker", "BlueGoalie", "OrangeStriker", "OrangeGoalie"].iter().enumerate() {
            let p = s.peers.get_mut(&a[i]).unwrap();
            p.generation = Some(0);
            p.t.set_rtt_for_test(30_000 + 10_000 * i as u32);
            let mut h = vec![0u8; 96];
            h[60..60 + name.len()].copy_from_slice(name.as_bytes());
            p.entrant_header = Some(h);
        }
        let hz = 90u32;
        let start = Instant::now();
        let mut stamp = 1_000_000u32;
        let mut seqs = [0u16; 4];
        let mut plays = 0; // times play (re)started
        let mut play_at = None::<Instant>;
        let mut was_playing = false;
        let mut disc = [0f32; 3];
        let mut holder: Option<usize> = None;
        let mut vel = [0f32; 3];
        let mut over_at = None::<Instant>;
        let mut k = 0usize;
        let mut rec_path = None::<PathBuf>;
        let path = loop {
            if let Some(t) = s.tape.as_ref() {
                rec_path = Some(t.rec.path.clone());
            }
            assert!(start.elapsed() < Duration::from_secs(120), "the match ran too long: phase {:?}", s.arena.phase);
            k += 1;
            // Each player's real client records, in order.
            for (i, addr) in a.iter().enumerate() {
                let stream = &streams[i % 2];
                let (st, body) = &stream[(k + 700 * (i / 2)) % stream.len()];
                for (ty, rec) in [(PLAYER_STATE, st), (PHYSICS, body)] {
                    let mut d = rec.clone();
                    d[0..2].copy_from_slice(&(i as u16).to_le_bytes());
                    d[2..4].copy_from_slice(&0u16.to_le_bytes());
                    s.on_mailbox(*addr, ty, 7, &d);
                }
            }
            let playing = s.arena.phase == Phase::Playing;
            if playing && !was_playing {
                plays += 1;
                play_at = Some(Instant::now());
                disc = [0.0; 3];
                holder = None;
            }
            was_playing = playing;
            if playing && let Some(t0) = play_at {
                let t = t0.elapsed().as_secs_f32();
                let dt = 1.0 / hz as f32;
                let grab = |s: &mut Session, who: usize, seqs: &mut [u16; 4], exclusive: bool, believed: u32| {
                    seqs[who] += 1;
                    let seq = &seqs[who];
                    let mut r = [0u8; 0x30];
                    r[0..4].copy_from_slice(&msg::DISC_OBJECT_ID.to_le_bytes());
                    r[4..6].copy_from_slice(&seq.to_le_bytes());
                    r[8..12].copy_from_slice(&(who as u32).to_le_bytes());
                    r[0x0c..0x10].copy_from_slice(&(who as u32).to_le_bytes());
                    r[0x10..0x14].copy_from_slice(&believed.to_le_bytes());
                    r[0x28] = u8::from(exclusive);
                    s.on_touch(a[who], &r);
                };
                // Play 1: blue's striker takes it and scores in orange's goal.
                // Play 2: orange's striker shoots at blue's goal; blue's goalie
                // saves it and clears; then the clock runs out.
                let (striker, aim) = if plays == 1 { (0usize, 1.0f32) } else { (2, -1.0) };
                if holder.is_none() && t > 0.5 && vel == [0.0; 3] {
                    grab(&mut s, striker, &mut seqs, true, u32::MAX);
                    holder = Some(striker);
                }
                if holder == Some(striker) && t > 1.5 && vel == [0.0; 3] {
                    grab(&mut s, striker, &mut seqs, false, striker as u32);
                    vel = [0.2, 0.1, 14.0 * aim];
                }
                if plays >= 2 && holder == Some(2) && disc[2] < -32.0 {
                    // The save, then a clear back up the arena.
                    grab(&mut s, 1, &mut seqs, true, 2);
                    holder = Some(1);
                    vel = [0.0; 3];
                }
                if holder == Some(1) && t > 6.0 && vel == [0.0; 3] {
                    grab(&mut s, 1, &mut seqs, false, 1);
                    vel = [0.0, 1.0, 12.0];
                    s.arena.clock = s.arena.clock.min(3.0);
                }
                for i in 0..3 {
                    disc[i] += vel[i] * dt;
                }
                if vel == [0.0; 3] && holder.is_some() {
                    // In a hand: it moves with the hand, a few cm.
                    disc[1] += 0.01 * (k as f32 * 0.3).sin();
                }
                if let Some(h) = holder {
                    stamp += 1_000_000 / hz;
                    let mut d = [0u8; 64];
                    d[0..2].copy_from_slice(&(h as u16).to_le_bytes());
                    d[4..8].copy_from_slice(&msg::DISC_OBJECT_ID.to_le_bytes());
                    d[8..12].copy_from_slice(&stamp.to_le_bytes());
                    let resets = s.arena.disc_resets & 0xf;
                    d[24] = (2 << 4 | resets) as u8;
                    d[25] = if vel == [0.0; 3] { 2 } else { 0 };
                    tape::encode_body(&mut d, disc, [0.0, 0.0, 0.0, 1.0], vel);
                    s.on_mailbox(a[h], PHYSICS, 7, &d);
                }
            } else if !playing {
                vel = [0.0; 3];
            }
            s.run_rules();
            // The pre-match count and the launch walk, 10x: nothing to play.
            if matches!(s.arena.phase, Phase::Countdown | Phase::Launch) {
                for _ in 0..9 {
                    s.arena_rules();
                    s.tape_frame();
                }
            }
            if k % (hz as usize) == 0 {
                println!(
                    "t {:5.1} phase {:?} clock {:6.1} plays {plays} holder {holder:?} granted {:#x} disc {:?} vel {vel:?} score {}-{} tape {}",
                    start.elapsed().as_secs_f32(), s.arena.phase, s.arena.clock, s.arena.granted, disc.map(|v| (v * 10.0).round() / 10.0), s.arena.blue, s.arena.red, s.tape.is_some()
                );
            }
            if s.arena.phase == Phase::Over {
                let at = *over_at.get_or_insert(Instant::now());
                if s.tape.is_none() || at.elapsed() > TAPE_AFTER_MATCH + Duration::from_secs(2) {
                    break rec_path.clone();
                }
            }
            let next = start + Duration::from_micros(k as u64 * 1_000_000 / u64::from(hz));
            std::thread::sleep(next.saturating_duration_since(Instant::now()));
        };
        let saves = s.peers[&a[1]].stats.get(Stat::Saves);
        for (i, addr) in a.iter().enumerate() {
            println!("slot {i} stats {:?}", s.peers[addr].stats.v);
        }
        println!("score {} - {}, goalie saves {saves}, plays {plays}", s.arena.blue, s.arena.red);
        let (s_blue, s_red) = (s.arena.blue as u8, s.arena.red as u8);
        let path = path.expect("the match was recorded");
        drop(s);
        // The writer thread writes the file whole once the match is done.
        let mut bytes = Vec::new();
        for _ in 0..500 {
            if let Ok(b) = std::fs::read(&path) {
                bytes = b;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!bytes.is_empty(), "the file was written");
        // Read back as the viewer's DecompressorV3 does.
        let r = tape::tests::read(&bytes);
        assert_eq!(r.players, ["BlueStriker", "BlueGoalie", "OrangeStriker", "OrangeGoalie"]);
        assert_eq!(r.map, 2 << 1, "mpl_arena_a, public");
        let summary: serde_json::Value = serde_json::from_str(r.summary.as_deref().expect("the summary after the chunks")).unwrap();
        println!("summary: {summary}");
        assert_eq!(summary["blue"], s_blue, "{summary}");
        assert_eq!(summary["goals"].as_array().unwrap().len(), 1);
        assert_eq!(summary["goals"][0]["scorer"], "BlueStriker");
        let last = r.frames.last().unwrap();
        assert_eq!(last.score, (s_blue, s_red));
        let goalie = last.players.iter().find(|p| p.1 == "BlueGoalie").unwrap();
        assert_eq!(goalie.7, saves, "every save the server credited is in the file");
        assert_eq!(last.players.iter().find(|p| p.1 == "BlueStriker").unwrap().6, 1, "the goal");
        assert!(r.frames.iter().any(|f| f.last_scorer.as_deref() == Some("BlueStriker")));
        let statuses: Vec<u8> = r.frames.iter().map(|f| f.status).fold(Vec::new(), |mut v, s| {
            if v.last() != Some(&s) {
                v.push(s);
            }
            v
        });
        println!("phases in the file: {statuses:?}");
        assert!(statuses.contains(&tape::status::PLAYING) && statuses.contains(&tape::status::SCORE) && statuses.last() == Some(&tape::status::POST_MATCH));
        for f in &r.frames {
            assert_eq!(f.players.len(), 4, "every player in every frame");
            for p in &f.players {
                assert!(p.3.iter().all(|c| c.is_finite() && c.abs() < 100.0), "{:?}", p.3);
            }
        }
        let secs = (last.time_ms - r.frames[0].time_ms) as f64 / 1000.0;
        println!(
            "{} frames, {secs:.1} s, {} bytes ({:.1} KB a minute)\nreplay: {}",
            r.frames.len(),
            bytes.len(),
            bytes.len() as f64 / 1024.0 / (secs / 60.0),
            path.display()
        );
    }

    /// The holder's states stop: the others get the disc moved on at the
    /// hand's speed, stamped older than the holder's next real state; the
    /// holder gets none; nothing once the holder is heard again.
    #[test]
    fn a_held_disc_gap_is_filled_for_the_others() {
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_ORANGE)]);
        s.arena.phase = Phase::Playing;
        s.arena.server_disc = false;
        s.arena.granted = 0;
        s.arena.disc_owner = 0;
        for addr in &a {
            let p = s.peers.get_mut(addr).unwrap();
            p.generation = Some(0);
            p.stage = Stage::Joined;
            p.joined_at = Some(Instant::now() - SPAWN_WAIT_MAX - Duration::from_secs(1));
        }
        let held = |depth: i32, stamp: u32| {
            let mut d = disc_state(0, depth, stamp);
            d[25] = 2;
            d
        };
        let physics = |s: &Session, at: SocketAddr| s.peers[&at].t.queued_mailbox.iter().filter(|(ty, _, _)| *ty == PHYSICS).map(|(_, _, d)| d.clone()).collect::<Vec<_>>();
        // Moving 1 m/s toward +z: 10 mm in 10 ms.
        s.on_mailbox(a[0], PHYSICS, 7, &held(0, 1_000_000));
        s.on_mailbox(a[0], PHYSICS, 7, &held(10, 1_010_000));
        for addr in &a {
            s.peers.get_mut(addr).unwrap().t.queued_mailbox.clear();
        }
        // No gap yet: nothing extra.
        s.fill_disc_gap();
        assert!(physics(&s, a[1]).is_empty());
        // 60 ms without the holder's disc, though their pose still comes in.
        s.arena.disc_fill.as_mut().unwrap().at = Instant::now() - Duration::from_millis(60);
        s.peers.get_mut(&a[0]).unwrap().pose_at = Some(Instant::now() - Duration::from_millis(60));
        s.fill_disc_gap();
        assert!(physics(&s, a[1]).is_empty(), "the holder went quiet whole: the disc stays in the frozen hand");
        s.peers.get_mut(&a[0]).unwrap().pose_at = Some(Instant::now());
        s.fill_disc_gap();
        let got = physics(&s, a[1]);
        assert_eq!(got.len(), 1, "the other player gets a predicted disc");
        assert!(physics(&s, a[0]).is_empty(), "never the holder");
        let (_, _, _, depth) = msg::disc_transform(&got[0]).unwrap();
        assert!((60..=80).contains(&depth), "moved on ~60 mm: {depth}");
        let stamp = u32::from_le_bytes(got[0][8..12].try_into().unwrap());
        assert!(stamp > 1_010_000 && stamp < 1_010_000 + 60_000, "older than the holder's next real state: {stamp}");
        // Again within FILL_EVERY: nothing.
        s.fill_disc_gap();
        assert_eq!(physics(&s, a[1]).len(), 1);
        // The holder is heard again: filling stops.
        s.on_mailbox(a[0], PHYSICS, 7, &held(70, 1_070_000));
        s.peers.get_mut(&a[1]).unwrap().t.queued_mailbox.clear();
        s.fill_disc_gap();
        assert!(physics(&s, a[1]).is_empty());
    }

    fn smooth_arena() -> (Session, Vec<SocketAddr>) {
        let (mut s, a) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_ORANGE), (2, TEAM_ORANGE)]);
        s.arena.phase = Phase::Playing;
        s.arena.server_disc = false;
        s.arena.granted = 0;
        s.arena.disc_owner = 0;
        for addr in &a {
            let p = s.peers.get_mut(addr).unwrap();
            p.generation = Some(0);
            p.stage = Stage::Joined;
            p.joined_at = Some(Instant::now() - SPAWN_WAIT_MAX - Duration::from_secs(1));
        }
        (s, a)
    }

    fn queued(s: &Session, at: SocketAddr, ty: u64) -> Vec<Vec<u8>> {
        s.peers[&at].t.queued_mailbox.iter().filter(|(t, _, _)| *t == ty).map(|(_, _, d)| d.clone()).collect()
    }

    fn clear_queues(s: &mut Session, a: &[SocketAddr]) {
        for addr in a {
            s.peers.get_mut(addr).unwrap().t.queued_mailbox.clear();
        }
    }

    /// The thrower's states stop while the disc flies: the others get it
    /// flown on in the server's physics at its velocity, stamped older than
    /// the thrower's next real state; the thrower gets none; it stops when
    /// the thrower is heard again or someone else has the disc.
    #[test]
    fn a_thrown_disc_gap_is_flown_on_for_the_others() {
        let (mut s, a) = smooth_arena();
        // Thrown from the middle at 10 m/s toward +z (open air there).
        let mut d: [u8; 64] = disc_state(0, 0, 1_000_000).try_into().unwrap();
        d[25] = 0;
        msg::write_disc_velocity(&mut d, [0.0, 0.0, 10.0]);
        s.on_mailbox(a[0], PHYSICS, 7, &d);
        clear_queues(&mut s, &a);
        s.fill_flight_gap();
        assert!(queued(&s, a[1], PHYSICS).is_empty(), "no gap yet");
        s.arena.flight_fill.as_mut().unwrap().at = Instant::now() - Duration::from_millis(60);
        s.fill_flight_gap();
        let got = queued(&s, a[1], PHYSICS);
        assert_eq!(got.len(), 1, "the others get the disc flown on");
        assert!(queued(&s, a[0], PHYSICS).is_empty(), "never the thrower");
        let (_, x, _, depth) = msg::disc_transform(&got[0]).unwrap();
        assert!((590..=640).contains(&depth) && x == 0, "~600 mm on in 60 ms: {depth}");
        assert_eq!(msg::disc_velocity(&got[0]), Some([0.0, 0.0, 10.0]));
        let stamp = u32::from_le_bytes(got[0][8..12].try_into().unwrap());
        assert!(stamp > 1_000_000 && stamp < 1_060_000, "older than the thrower's next: {stamp}");
        // Someone caught it: no more filling.
        s.arena.granted = 1;
        clear_queues(&mut s, &a);
        s.arena.flight_fill.as_mut().unwrap().sent_at = None;
        s.fill_flight_gap();
        assert!(queued(&s, a[1], PHYSICS).is_empty() && s.arena.flight_fill.is_none());
    }

    /// Each forwarded disc state goes out once more with the next frame, to
    /// everyone but its sender; not when a newer one came in meanwhile.
    #[test]
    fn the_disc_state_is_sent_twice() {
        let (mut s, a) = smooth_arena();
        let mut d: [u8; 64] = disc_state(0, 100, 1_000_000).try_into().unwrap();
        d[25] = 0;
        s.on_mailbox(a[0], PHYSICS, 7, &d);
        clear_queues(&mut s, &a);
        s.echo_disc();
        assert!(queued(&s, a[1], PHYSICS).is_empty(), "not in the frame it came in");
        s.frame += 1;
        s.echo_disc();
        assert_eq!(queued(&s, a[1], PHYSICS).len(), 1);
        assert_eq!(queued(&s, a[2], PHYSICS).len(), 1);
        assert!(queued(&s, a[0], PHYSICS).is_empty(), "not to the thrower");
        let (_, _, _, depth) = msg::disc_transform(&queued(&s, a[1], PHYSICS)[0]).unwrap();
        assert_eq!(depth, 100, "the same state");
        clear_queues(&mut s, &a);
        s.frame += 1;
        s.echo_disc();
        assert!(queued(&s, a[1], PHYSICS).is_empty(), "once only");
    }

    /// A player the server has had to resend to gets the others' latest
    /// body states once more each frame; a clean link doesn't.
    #[test]
    fn lossy_links_get_body_states_twice() {
        let (mut s, a) = smooth_arena();
        s.peers.get_mut(&a[1]).unwrap().t.stats.resends = 3;
        let mut body = [0u8; 64];
        body[4..8].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        s.relay_mailbox(a[0], PHYSICS, 9, &body);
        clear_queues(&mut s, &a);
        s.frame += 1;
        s.echo_bodies();
        assert_eq!(queued(&s, a[1], PHYSICS), vec![body.to_vec()], "the lossy link gets it again");
        assert!(queued(&s, a[2], PHYSICS).is_empty(), "a clean link doesn't");
        assert!(queued(&s, a[0], PHYSICS).is_empty(), "nor its sender");
        clear_queues(&mut s, &a);
        s.frame += 1;
        s.echo_bodies();
        assert!(queued(&s, a[1], PHYSICS).is_empty(), "once per state");
    }

    /// A held disc filled while the holder's pose still comes in stays where
    /// it sat in their hand, wherever the hand has moved.
    /// A pose packet of one byte, for the pacing tests.
    fn pose_packet(b: u8) -> Vec<DecodedMessage> {
        vec![DecodedMessage { size_bytes: 1, type_: PLAYER_STATE, mailbox: 7, data: vec![b] }]
    }

    /// A clump of state frames from one player goes on spaced at
    /// `PACE_FRACTION` of their usual frame gap, in order; a steady one is
    /// never held.
    #[test]
    fn a_clump_of_state_frames_goes_out_spaced() {
        let (mut s, a) = smooth_arena();
        let ms = Duration::from_millis;
        s.peers.get_mut(&a[0]).unwrap().pose_gaps = [10_000; POSE_GAPS].into();
        let first = Instant::now();
        s.pace_mailbox(a[0], pose_packet(1), first);
        s.pace_mailbox(a[0], pose_packet(2), first);
        s.pace_mailbox(a[0], pose_packet(3), first);
        let near = |t: Instant, want: u64| (t - first).abs_diff(ms(want)) < Duration::from_micros(10);
        let p = &s.peers[&a[0]];
        assert_eq!(p.paced.len(), 2, "the first went at once, two wait");
        assert!(near(p.paced[0].at, 8) && near(p.paced[1].at, 16));
        assert!(near(s.next_deadline(first).unwrap(), 8));
        // A ping echo behind them keeps its place, and adds no wait.
        let echo = vec![DecodedMessage { size_bytes: 1, type_: CLIENT_PING_RESPONSE, mailbox: 7, data: vec![0] }];
        s.pace_mailbox(a[0], echo, first);
        assert_eq!(s.peers[&a[0]].paced[2].at, s.peers[&a[0]].paced[1].at);
        s.release_paced(first + ms(9));
        assert_eq!(s.peers[&a[0]].paced.len(), 2);
        s.release_paced(first + ms(17));
        assert!(s.peers[&a[0]].paced.is_empty());
        // Steady: 4 ms after the last went (over 30% of the gap, under 80%),
        // nothing waits.
        s.pace_mailbox(a[0], pose_packet(4), first + ms(21));
        assert!(s.peers[&a[0]].paced.is_empty());
    }

    /// A block, a pull on someone and their end each go to everyone the
    /// moment they arrive, also from the middle of a clump; the same pose
    /// again waits for the server frame.
    #[test]
    fn blocks_and_pulls_go_out_at_once() {
        let (mut s, a) = smooth_arena();
        s.peers.get_mut(&a[0]).unwrap().pose_gaps = [10_000; POSE_GAPS].into();
        let pose = |flags: u32, holds: u16| {
            let mut d = [0u8; 64];
            let v = (u128::from(flags) | u128::from(holds) << 28 | 0xffff_ffffu128 << 60) << (ACT_AT % 8);
            d[ACT_AT / 8..ACT_AT / 8 + 16].copy_from_slice(&v.to_le_bytes());
            vec![DecodedMessage { size_bytes: 64, type_: PLAYER_STATE, mailbox: 7, data: d.to_vec() }]
        };
        let others = s.peers.iter().filter(|(x, p)| **x != a[0] && p.stage == Stage::Joined && p.spawned()).count();
        assert!(others > 0);
        let now = Instant::now();
        s.pace_mailbox(a[0], pose(0, 0xffff), now);
        s.flush();
        // Head block on, off, a hand on player 1, on player 2, off again: all
        // in one clump, with nothing in between.
        for (flags, holds) in [(1 << 12, 0xffff), (0, 0xffff), (0, 1), (0, 2), (0, 0xffff)] {
            s.pace_mailbox(a[0], pose(flags, holds), now);
            s.udp_out.clear();
            s.pace_mailbox(a[0], pose(flags, holds), now);
            assert!(s.udp_out.is_empty(), "nothing new: not sent by itself");
            assert_eq!(s.peers[&a[0]].paced.len(), 1, "and paced");
            let next = pose(flags ^ 1 << 13, holds);
            s.pace_mailbox(a[0], next, now);
            assert!(s.peers[&a[0]].paced.is_empty(), "what waited went first");
            let mut to: Vec<SocketAddr> = s.udp_out.iter().map(|(x, _)| *x).collect();
            to.sort();
            to.dedup();
            assert_eq!(to.len(), others, "everyone has it now");
        }
    }

    /// The first state of a disc just caught (a save, a steal) goes to
    /// everyone at once; those after it go with the server frame.
    #[test]
    fn a_catch_goes_out_at_once() {
        let (mut s, a) = smooth_arena();
        let mut held = disc_state(0, 0, 1000);
        held[25] = 2;
        s.udp_out.clear();
        s.on_mailbox(a[0], PHYSICS, 1, &held);
        assert_eq!(s.udp_out.len(), 2, "both others have the catch");
        s.on_mailbox(a[0], PHYSICS, 1, &held);
        assert_eq!(s.udp_out.len(), 2, "still held: with the frame");
        s.arena.disc_resets += 1;
        s.on_mailbox(a[0], PHYSICS, 1, &held);
        assert_eq!(s.udp_out.len(), 4, "taken again: at once");
    }

    /// Triggers, thumbs and movement flags are not acts.
    #[test]
    fn only_acts_count_as_acts() {
        let with = |bit: usize| {
            let mut d = [0u8; 64];
            d[(ACT_AT + bit) / 8] |= 1 << ((ACT_AT + bit) % 8);
            pose_act(&d).expect("64 bytes") != 0
        };
        let acts: Vec<usize> = (0..100).filter(|b| with(*b)).collect();
        assert_eq!(acts, [0, 3, 5, 6, 7, 12, 13, 14].into_iter().chain(28..92).collect::<Vec<_>>());
        assert!(pose_act(&[0; 48]).is_none());
    }

    /// Frames held past `PACE_MAX` all go at once, in order.
    #[test]
    fn paced_frames_far_behind_go_at_once() {
        let (mut s, a) = smooth_arena();
        s.peers.get_mut(&a[0]).unwrap().pose_gaps = [10_000; POSE_GAPS].into();
        let now = Instant::now();
        for b in 0..14 {
            s.pace_mailbox(a[0], pose_packet(b), now);
        }
        let p = &s.peers[&a[0]];
        assert!(p.paced.len() <= 13);
        assert!(p.paced.back().is_none_or(|f| f.at - now <= PACE_MAX));
    }

    /// A game's two packets a frame (ping echo, then body and pose 1.5 ms
    /// later, as recorded) are not a clump: nothing of a steady player waits,
    /// at any headset or desktop frame rate. Blocks and punches showed up to
    /// 0.1 s late for everyone else.
    #[test]
    fn a_games_two_packets_a_frame_are_never_held() {
        for frame_us in [8_333u64, 11_111, 13_889, 16_667, 22_222] {
            let (mut s, a) = smooth_arena();
            let t0 = Instant::now();
            for f in 0..300u64 {
                let at = t0 + Duration::from_micros(f * frame_us);
                let echo = vec![DecodedMessage { size_bytes: 1, type_: CLIENT_PING_RESPONSE, mailbox: 7, data: vec![0] }];
                for (now, msgs) in [(at, echo), (at + Duration::from_micros(1_500), pose_packet(f as u8))] {
                    s.release_paced(now);
                    s.pace_mailbox(a[0], msgs, now);
                    assert!(s.peers[&a[0]].paced.is_empty(), "held at frame {f}, {frame_us} us a frame");
                }
            }
            assert_eq!(s.peers[&a[0]].pose_gaps.len(), POSE_GAPS);
        }
    }

    /// A player whose game sends the same pose again (its own frame
    /// stalled) is counted, apart from the header (the stamp moves on).
    #[test]
    fn repeated_poses_are_counted() {
        let (mut s, a) = smooth_arena();
        let mut pose = super::super::replay::tests::pose_with_hands([-0.3, -0.4, 0.1], [0.3, -0.4, 0.1]);
        s.on_mailbox(a[0], PLAYER_STATE, 3, &pose);
        pose[8] = pose[8].wrapping_add(1); // a new stamp, the same pose
        s.on_mailbox(a[0], PLAYER_STATE, 3, &pose);
        let moved = super::super::replay::tests::pose_with_hands([-0.2, -0.4, 0.1], [0.3, -0.4, 0.1]);
        s.on_mailbox(a[0], PLAYER_STATE, 3, &moved);
        let p = &s.peers[&a[0]];
        assert_eq!((p.poses, p.poses_same), (3, 1));
        assert!((same_pct(p.poses_same, p.poses) - 33.3).abs() < 0.1);
    }

    #[test]
    fn a_filled_held_disc_stays_in_the_hand() {
        let (mut s, a) = smooth_arena();
        let body = |x: f32| {
            let mut d = [0u8; 64];
            d[4..8].copy_from_slice(&super::super::gear::BODY_OBJECT);
            super::super::replay::encode_body(&mut d, [x, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0], [0.0; 3]);
            d.to_vec()
        };
        let pose = super::super::replay::tests::pose_with_hands([-0.3, -0.4, 0.1], [0.3, -0.4, 0.1]);
        s.on_mailbox(a[0], PHYSICS, 3, &body(0.0));
        s.on_mailbox(a[0], PLAYER_STATE, 3, &pose);
        // The disc 5 cm in front of the right hand (0.3, 0.6, 0.1).
        let mut d: [u8; 64] = disc_state(0, 150, 1_000_000).try_into().unwrap();
        msg::write_disc_transform(&mut d, 300, 600, 150);
        d[25] = 2;
        s.on_mailbox(a[0], PHYSICS, 7, &d);
        assert!(s.arena.disc_fill.as_ref().unwrap().grip.is_some_and(|(right, _)| right), "the right hand");
        // The holder walks 2 m along x; their disc states don't come.
        s.on_mailbox(a[0], PHYSICS, 3, &body(2.0));
        s.on_mailbox(a[0], PLAYER_STATE, 3, &pose);
        s.arena.disc_fill.as_mut().unwrap().at = Instant::now() - Duration::from_millis(60);
        clear_queues(&mut s, &a);
        s.fill_disc_gap();
        let got = queued(&s, a[1], PHYSICS);
        assert_eq!(got.len(), 1);
        let (_, x, y, z) = msg::disc_transform(&got[0]).unwrap();
        assert!((x - 2300).abs() <= 2 && (y - 600).abs() <= 2 && (z - 150).abs() <= 2, "in the moved hand: {x} {y} {z}");
    }

    /// After a centre launch the first grab is a joust only in the middle
    /// of the map: one in a team's half is not, and plays no joust call.
    #[test]
    fn a_joust_is_only_won_in_the_middle() {
        for (depth, joust) in [(500, true), (-20_000, false), (15_000, false)] {
            let (mut s, a) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_ORANGE)]);
            s.arena.phase = Phase::Playing;
            s.arena.play_began = Some(Instant::now());
            s.arena.joust_open = true;
            s.arena.last_disc = Some((0, 0, depth));
            s.peers.get_mut(&a[0]).unwrap().generation = Some(0);
            grab(&mut s, a[0], 0, 1, 0, u32::MAX, true);
            assert_eq!(s.peers[&a[0]].extra.jousts_won, u32::from(joust), "grab at {depth} mm");
            assert!(!s.arena.joust_open, "the first grab closes it either way");
        }
    }

    /// The announcer: a line due while another just went out waits for it
    /// (no cutting off); the same line twice within `REPEAT_S` goes once;
    /// a pick prefers lines not said lately.
    #[test]
    fn the_announcer_never_talks_over_himself_or_repeats() {
        use super::super::announcer as an;
        let (mut s, _) = arena_with(&[(0, TEAM_BLUE), (1, TEAM_ORANGE)]);
        let hz = frame_hz();
        let (x, y) = (an::SAVE[0], an::SAVE[1]);
        let t0 = s.arena.tick + 1;
        for c in [x, y, x] {
            s.arena.at(t0, Act::Event(c, MOD_ANNOUNCER, FILTER_ALL_ALT));
        }
        let mut sent = Vec::new();
        for _ in 0..(10 * hz) {
            let before = s.arena.last_said;
            s.arena_rules();
            if s.arena.last_said != before {
                let f = s.arena.last_said.unwrap();
                sent.push((f, s.arena.said.iter().find(|e| e.1 == f).unwrap().0));
            }
        }
        assert_eq!(sent.len(), 2, "x, then y; x again was said lately: {sent:?}");
        assert_eq!(sent[0].1, x);
        assert_eq!(sent[1].1, y);
        assert!(sent[1].0 - sent[0].0 >= (an::LINE_GAP_S * hz as f32) as u64, "y waited for x");
        // Picks go to lines not said lately.
        for _ in 0..50 {
            assert_ne!(s.arena.fresh(|| an::pick(&an::SAVE[..3])), x);
        }
        // Past REPEAT_S, x may go again.
        s.arena.tick += (an::REPEAT_S * hz as f32) as u64;
        assert!(!s.arena.said_lately(x, s.arena.tick));
    }

    /// After a goal the disc stays on its pin: a game still flying its own
    /// copy (its disc count not behind the server's) is sent a count past
    /// its own, so it snaps back; one already on the pin changes nothing.
    #[test]
    fn a_scored_disc_never_moves_in_the_goal() {
        let (mut s, shooter, _) = shot_on_goal(40, 40);
        s.on_mailbox(shooter, PHYSICS, 7, &disc_state(0, 37_000, 1_011_000));
        let pin = s.arena.frozen.expect("a goal");
        let mut on_pin = disc_state(0, pin.2, 1_012_000);
        msg::write_disc_transform((&mut on_pin[..]).try_into().unwrap(), pin.0, pin.1, pin.2);
        let count = s.arena.disc_resets;
        on_pin[24] = count as u8;
        s.on_mailbox(shooter, PHYSICS, 8, &on_pin);
        assert_eq!((s.arena.disc_resets, s.arena.frozen), (count, Some(pin)), "on the pin: nothing to do");
        // Their game has the disc moving on in the goal, at the same count.
        let mut drifting = disc_state(0, pin.2 + 800, 1_013_000);
        drifting[24] = count as u8;
        s.on_mailbox(shooter, PHYSICS, 9, &drifting);
        assert_eq!(s.arena.frozen, Some(pin), "the pin never moves");
        assert!(resets_ahead(s.arena.disc_resets, count), "the count went past theirs");
        let bumped = s.arena.disc_resets;
        s.on_mailbox(shooter, PHYSICS, 10, &drifting);
        assert_eq!(s.arena.disc_resets, bumped, "not again at once");
    }

    /// 2-pointers off: a zone 0 goal (here, no throw seen: a dunk) doesn't
    /// count and the disc goes on. With a close zone worth 1 it scores 1.
    #[test]
    fn two_pointers_off_and_a_close_zone() {
        use super::super::balance::Scoring;
        let (mut s, shooter, _) = shot_on_goal(40, 40);
        s.scoring_for_test = Some(Scoring { two_pointers: false, ..Scoring::default() });
        s.on_mailbox(shooter, PHYSICS, 7, &disc_state(0, 37_000, 1_011_000));
        assert!(s.arena.frozen.is_none(), "not a goal: it goes on through");
        assert_eq!((s.arena.blue, s.arena.red), (0, 0));

        let (mut s, shooter, _) = shot_on_goal(40, 40);
        s.scoring_for_test = Some(Scoring { two_pointers: false, close_points: 1, close_m: 3.0, ..Scoring::default() });
        s.on_mailbox(shooter, PHYSICS, 7, &disc_state(0, 37_000, 1_011_000));
        assert!(s.arena.frozen.is_some(), "a close goal counts");
        assert_eq!(s.arena.blue, 1, "worth 1");

        let (mut s, shooter, _) = shot_on_goal(40, 40);
        s.on_mailbox(shooter, PHYSICS, 7, &disc_state(0, 37_000, 1_011_000));
        assert_eq!(s.arena.blue, 2, "stock: a 2-pointer");
    }

    /// A low-ping goalie's save reaches the server before the high-ping
    /// shooter's states that put the disc in the goal. Those states are from
    /// before the save on the server's clock, so the goal stands, with a
    /// reset count that moves the goalie's client to the pinned disc too.
    #[test]
    fn a_shot_in_the_goal_before_the_save_scores() {
        let (mut s, shooter, goalie) = shot_on_goal(200, 40);
        goalie_grabs(&mut s, goalie, 1_000_000);
        let granted_count = s.arena.disc_resets;
        // Sent before the shooter heard of the save: the disc through the goal.
        s.on_mailbox(shooter, PHYSICS, 7, &disc_state(0, 37_000, 1_011_000));
        assert!(s.arena.frozen.is_some(), "the goal counted");
        assert!(s.arena.blue > 0);
        assert!(resets_ahead(s.arena.disc_resets, granted_count), "the goalie's client snaps to the pinned disc");
        assert!(s.arena.takeover.is_none());
    }

    /// A shot whose thrower's game goes before the disc is in: `gone` leaves
    /// the match, else it only goes silent. The server flies the disc on, for
    /// up to 2 s of its flight.
    fn abandoned_shot(gone: bool, from: [i32; 3], v: [f32; 3]) -> (Session, SocketAddr) {
        let (mut s, shooter, _) = shot_on_goal(40, 40);
        let mut thrown = disc_state(0, from[2], 1_011_000);
        let d: &mut [u8; 64] = (&mut thrown[..]).try_into().unwrap();
        msg::write_disc_transform(d, from[0], from[1], from[2]);
        msg::write_disc_velocity(d, v);
        s.on_mailbox(shooter, PHYSICS, 7, &thrown);
        assert!(s.arena.frozen.is_none(), "still in front of the goal");
        if gone {
            s.drop_peer(shooter, None);
        } else {
            s.arena.disc_heard = Instant::now() - DISC_SILENCE - Duration::from_millis(10);
        }
        for _ in 0..200 {
            s.arena_rules();
            if s.arena.frozen.is_some() {
                break;
            }
            s.arena.sim_at = Instant::now() - Duration::from_millis(10);
        }
        (s, shooter)
    }

    /// The thrower's game goes silent, or they leave, with their shot on its
    /// way in: the server flies the disc into the goal, and it counts there
    /// as any goal does. It used to go in uncounted and drift about in the net
    /// with play going on and no relaunch.
    #[test]
    fn a_shot_the_server_flies_in_scores() {
        for gone in [false, true] {
            let (s, _) = abandoned_shot(gone, [0, 0, 34_500], [0.0, 0.0, 12.0]);
            assert!(s.arena.frozen.is_some(), "gone {gone}: no goal, the disc is at {:?}, still moving {}", s.arena.parked, s.arena.sim.is_some());
            assert!((s.arena.frozen.unwrap().2 - 36_000).abs() <= 5, "pinned where it went in: {:?}", s.arena.frozen);
            assert_eq!((s.arena.blue, s.arena.red), (2, 0), "gone {gone}");
            assert_eq!(s.arena.phase, Phase::Goal);
            assert!(s.arena.schedule.iter().any(|(_, a)| matches!(a, Act::LaunchFx(Some(_)))), "the relaunch is on its way");
        }
    }

    /// A goal the server flew in is the thrower's while they are here (a
    /// quiet game); one who left is not named, nor anyone in their slot.
    #[test]
    fn a_flown_goal_is_the_throwers_if_they_are_still_here() {
        let (s, shooter) = abandoned_shot(false, [0, 0, 34_500], [0.0, 0.0, 12.0]);
        assert_eq!(s.peers[&shooter].stats.get(Stat::Goals), 1);
        let handle = s.arena.disc_owner;
        assert_eq!(handle, 0, "slot 0, generation 0");
        let (s, _) = abandoned_shot(true, [0, 0, 34_500], [0.0, 0.0, 12.0]);
        assert_eq!(s.arena.disc_owner, u32::MAX);
        assert!(s.peers.values().all(|p| p.stats.get(Stat::Goals) == 0));
        assert!(s.arena.tracker.credits.is_empty());
    }

    /// The server's flight scores only what a game's own would: not into the
    /// thrower's own goal (public), nor past the goal, nor once a player has
    /// taken the disc.
    #[test]
    fn a_flown_disc_scores_only_what_counts() {
        let (s, _) = abandoned_shot(false, [0, 0, -34_500], [0.0, 0.0, -12.0]);
        assert_eq!((s.arena.frozen, s.arena.blue, s.arena.red), (None, 0, 0), "an own goal");
        assert_eq!(s.arena.phase, Phase::Playing);
        let (s, _) = abandoned_shot(false, [6_000, 0, 34_500], [0.0, 0.0, 12.0]);
        assert_eq!((s.arena.frozen, s.arena.blue), (None, 0), "wide of it");
        let (mut s, shooter, goalie) = shot_on_goal(40, 40);
        let mut thrown = disc_state(0, 30_000, 1_011_000);
        msg::write_disc_velocity((&mut thrown[..]).try_into().unwrap(), [0.0, 0.0, 12.0]);
        s.on_mailbox(shooter, PHYSICS, 7, &thrown);
        s.drop_peer(shooter, None);
        s.arena_rules();
        assert!(s.arena.shot.is_some() && s.arena.sim.is_some(), "the server flies it");
        grab(&mut s, goalie, 1, 1, 1, u32::MAX, true);
        assert_eq!(s.arena.granted, 1);
        s.arena_rules();
        assert!(s.arena.shot.is_none(), "the goalie's now");
    }

    /// The goalie's ping is the higher one: the save was made before the
    /// disc reached the goal on the server's clock, so it stands and the
    /// shooter's late states are dropped as before.
    #[test]
    fn a_save_made_first_stands() {
        let (mut s, shooter, goalie) = shot_on_goal(40, 200);
        goalie_grabs(&mut s, goalie, 1_000_000);
        s.on_mailbox(shooter, PHYSICS, 7, &disc_state(0, 37_000, 1_011_000));
        assert!(s.arena.frozen.is_none(), "no goal");
        assert_eq!(s.arena.blue, 0);
        assert_eq!(s.arena.granted, 1);
        assert!(s.arena.takeover.is_none(), "a state from after the catch closes the window");
    }

    /// A state of the shooter's from before the save that misses the goal
    /// changes nothing: the goalie keeps the disc. Once the goalie's own disc
    /// is in, the shooter's states are only dropped.
    #[test]
    fn late_shooter_states_that_miss_leave_the_save() {
        let (mut s, shooter, goalie) = shot_on_goal(200, 40);
        goalie_grabs(&mut s, goalie, 1_000_000);
        let forwarded = s.arena.holder_state.clone();
        s.on_mailbox(shooter, PHYSICS, 7, &disc_state(0, 35_000, 1_011_000));
        assert!(s.arena.frozen.is_none());
        assert_eq!(s.arena.granted, 1);
        assert_eq!(s.arena.holder_state, forwarded, "not forwarded");
        assert!(s.arena.takeover.is_some(), "still within the window");
        s.on_mailbox(goalie, PHYSICS, 9, &disc_state(1, 35_200, 5_000_000));
        assert!(s.arena.takeover.is_none(), "the goalie's disc settles it");
        s.on_mailbox(shooter, PHYSICS, 7, &disc_state(0, 37_000, 1_022_000));
        assert!(s.arena.frozen.is_none(), "no goal after the goalie's disc is in");
    }
}

#[cfg(test)]
mod arena_profile_tests {
    use super::*;

    /// The arena update is what nakama's `ArenaStatistics` reads: each stat an
    /// `{op, val, cnt}`, the result, a game played.
    #[test]
    fn arena_profile_delta_has_natives_stat_shape() {
        let mut s = Stats::default();
        s.add(Stat::Goals, 2);
        s.add(Stat::Saves, 3);
        let d = arena_profile_delta(&s, true, std::cmp::Ordering::Greater);
        let a = &d["stats"]["arena"];
        assert_eq!(a["Goals"], serde_json::json!({"op": "add", "val": 2, "cnt": 1}));
        assert_eq!(a["HighestSaves"]["op"], "max");
        assert_eq!(a["ArenaWins"]["val"], 1);
        assert_eq!(a["GamesPlayed"]["val"], 1);
        assert!(a.get("Stuns").is_none(), "zeros left out");
        let lost = arena_profile_delta(&s, false, std::cmp::Ordering::Greater);
        assert_eq!(lost["stats"]["arena"]["ArenaLosses"]["val"], 1);
        let tie = arena_profile_delta(&s, false, std::cmp::Ordering::Equal);
        assert_eq!(tie["stats"]["arena"]["ArenaTies"]["val"], 1);
    }

    #[test]
    fn nakama_url_gets_the_save_loadout_feature() {
        assert_eq!(crate::upstream::with_features_for_test("ws://h/ws?a=1"), "ws://h/ws?a=1&features=save_loadout,server_mute,resume_match");
        assert_eq!(crate::upstream::with_features_for_test("ws://h/ws"), "ws://h/ws?features=save_loadout,server_mute,resume_match");
        assert_eq!(crate::upstream::with_features_for_test("ws://h/ws?features=x"), "ws://h/ws?features=x");
    }
}

#[cfg(test)]
mod arena_end_tests {
    use super::*;


    /// The holder leaves with the disc flying: the server takes it and flies
    /// it on from the holder's last state, at that state's velocity. A disc
    /// at rest is only held where it was.
    #[test]
    fn an_abandoned_disc_flies_on_in_the_server_physics() {
        let mut a = Arena::new(1, false);
        a.server_disc = false;
        a.last_disc = Some((1000, 2000, 3000));
        let mut last = captured().disc_physics;
        msg::write_disc_transform(&mut last, 1000, 2000, 3000);
        msg::write_disc_velocity(&mut last, [4.0, -1.5, 8.25]);
        a.holder_state = Some(last.to_vec());
        a.park_disc();
        assert!(a.server_disc);
        assert_eq!(a.parked, Some((1000, 2000, 3000)));
        assert_eq!(a.sim.map(|b| (b.p, b.v)), Some(([1.0, 2.0, 3.0], [4.0, -1.5, 8.25])));
        // Still: no simulation.
        let mut b = Arena::new(1, false);
        b.server_disc = false;
        b.last_disc = Some((5, 6, 7));
        b.holder_state = Some(captured().disc_physics.to_vec());
        b.park_disc();
        assert_eq!((b.parked, b.sim), (Some((5, 6, 7)), None));
    }

    #[test]
    fn disc_velocity_round_trips_in_32nds_of_a_metre_per_second() {
        let mut d = captured().disc_physics;
        assert_eq!(msg::disc_velocity(&d), Some([0.0; 3]), "the template is at rest");
        msg::write_disc_velocity(&mut d, [12.5, -3.03125, 47.0]);
        assert_eq!(msg::disc_velocity(&d), Some([12.5, -3.03125, 47.0]));
        assert_eq!(msg::disc_transform(&d), msg::disc_transform(&captured().disc_physics), "position untouched");
        msg::write_disc_velocity(&mut d, [100.0, -100.0, 0.0]);
        assert_eq!(msg::disc_velocity(&d), Some([79.96875, -48.0, 0.0]), "clamped to the field");
    }

    /// A goal's bump never moves the count backwards: with the server
    /// already past the last holder's count, holder + 1 would be behind what
    /// the other games hold, and they would keep their own disc, loose.
    #[test]
    fn a_goal_bump_never_goes_behind_the_server() {
        let mut a = Arena::new(1, false);
        a.disc_resets = 5;
        a.client_resets = Some(5);
        a.bump_resets();
        assert_eq!(a.disc_resets, 6, "native: holder + 1");
        a.disc_resets = 7;
        a.client_resets = Some(5);
        a.bump_resets();
        assert_eq!(a.disc_resets, 8, "past the server's own, not back to 6");
        // Across the wrap (0..=14).
        a.disc_resets = 1;
        a.client_resets = Some(13);
        a.bump_resets();
        assert_eq!(a.disc_resets, 2);
        a.disc_resets = 14;
        a.client_resets = Some(14);
        a.bump_resets();
        assert_eq!(a.disc_resets, 0);
    }

    /// Time up while a player's client flies the disc: the server pins it and
    /// moves the reset count on, so the holder's client snaps to the pin too.
    #[test]
    fn time_up_pin_moves_every_client_to_the_server_disc() {
        let mut a = Arena::new(1, false);
        a.server_disc = false;
        a.last_disc = Some((10, 20, 30));
        a.disc_owner = 3;
        let before = a.disc_resets;
        a.pin_disc();
        assert_eq!(a.frozen, Some((10, 20, 30)));
        assert!(a.server_disc);
        assert_ne!(a.disc_resets, before, "reset count moved past the holder's");
        assert_eq!(a.disc_owner, u32::MAX);
        // Already the server's (after a goal): no second bump.
        let r = a.disc_resets;
        a.pin_disc();
        assert_eq!(a.disc_resets, r);
    }

    /// Public, time up tied: sudden death. pre_sudden_death with the
    /// overtime call, a 2:00 clock, `sudden_death_active` on, then the launch;
    /// a scoreless one goes again through post_sudden_death; a goal ends it.
    /// Private, time up tied with OVERTIME on (native 2026-12-08): the same
    /// calls and relaunch as public, on a 2:00 clock. A scoreless overtime
    /// round goes again straight to sudden_death_new_round (no
    /// pre_sudden_death or draw), the overtime round var 1 then 2. With a
    /// round count of 2, the overtime goal's round win ends the match.
    #[test]
    fn private_tied_overtime_runs_a_clock_and_repeats() {
        let states = |a: &Arena| -> Vec<u64> { a.schedule.iter().filter_map(|(_, x)| match x { Act::State(s) => Some(*s), _ => None }).collect() };
        let ot_round = |a: &Arena| a.schedule.iter().find_map(|(t, x)| match x { Act::Var(k, Val::Lo32(n)) if *k == VAR_OT_ROUND => Some((*t, *n)), _ => None });
        let mut a = Arena::new(1, true);
        a.total_rounds = 2;
        a.start_sudden_death(1000);
        assert!(a.overtime);
        assert_eq!(a.clock, 120.0);
        assert_eq!(&states(&a)[..5], &[ST_MATCH_END[0], ST_PRE_SUDDEN_DEATH[0], ST_PRE_SUDDEN_DEATH[1], ST_SD_NEW_ROUND[0], ST_SD_NEW_ROUND[1]]);
        assert_eq!(ot_round(&a), Some((1003, 1)));
        assert!(a.schedule.iter().any(|(_, x)| matches!(x, Act::Event(s, _, _) if *s == EV_ROUND_RESTART)));
        assert!(a.schedule.iter().any(|(_, x)| matches!(x, Act::State(s) if *s == ST_PRE_LAUNCH_ENTER)));
        a.clock = 0.0;
        a.start_sudden_death(50_000);
        assert_eq!(a.clock, 120.0);
        assert_eq!(&states(&a)[..3], &[ST_MATCH_END[0], ST_SD_NEW_ROUND[0], ST_SD_NEW_ROUND[1]]);
        assert_eq!(ot_round(&a), Some((50_001, 2)));
        assert!(a.schedule.iter().any(|(t, x)| *t == 50_000 && matches!(x, Act::Event(s, _, _) if *s == EV_SD_CALLED)));
        assert!(!a.schedule.iter().any(|(_, x)| matches!(x, Act::Event(s, _, _) if *s == EV_SD_ENTER)));
        a.red = 2;
        a.end_round(90_000, false);
        assert_eq!(a.phase, Phase::Over, "one round of two won ends it");
        assert!(a.schedule.iter().any(|(_, x)| matches!(x, Act::Var(k, Val::Lo32(0)) if *k == VAR_OT_ROUND)));
    }

    /// Time up with the disc out of the goals: it stays free (grabs and the
    /// holder's states go on); after a goal it stays pinned in the goal.
    #[test]
    fn time_up_leaves_the_disc_free_unless_it_is_in_a_goal() {
        let mut a = Arena::new(1, false);
        a.server_disc = false;
        a.last_disc = Some((10, 20, 30));
        a.disc_owner = 3;
        a.end_match(1000);
        assert!(a.disc_loose && a.disc_free());
        assert_eq!(a.frozen, None);
        assert!(!a.server_disc, "the holder keeps simulating it");
        let mut b = Arena::new(1, false);
        b.frozen = Some((0, 0, 36_000));
        b.end_match(1000);
        assert!(!b.disc_loose && !b.disc_free());
        assert!(b.server_disc);
    }

    /// The match ends with the server holding the disc on orange's spawn
    /// (after a blue goal): it stays there, not on the middle spawn the
    /// match end's flag names.
    #[test]
    fn match_end_leaves_a_held_disc_where_it_is() {
        let mut a = Arena::new(1, false);
        a.server_disc = true;
        a.set_flag(VAR_DISC_SPAWN, 0);
        let before = a.server_disc_pos();
        a.end_match(1000);
        a.set_flag(VAR_DISC_SPAWN, 2);
        assert_eq!(a.server_disc_pos(), before);
        assert_ne!(before, disc_spawn_pos(2));
    }

    /// Our own calls: stuns call a punch line 0.5 s later, four within 6 s a
    /// rampage (then quiet); lesser calls give way to one another; a shot
    /// on goal nothing answered gets a miss call, a save cancels it.
    #[test]
    fn own_calls_punch_rampage_and_misses() {
        use super::super::announcer as an;
        let said = |a: &Arena| -> Vec<(u64, u64)> {
            a.schedule.iter().filter_map(|(t, x)| match x { Act::Event(s, m, _) if *m == MOD_ANNOUNCER => Some((*t, *s)), _ => None }).collect()
        };
        let in_table = |t: &[an::Cue], c: u64| t.iter().any(|x| x.symbol() == c);
        let hz = frame_hz() as u64;
        let mut a = Arena::new(1, false);
        a.phase = Phase::Playing;
        a.tick = 1000;
        a.announce_stun();
        let s = said(&a);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].0, 1000 + hz / 2);
        assert!(in_table(&an::PUNCH, s[0].1) || s[0].1 == an::PUNCH_RARE.symbol());
        a.tick += hz / 2;
        a.announce_stun();
        assert_eq!(said(&a).len(), 1, "a second punch call gives way");
        a.tick += hz;
        a.announce_stun();
        a.tick += hz;
        a.announce_stun();
        let s = said(&a);
        assert_eq!(s.len(), 2);
        assert!(in_table(&an::RAMPAGE, s[1].1), "the fourth stun in 6 s");
        a.tick += hz * 5;
        a.announce_stun();
        assert_eq!(said(&a).len(), 2, "quiet after a rampage");

        // Punch calls: one per `PUNCH_COOLDOWN_S`, however many stuns.
        let mut a = Arena::new(1, false);
        a.phase = Phase::Playing;
        a.tick = 1000;
        a.announce_stun();
        for _ in 0..2 {
            a.tick += hz * 5;
            a.announce_stun();
        }
        assert_eq!(said(&a).len(), 1, "stuns 5 and 10 s later are not called");
        a.tick = 1000 + (an::PUNCH_COOLDOWN_S * hz as f32) as u64;
        a.announce_stun();
        assert_eq!(said(&a).len(), 2, "called again once the cooldown is over");

        // Not in play: no lesser calls.
        let mut a = Arena::new(1, false);
        a.tick = 1000;
        a.announce_stun();
        assert!(said(&a).is_empty());

        // A shot: due 3.5 s on unless a save answers it.
        let mut a = Arena::new(1, false);
        a.phase = Phase::Playing;
        a.tick = 1000;
        a.announce_stat(Stat::ShotsOnGoal, TEAM_BLUE);
        assert_eq!(a.shot_due, Some(1000 + (an::SHOT_WAIT_S * hz as f32) as u64));
        a.announce_stat(Stat::Saves, TEAM_ORANGE);
        assert_eq!(a.shot_due, None);
    }

    /// Saves, interceptions and steals get native's calls, with its delays
    /// and the interceptor's team's table (mp_announcer_server_state).
    #[test]
    fn stat_calls_follow_the_stock_announcer() {
        use super::super::announcer as an;
        let said = |a: &Arena| -> Vec<(u64, u64)> {
            a.schedule.iter().filter_map(|(t, x)| match x { Act::Event(s, m, _) if *m == MOD_ANNOUNCER => Some((*t, *s)), _ => None }).collect()
        };
        let now = |a: &Arena| -> Vec<u64> { a.soon.iter().filter_map(|x| match x { Act::Event(s, m, _) if *m == MOD_ANNOUNCER => Some(*s), _ => None }).collect() };
        let later = (an::CALL_DELAY_S * frame_hz() as f32).round() as u64;
        let mut a = Arena::new(1, false);
        a.tick = 100;
        a.announce_stat(Stat::Saves, TEAM_BLUE);
        let save = now(&a)[0];
        assert!((an::SAVE.contains(&save) || save == an::SAVE_EXTRA[0].symbol()) && a.schedule.is_empty());

        let mut a = Arena::new(1, false);
        a.tick = 100;
        a.announce_stat(Stat::Interceptions, TEAM_ORANGE);
        let s = said(&a);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].0, 100 + later);
        assert!(an::INTERCEPTION_ORANGE.contains(&s[0].1));
        a.schedule.clear();
        for _ in 0..100 {
            a.announce_stat(Stat::Interceptions, TEAM_BLUE);
        }
        assert!(said(&a).iter().all(|(_, c)| an::INTERCEPTION_BLUE.contains(c)));
        assert!(!said(&a).iter().any(|(_, c)| *c == an::INTERCEPTION_ORANGE[4]), "no red call for blue");

        let mut a = Arena::new(1, false);
        a.tick = 100;
        a.announce_stat(Stat::Steals, TEAM_BLUE);
        assert_eq!(now(&a), vec![an::STEAL_SOUND]);
        let s = said(&a);
        assert_eq!(s[0].0, 100 + later);
        assert!(an::STEAL.contains(&s[0].1));

        let mut a = Arena::new(1, false);
        a.announce_stat(Stat::Passes, TEAM_BLUE);
        a.announce_stat(Stat::Interceptions, TEAM_SPECTATOR);
        assert!(said(&a).is_empty() && now(&a).is_empty());
    }

    /// A long pass gets a pass line, then none for `PASS_COOLDOWN_S`.
    #[test]
    fn pass_calls_are_spaced_out() {
        use super::super::announcer as an;
        let pass: Vec<u64> = an::PASS.iter().map(|c| c.symbol()).collect();
        let calls = |a: &Arena| a.schedule.iter().filter(|(_, x)| matches!(x, Act::Event(s, m, _) if *m == MOD_ANNOUNCER && pass.contains(s))).count();
        let hz = frame_hz();
        let mut a = Arena::new(1, false);
        a.phase = Phase::Playing;
        a.tick = 100;
        a.announce_pass();
        assert_eq!(calls(&a), 1);
        a.tick += 5 * hz;
        a.announce_pass();
        assert_eq!(calls(&a), 1, "too soon after the last pass line");
        a.tick += 8 * hz;
        a.announce_pass();
        assert_eq!(calls(&a), 2);
    }

    /// Public, time up tied: native's sudden death (captures/netrec-pub-ot-20261119).
    #[test]
    fn tied_time_up_goes_to_repeating_sudden_death() {
        let states = |a: &Arena| -> Vec<u64> { a.schedule.iter().filter_map(|(_, x)| match x { Act::State(s) => Some(*s), _ => None }).collect() };
        let said = |a: &Arena| -> Vec<(u64, u64)> { a.schedule.iter().filter_map(|(t, x)| match x { Act::Event(s, m, _) if *m == MOD_ANNOUNCER => Some((*t, *s)), _ => None }).collect() };
        let at = |a: &Arena, want: &dyn Fn(&Act) -> bool| a.schedule.iter().find(|(_, x)| want(x)).map(|(t, _)| *t).expect("scheduled");
        let draws: Vec<u64> = ["A", "B", "C", "D", "E", "F"].iter().map(|v| crate::sns::symbol(&format!("MP_ANNOUNCER_0100{v}_DRAW"))).collect();
        let hz = frame_hz();
        let mut a = Arena::new(1, false);
        a.blue = 4;
        a.red = 4;
        a.start_sudden_death(1000);
        assert!(a.overtime);
        assert_eq!(a.clock, 120.0);
        let st = states(&a);
        assert_eq!(&st[..5], &[ST_MATCH_END[0], ST_PRE_SUDDEN_DEATH[0], ST_PRE_SUDDEN_DEATH[1], ST_SD_NEW_ROUND[0], ST_SD_NEW_ROUND[1]]);
        assert!(st.contains(&ST_GOAL[6]) && st.contains(&ST_PRE_LAUNCH_ENTER) && st.contains(&ST_PLAYING));
        // The draw two frames in (native 2026-12-09), "overtime round 1" at pre_launch.
        let s = said(&a);
        assert!(s.iter().any(|&(t, x)| t == 1002 && draws.contains(&x)));
        let pre = at(&a, &|x| matches!(x, Act::State(s) if *s == ST_PRE_LAUNCH_ENTER));
        assert!(s.contains(&(pre, crate::sns::symbol("MP_ANNOUNCER_OT_ROUND_1"))));
        // 5 s in sudden_death_new_round, then the walk; pre_launch 4.5 s on.
        let restart = at(&a, &|x| matches!(x, Act::Event(s, _, _) if *s == EV_ROUND_RESTART));
        assert_eq!(restart, 1004 + 5 * hz);
        assert_eq!(pre, restart + 2 + (HOLD_SECS * hz as f32) as u64);
        assert_eq!(at(&a, &|x| matches!(x, Act::State(s) if *s == ST_ROUND_START)), pre + hz);
        // Scoreless: again, "overtime round 2".
        a.start_sudden_death(50_000);
        assert_eq!(a.clock, 120.0);
        assert!(said(&a).iter().any(|&(_, x)| x == crate::sns::symbol("MP_ANNOUNCER_OT_ROUND_2")));
        // A goal decides it: post_sudden_death, then match over.
        a.blue = 6;
        a.end_round(90_000, false);
        assert_eq!(a.phase, Phase::Over);
        assert!(!a.overtime);
        let post0 = at(&a, &|x| matches!(x, Act::State(s) if *s == ST_POST_SUDDEN_DEATH[0]));
        let over = at(&a, &|x| matches!(x, Act::State(s) if *s == ST_MATCH_END[0]));
        assert!(post0 < over);
        assert!(a.schedule.iter().any(|(t, x)| *t < over && matches!(x, Act::Flag(k, 0) if *k == VAR_SUDDEN_DEATH)));
        assert_eq!(a.flag(VAR_MERCY_WIN), Some(0));
    }

    /// A mercy end of the match sets the mercy flag and opens with the round
    /// wrap-up, like a time-up end.
    #[test]
    fn mercy_end_announces_match_over() {
        let said = |a: &Arena| -> Vec<u64> {
            a.schedule.iter().filter_map(|(_, act)| match act { Act::Event(s, m, _) if *m == MOD_ANNOUNCER => Some(*s), _ => None }).collect()
        };
        let mut a = Arena::new(1, false);
        a.blue = 15;
        a.red = 3;
        a.end_round(100, true);
        assert_eq!(a.phase, Phase::Over);
        assert_eq!(a.flag(VAR_MERCY_WIN), Some(1));
        let over: Vec<u64> = super::super::announcer::MATCH_OVER.iter().map(|c| c.symbol()).collect();
        assert!(said(&a).iter().any(|s| over.contains(s)), "a mercy win ends the match: a match-over line");

        let mut b = Arena::new(1, false);
        b.blue = 5;
        b.red = 3;
        b.end_match(100);
        let over: Vec<u64> = super::super::announcer::MATCH_OVER.iter().map(|c| c.symbol()).collect();
        assert!(said(&b).iter().any(|s| over.contains(s)), "the match's end has a match-over line");
        assert!(!said(&b).contains(&EV_ANNOUNCER_ROUND_OVER));
    }

    /// No start (public, private, next round) says a round start line of
    /// its own: the client's "Round starting in..." count covers it (host,
    /// 2026-12-05). Native's "Teams have cleared the launchers!" stays.
    #[test]
    fn starts_add_no_round_start_line() {
        let ours: Vec<u64> = ["A", "B", "C", "D", "E"].iter().map(|v| crate::sns::symbol(&format!("MP_ANNOUNCER_0050{v}_ROUND_START"))).collect();
        let check = |a: &Arena| {
            assert!(!a.schedule.iter().any(|(_, x)| matches!(x, Act::Event(s, m, _) if *m == MOD_ANNOUNCER && ours.contains(s))));
        };
        let mut a = Arena::new(1, false);
        a.start_round(100);
        check(&a);
        assert!(a.schedule.iter().any(|(_, x)| matches!(x, Act::Event(s, _, _) if *s == EV_ANNOUNCER_LAUNCHERS_CLEARED)));
        let mut b = Arena::new(1, true);
        b.private_start(100);
        check(&b);
        let mut c = Arena::new(1, true);
        c.next_round(100);
        check(&c);
    }
}
