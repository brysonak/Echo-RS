//! A real game server and its real bridge against a stand-in for Atlas that
//! goes down and comes back while a match runs.

use super::*;
use std::sync::Mutex;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response as HsResponse};
use uuid::Uuid;

#[derive(Debug, PartialEq)]
enum Saw {
    /// Connected; whether with a match to give back.
    Dialed(bool),
    Resume(serde_json::Value),
    Registered,
    SessionEnded,
}

#[derive(Default)]
struct State {
    down: bool,
    /// An Atlas from before matches could be given back.
    old: bool,
    /// Sent after the next registration.
    start: Option<Vec<u8>>,
    /// Answers to offers, in order; then always ok.
    answers: Vec<&'static str>,
    to_server: Option<UnboundedSender<Vec<u8>>>,
}

struct FakeAtlas {
    st: Arc<Mutex<State>>,
    saw: UnboundedReceiver<Saw>,
    up: Arc<Upstreams>,
    idx: u32,
    server: Option<crate::engine::Instance>,
    data: std::path::PathBuf,
}

impl Drop for FakeAtlas {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.data);
    }
}

fn framed(symbol: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    sns::frame(&mut out, symbol, payload);
    out
}

/// As the backend writes it.
fn guid(id: Uuid) -> Vec<u8> {
    let mut w = Writer::new();
    w.guid(id);
    let mut out = Vec::new();
    w.finish(0, &mut out);
    out.split_off(out.len() - 16)
}

fn start_session(lobby: Uuid, settings: serde_json::Value) -> Vec<u8> {
    let mut p = guid(lobby);
    p.extend(guid(Uuid::nil()));
    p.extend([16, 0, 0, 0]);
    p.extend(settings.to_string().into_bytes());
    p.push(0);
    framed(sym::ER_START_SESSION, &p)
}

async fn atlas_conn(tcp: tokio::net::TcpStream, st: Arc<Mutex<State>>, saw: UnboundedSender<Saw>) {
    let mut resume = false;
    let old = st.lock().unwrap().old;
    #[allow(clippy::result_large_err)]
    let hs = |req: &Request, res: HsResponse| {
        let q = req.uri().query().unwrap_or("").to_string();
        assert!(q.contains("resume_match"), "{q}");
        resume = q.contains("resume=1");
        Ok(res)
    };
    let Ok(ws) = tokio_tungstenite::accept_hdr_async(tcp, hs).await else { return };
    let _ = saw.send(Saw::Dialed(resume));
    let (mut tx, mut rx) = ws.split();
    if resume && !old {
        let _ = tx.send(TMsg::Binary(framed(NAKAMA_RESUME_RESULT, b"{\"ready\":true,\"ok\":false,\"retry\":false}\0"))).await;
    }
    let (otx, mut orx) = unbounded_channel::<Vec<u8>>();
    st.lock().unwrap().to_server = Some(otx);
    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(10)) => if st.lock().unwrap().down { return },
            Some(b) = orx.recv() => { let _ = tx.send(TMsg::Binary(b)).await; }
            m = rx.next() => {
                let Some(Ok(m)) = m else { return };
                let TMsg::Binary(d) = m else { continue };
                for (symbol, p) in sns::split(&d).unwrap() {
                    if symbol == NAKAMA_RESUME_MATCH {
                        let _ = saw.send(Saw::Resume(serde_json::from_slice(p.strip_suffix(&[0]).unwrap()).unwrap()));
                        let a = { let mut s = st.lock().unwrap(); if s.answers.is_empty() { r#"{"ok":true}"# } else { s.answers.remove(0) } };
                        let _ = tx.send(TMsg::Binary(framed(NAKAMA_RESUME_RESULT, format!("{a}\0").as_bytes()))).await;
                    } else if symbol == sym::ER_REGISTRATION_REQUEST || symbol == PROTOBUF_FRAME && matches!(pb::Envelope::decode(p).unwrap().message, Some(Em::GameServerRegistration(_))) {
                        let _ = saw.send(Saw::Registered);
                        let ok = env_msg(Em::GameServerRegistrationSuccess(pb::GameServerRegistrationSuccessMessage { server_id: 1, external_ip_address: "127.0.0.1".into() }));
                        let _ = tx.send(TMsg::Binary(framed(PROTOBUF_FRAME, &ok.encode_to_vec()))).await;
                        let mut legacy = 1u64.to_le_bytes().to_vec();
                        legacy.extend([127, 0, 0, 1, 0, 0, 0, 0]);
                        let _ = tx.send(TMsg::Binary(framed(sym::ER_REGISTRATION_SUCCESS, &legacy))).await;
                        let start = st.lock().unwrap().start.take();
                        if let Some(s) = start {
                            let _ = tx.send(TMsg::Binary(s)).await;
                        }
                    } else if symbol == sym::ER_END_SESSION {
                        let _ = saw.send(Saw::SessionEnded);
                    }
                }
            }
        }
    }
}

