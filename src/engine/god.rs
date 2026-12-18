//! God voice: sound from the host's VM control app (their microphone, or
//! music) played to every player of every running session as voice chat.
//!
//! The control app compresses it itself (Opus, 48 kHz mono, 20 ms frames:
//! what the game sends, `SR15NetUserVoipEvent` = 4 zero bytes, a u16
//! sequence, then one Opus packet) and sends it through its SSH tunnel to a
//! TCP port this server opens on 127.0.0.1 only (`--god-voice-port`): only
//! someone who can log in to the machine can reach it.
//!
//! Frames on that connection: `[kind u8][slot u8][len u16 LE][data]`.
//! Kind 1: one Opus packet, played as the voice of `slot` (255: the highest
//! slot nobody is in). Whether, and where, a game plays voice for a slot
//! with no player in it is what the first tests find out.
//! Kind 2: which games hear it from here on (UTF-8, `target::Target`:
//! `all`, or game server ports / lobby ids, comma separated), so the host
//! can speak to one match without interrupting the others. The server's
//! `god-target` control line sets the same.

use std::sync::{Arc, OnceLock, RwLock};

use super::target::Target;
use tokio::io::AsyncReadExt;
use tokio::sync::broadcast;
use tracing::{info, warn};

pub const KIND_OPUS: u8 = 1;
pub const KIND_TARGET: u8 = 2;
/// No player's slot: the session picks a free one.
pub const SLOT_FREE: u8 = 255;

#[derive(Debug)]
pub struct Frame {
    pub slot: u8,
    pub opus: Vec<u8>,
    /// The games that play it (`set_target`).
    pub to: Target,
}

fn current() -> &'static RwLock<Target> {
    static T: OnceLock<RwLock<Target>> = OnceLock::new();
    T.get_or_init(|| RwLock::new(Target::All))
}

/// Which games hear god voice from now on.
pub fn set_target(t: Target) {
    info!(to = %t, "god voice: speaking to");
    *current().write().unwrap_or_else(|e| e.into_inner()) = t;
}

pub fn target() -> Target {
    current().read().unwrap_or_else(|e| e.into_inner()).clone()
}

fn channel() -> &'static broadcast::Sender<Arc<Frame>> {
    static TX: OnceLock<broadcast::Sender<Arc<Frame>>> = OnceLock::new();
    // 50 frames a second; a second's worth may wait for a busy server.
    TX.get_or_init(|| broadcast::channel(64).0)
}

/// For each game server: the god voice frames as they come.
pub fn subscribe() -> broadcast::Receiver<Arc<Frame>> {
    channel().subscribe()
}

/// Listens on 127.0.0.1:`port` for the control app (one at a time).
pub async fn listen(port: u16) {
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
        Ok(l) => l,
        Err(e) => {
            warn!(port, "god voice: can't listen: {e}");
            return;
        }
    };
    info!(port, "god voice: listening on 127.0.0.1 for the VM control app");
    loop {
        let Ok((mut sock, _)) = listener.accept().await else { continue };
        let _ = sock.set_nodelay(true);
        info!("god voice: control app connected");
        let frames = read_frames(&mut sock).await;
        info!(frames, "god voice: control app disconnected");
    }
}

async fn read_frames(sock: &mut tokio::net::TcpStream) -> u64 {
    let mut n = 0;
    loop {
        let mut head = [0u8; 4];
        if sock.read_exact(&mut head).await.is_err() {
            return n;
        }
        let len = usize::from(u16::from_le_bytes([head[2], head[3]]));
        let mut data = vec![0u8; len];
        if sock.read_exact(&mut data).await.is_err() {
            return n;
        }
        if head[0] == KIND_OPUS && !data.is_empty() && len <= 1275 {
            n += 1;
            // Nobody listening (no game server yet) is fine.
            let _ = channel().send(Arc::new(Frame { slot: head[1], opus: data, to: target() }));
        } else if head[0] == KIND_TARGET {
            set_target(Target::parse(&String::from_utf8_lossy(&data)));
        }
    }
}

/// The voice event: the speaker's slot and generation (u16 each), the
/// sequence, the packet. A game plays it only from that entrant's voice
/// broadcaster (`CR15NetVoipBroadcaster`, on its player actor): the
/// receive handler (echovr.exe +0xd8a630) looks the (slot, generation)
/// pair up among them and drops a packet that matches none.
pub fn voip_payload(slot: u16, generation: u16, seq: u16, opus: &[u8]) -> Vec<u8> {
    let mut d = Vec::with_capacity(6 + opus.len());
    d.extend_from_slice(&slot.to_le_bytes());
    d.extend_from_slice(&generation.to_le_bytes());
    d.extend_from_slice(&seq.to_le_bytes());
    d.extend_from_slice(opus);
    d
}

/// A voice event's mailbox key from its sequence, as a game sends it:
/// `0x1734 + seq % 1023` (every packet of the native capture 2026-11-15,
/// both ways). The server adds the speaker's slot to it as for a player's.
pub fn voip_key(seq: u16) -> u64 {
    0x1734 + u64::from(seq) % 1023
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Laid out as the game's own voice events (`0300 0200 0100 78…`),
    /// keyed as the game keys them.
    #[test]
    fn payload_is_the_games_layout() {
        assert_eq!(voip_payload(3, 2, 1, &[0x78, 0xaa]), [3, 0, 2, 0, 1, 0, 0x78, 0xaa]);
        assert_eq!(voip_key(0), 0x1734);
        assert_eq!(voip_key(300), 0x1734 + 300);
        assert_eq!(voip_key(1023), 0x1734);
    }
}
