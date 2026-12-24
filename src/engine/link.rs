//! A game server's connection to its backend.
//!
//! A match is played between the games and this server; the backend only
//! brings players and keeps the books. So the connection may go (the backend
//! crashed, restarted, or the network did) while a match runs: the match goes
//! on, and the connection is opened again behind it. A backend that can take
//! a running match back (Atlas) is told which match and who
//! is in it, and has it again. Any other hears nothing until the match is
//! over: registered, this server would look idle to it and be given another.
//!
//! On the socket to this process's own bridge (`upstream.rs`), text frames
//! `{"resume":..}` arrange that. Bridge: `"send"` (the backend can take the
//! match) or `"no"`. Here: `{"lobby_id":..,"entrant_ids":[..]}`, or null when
//! the match has ended meanwhile; the registration follows either way.

use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use prost::Message as _;
use tokio_tungstenite::tungstenite::Message as WsMsg;
use tracing::debug;

use crate::wire::pb;
use crate::wire::pb::envelope::Message as Em;

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const FIRST_BACKOFF: Duration = Duration::from_millis(200);
const MAX_BACKOFF: Duration = Duration::from_secs(5);
/// After a connection was lost.
const REDIAL: Duration = Duration::from_millis(500);
/// Messages kept for a backend that is away.
const MAX_HELD: usize = 512;

pub(super) enum Event {
    /// Connected; not registered yet.
    Up,
    Down,
    Msg(WsMsg),
}

pub(super) struct Link {
    url: String,
    conn: Option<Ws>,
    dial: Option<Pin<Box<dyn Future<Output = Option<Ws>> + Send>>>,
    dial_at: Instant,
    backoff: Duration,
    /// This connection was opened while a match ran.
    pub resuming: bool,
    /// The running match may still be offered to the backend.
    may_resume: bool,
    pub registered: bool,
    held: Vec<pb::Envelope>,
    /// The match's goal logs: a backend that restarted adds its score up
    /// from them again.
    goals: Vec<pb::Envelope>,
}

impl Link {
    pub fn new(url: String) -> Self {
        let may_resume = can_resume(&url);
        Self { url, conn: None, dial: None, dial_at: Instant::now(), backoff: FIRST_BACKOFF, resuming: false, may_resume, registered: false, held: Vec::new(), goals: Vec::new() }
    }

    /// The next thing that happens to the connection. `live`: a match is
    /// running. Safe to drop and call again: everything half done is kept.
    pub async fn next(&mut self, live: bool) -> Event {
        loop {
            if let Some(ws) = &mut self.conn {
                return match ws.next().await {
                    None | Some(Err(_)) | Some(Ok(WsMsg::Close(_))) => {
                        self.hang_up();
                        Event::Down
                    }
                    Some(Ok(m)) => Event::Msg(m),
                };
            }
            if live && !self.may_resume {
                std::future::pending::<()>().await;
            }
            if self.dial.is_none() {
                tokio::time::sleep_until(self.dial_at.into()).await;
                self.resuming = live;
                let url = if live { format!("{}?resume=1", self.url) } else { self.url.clone() };
                self.dial = Some(Box::pin(async move {
                    match tokio_tungstenite::connect_async(url.as_str()).await {
                        Ok((ws, _)) => Some(ws),
                        Err(e) => {
                            debug!(error = %e, "backend not reachable; retrying");
                            None
                        }
                    }
                }));
            }
            let ws = self.dial.as_mut().expect("just set").await;
            self.dial = None;
            if ws.is_some() {
                self.conn = ws;
                self.backoff = FIRST_BACKOFF;
                return Event::Up;
            }
            self.dial_at = Instant::now() + self.backoff;
            self.backoff = (self.backoff * 2).min(MAX_BACKOFF);
        }
    }

    pub fn hang_up(&mut self) {
        self.conn = None;
        self.registered = false;
        self.dial_at = Instant::now() + REDIAL;
    }

    /// The backend cannot take the running match: it hears from this server
    /// again when the match is over.
    pub fn give_up_resuming(&mut self) {
        self.may_resume = false;
        self.hang_up();
    }

    /// The match is over: the next one can be offered again.
    pub fn match_over(&mut self) {
        self.may_resume = can_resume(&self.url);
        self.goals.clear();
    }

    pub async fn send_now(&mut self, m: WsMsg) {
        if let Some(ws) = &mut self.conn
            && ws.send(m).await.is_err()
        {
            // `next` finds it closed.
            debug!("sending to the backend failed");
        }
    }

    /// A message for the backend: sent, or kept until it has registered this
    /// server.
    pub async fn push(&mut self, e: pb::Envelope) {
        if matches!(e.message, Some(Em::RemoteLogSetV3(_))) && self.goals.len() < MAX_HELD {
            self.goals.push(e.clone());
        }
        if self.registered {
            self.send_now(WsMsg::Binary(e.encode_to_vec())).await;
        } else if self.held.len() < MAX_HELD {
            self.held.push(e);
        }
    }

    /// The backend is about to be told how things stand (`live`: a match is
    /// offered to it): of what was kept, only the players' match stats are
    /// still news, and the goals so far go again.
    pub fn restate(&mut self, live: bool) {
        self.held.retain(|e| matches!(e.message, Some(Em::UserServerProfileUpdateRequest(_))));
        if live {
            self.held.splice(0..0, self.goals.iter().cloned());
        }
    }

    pub async fn on_registered(&mut self) {
        if self.registered {
            return;
        }
        self.registered = true;
        for e in std::mem::take(&mut self.held) {
            self.send_now(WsMsg::Binary(e.encode_to_vec())).await;
        }
    }

    pub async fn close(&mut self) {
        if let Some(ws) = &mut self.conn {
            let _ = ws.close(None).await;
        }
    }
}

/// Only this process's bridge to another backend can offer a match to it; its
/// own matchmaker lives and dies with the game servers.
fn can_resume(url: &str) -> bool {
    url.contains("/upstream/")
}