impl FakeAtlas {
    /// A game server registered with it and playing `lobby`.
    async fn hosting(idx: u32, lobby: Uuid, settings: serde_json::Value, old: bool) -> Self {
        let st = Arc::new(Mutex::new(State { old, start: Some(start_session(lobby, settings)), ..Default::default() }));
        let (saw_tx, saw) = unbounded_channel();
        let atlas = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/serverdb", atlas.local_addr().unwrap());
        {
            let st = st.clone();
            tokio::spawn(async move {
                while let Ok((tcp, _)) = atlas.accept().await {
                    if !st.lock().unwrap().down {
                        tokio::spawn(atlas_conn(tcp, st.clone(), saw_tx.clone()));
                    }
                }
            });
        }
        let up = Upstreams::new(Backend::EchoRelay { url }, Ipv4Addr::LOCALHOST, "default", None, Vec::new());
        up.backend_nakama.store(true, Ordering::Relaxed);
        // The waits between tries are the gate's own tests' business.
        let hurry = up.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let mut s = hurry.gate.st.lock();
                for t in s.next_at.values_mut() {
                    *t = TInstant::now() + Duration::from_millis(50).min(t.saturating_duration_since(TInstant::now()));
                }
                s.probe_after = s.probe_after.min(TInstant::now() + Duration::from_millis(50));
            }
        });
        let dir = std::env::temp_dir().join(format!("ers-outage-{}", Uuid::new_v4()));
        let store = crate::store::Store::open(&dir, true, false).unwrap();
        let ads = crate::lobby::Advertise { lan_ip: Ipv4Addr::LOCALHOST, public_ip: Ipv4Addr::LOCALHOST };
        let app = App::new(crate::lobby::Hub::new(store, ads, Default::default()), up.clone(), None);
        let local = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fleet = format!("ws://{}/upstream/{idx}", local.local_addr().unwrap());
        let router = crate::services::router(app).into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move { axum::serve(local, router).await });
        let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let cfg = crate::engine::EngineConfig { arena_min_per_team: 1, veilnet: false, medigun: false, drive: Default::default(), relay_hold: Duration::ZERO };
        let server = crate::engine::start(idx, udp, fleet, cfg).unwrap();
        let mut f = Self { st, saw, up, idx, server: Some(server), data: dir };
        f.expect(Saw::Dialed(false)).await;
        f.expect(Saw::Registered).await;
        f.until(|f| f.lobby() == Some(lobby)).await;
        f
    }

    async fn expect(&mut self, want: Saw) {
        let got = tokio::time::timeout(Duration::from_secs(20), self.saw.recv()).await.unwrap_or_else(|_| panic!("never saw {want:?}"));
        assert_eq!(got, Some(want));
    }

    async fn until(&self, ok: impl Fn(&Self) -> bool) {
        for _ in 0..400 {
            if ok(self) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("it never came to that");
    }

    fn down(&self, down: bool) {
        self.st.lock().unwrap().down = down;
    }

    fn send(&self, b: Vec<u8>) {
        self.st.lock().unwrap().to_server.as_ref().unwrap().send(b).unwrap();
    }

    /// What the game server says it is playing.
    fn lobby(&self) -> Option<Uuid> {
        crate::engine::LIVE.lock().get(&self.idx)?["session"]["lobby"].as_str()?.parse().ok()
    }

    async fn stop(mut self) {
        self.server.take().unwrap().stop().await;
    }
}

fn ids(n: u128) -> (Uuid, Vec<Uuid>) {
    (Uuid::from_u128(0xa000 + n), vec![Uuid::from_u128(0xb000 + n), Uuid::from_u128(0xc000 + n)])
}

fn check_offer(saw: Saw, lobby: Uuid, players: &[Uuid]) {
    let Saw::Resume(v) = saw else { panic!("{saw:?}") };
    assert_eq!(v["lobby_id"], lobby.to_string());
    let mut got: Vec<Uuid> = serde_json::from_value(v["entrant_ids"].clone()).unwrap();
    got.sort();
    assert_eq!(got, players);
}

/// Atlas restarts under a running match: everyone stays, and Atlas gets the
/// match and its players back. Afterwards it has its say again.
#[tokio::test]
async fn a_match_outlives_an_atlas_restart() {
    let (lobby, players) = ids(1);
    let mut f = FakeAtlas::hosting(9001, lobby, serde_json::json!({ "test_players": players }), false).await;
    f.down(true);
    f.until(|f| !f.up.state(9001).busy.load(Ordering::Relaxed)).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(f.lobby(), Some(lobby), "nobody was thrown out");
    assert!(f.up.idle_instances(Duration::ZERO).is_empty(), "not idle: scaling down must leave it alone");
    assert_eq!(f.up.busy_count(), 1);

    // The first try comes too early for the new Atlas.
    f.st.lock().unwrap().answers = vec![r#"{"ok":false,"retry":true,"reason":"starting"}"#];
    f.down(false);
    for _ in 0..2 {
        f.expect(Saw::Dialed(true)).await;
        let offer = f.saw.recv().await.unwrap();
        check_offer(offer, lobby, &players);
    }
    f.expect(Saw::Registered).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(f.lobby(), Some(lobby));

    // An operator ends the match: its players are removed, and it is over.
    let mut kick = vec![pb::lobby_entrants_reject_message::Code::LobbyEnding as u8];
    for p in &players {
        kick.extend(guid(*p));
    }
    f.send(framed(sym::ER_PLAYERS_REJECTED, &kick));
    loop {
        // (Atlas first hears of each player's leaving; not recorded here.)
        if f.saw.recv().await.unwrap() == Saw::SessionEnded {
            break;
        }
    }
    f.until(|f| f.lobby().is_none()).await;
    f.stop().await;
}

/// A backend that can't take a match back hears nothing until everyone has
/// left; then the game server is there for the next match.
#[tokio::test]
async fn without_resume_the_match_plays_to_its_end_first() {
    let (lobby, players) = ids(2);
    let mut f = FakeAtlas::hosting(9002, lobby, serde_json::json!({ "test_players": players, "test_leave_secs": 4 }), true).await;
    f.down(true);
    f.until(|f| !f.up.state(9002).busy.load(Ordering::Relaxed)).await;
    f.down(false);
    f.expect(Saw::Dialed(true)).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(f.saw.try_recv().is_err(), "no registration, no second try");
    assert_eq!(f.lobby(), Some(lobby));
    // The players leave; the empty session ends without any backend.
    f.expect(Saw::Dialed(false)).await;
    assert_eq!(f.lobby(), None);
    f.expect(Saw::Registered).await;
    f.stop().await;
}

/// Atlas closes a match because the players' logins dropped, or gives the
/// server another one: the people playing are not thrown out for it.
#[tokio::test]
async fn a_match_atlas_dropped_goes_on() {
    let (lobby, players) = ids(3);
    let mut f = FakeAtlas::hosting(9003, lobby, serde_json::json!({ "test_players": players }), false).await;
    let ended = env_msg(Em::LobbySessionEvent(pb::LobbySessionEventMessage { lobby_session_id: lobby.to_string(), code: pb::lobby_session_event_message::Code::Ended as i32 }));
    f.send(framed(PROTOBUF_FRAME, &ended.encode_to_vec()));
    // (The session's start is answered on this socket first.)
    f.expect(Saw::Dialed(true)).await;
    let offer = f.saw.recv().await.unwrap();
    check_offer(offer, lobby, &players);
    f.expect(Saw::Registered).await;

    f.send(start_session(ids(4).0, serde_json::json!({})));
    f.expect(Saw::SessionEnded).await;
    f.expect(Saw::Dialed(true)).await;
    let offer = f.saw.recv().await.unwrap();
    check_offer(offer, lobby, &players);
    f.expect(Saw::Registered).await;
    assert_eq!(f.lobby(), Some(lobby));
    f.stop().await;
}
