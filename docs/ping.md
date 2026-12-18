# How ping is calculated

The server works out a player's ping in three ways, and the game shows two
of them. They differ by design:

| Number | Message | What it is | Who uses it |
|---|---|---|---|
| **Measured ping** | `SNSLobbyUpdatePings` (every 2 s) | Network round trip, client frame wait mostly taken out | Scoreboard ping column, status file `ping_ms`, launcher / VM app match list, "player left" log lines, replays |
| **Ping estimate** | `SR15NetUserPingEstMsg` (one per echo) | Age of a server frame when the client's echo of it arrives: native's formula | The game's per-player clock sync; shows 10-20 ms higher |
| **Lag-compensation floor** | none (server only) | Measured ping with a whole client frame taken off | Rewinding hits, goalie ping advantage, disc takeover checks |

A raw 16-byte ping (`RAW_PING_REQUEST`, used before joining to pick a
server) is answered as soon as it arrives, outside the frame loop, so the
server adds nothing to it.

## 1. Measured ping (`SNSLobbyUpdatePings`)

Code: `Transport::on_mailack`, `Transport::ping_us` (src/engine/transport.rs).

1. The server notes when it sends each mailbox frame.
2. The client acknowledges frames in its own next outgoing frame. When an ack
   moves forward, the time since that frame was sent is one round-trip
   sample (samples over 2 s are dropped).
3. The last 32 samples are kept and the **smallest** is taken. That removes
   queueing and send jitter.
4. A client only acks once per frame of its own, so every sample includes a
   0 to 1 frame wait for the headset's next frame (13.9 ms at 72 Hz, 11.1 ms
   at 90 Hz). That wait is how often the headset renders, not how far away it
   is. **Half a client frame** (the average wait) is taken off. The client's
   frame length is the median gap between its frames.
5. The result is rounded to ms, capped at 999, and sent to everyone every 2
   seconds, one value per slot.

History:
- 0.6.0 took a whole client frame off, so players a few ms away showed 0.
- 0.6.2 takes half a frame off, so it neither reads 0 nor reads up to a frame
  high.

## 2. Ping estimate (`SR15NetUserPingEstMsg`): native's formula

Code: `on_ping_response` and `echo_est_us` (src/engine/session.rs). It
matches `CR15NetGame::ClientPingResponseCB` in the game.

1. Every server frame message (`SR15NetServerFrameMsg`) carries the server's
   frame number and time.
2. The client echoes it back in `SR15NetClientPingResponseMsg`, with its own
   increasing token. An echo whose token isn't newer than the last is
   dropped, as native does.
3. The age is counted in **whole server frames**, up to the frame the
   estimate goes out in (`now frame + 1 - echoed frame`), times the frame
   length. Ages outside 1-240 frames are ignored.
4. The last **450** ages are averaged, the same count native keeps.
5. Each estimate goes to everyone as `[slot u16][generation u16][age f32]
   [client token u64][0 u64]`. Clients drop an estimate whose generation
   isn't the slot's current one.

### Why it reads 10-20 ms above the network ping

The game copies the same frame wait into this number, which is why native
servers showed it too. Three waits add up:

1. **Client receive wait.** A server frame that arrives mid-frame waits for
   the client's next network update before the game sees it: 0 to 1 client
   frame.
2. **Client send wait.** The echo goes out with the client's next batch of
   outgoing messages: another wait of up to a client frame.
3. **Server frame rounding.** The age is counted in whole server frames and
   rounded up to the frame the estimate is sent in: up to one server frame
   (8.3 ms at 120 Hz). It is never under one frame, even on a LAN. Native
   reported 16,666 µs for a LAN client: one frame at 60 Hz, never less.

Added together that's about 10-20 ms on a 72-90 Hz headset, and more at
lower refresh rates or when the headset drops frames. One measured case was
a Starlink player:
- Raw ping to the server: 39-46 ms.
- Measured ping: 28-43 ms.
- Estimate: 52-62 ms.

### Why we don't take the extra off

The estimate isn't only a display number. Each client uses it to line up its
clock with the server's for that player, to know how far behind their
movement is. If it's made smaller than native's, the game places players
wrong and movement stutters. While ours sent the wrong generation (always
0), clients ignored the estimates, and everyone in a reused slot stuttered.
So it stays exactly native's: same formula, same 450 samples, same frame
rounding. Players see the same number a native server would have shown.

The honest network figure is the measured ping in section 1, and everything
the server shows hosts (launcher, VM app, status file, logs) uses that one.

## 3. Lag-compensation floor

`Transport::rtt_us` is the smallest sample with a **whole** client frame
taken off. These use it:
- Hit rewind: how far back to check where a target was.
- Goalie ping advantage: the grab window, at most `goalie_ping_window`.
- Logs of contested disc grabs.

It leans low on purpose: rewinding too far favours the shooter, so the server
rewinds only as far as the network certainly took.

## Not confirmed

The game code hasn't been checked to show which menu screen reads which
message. The menu number that runs 10-20 ms high matches the estimate in
section 2, and the scoreboard column matches section 1. That match comes from
comparing the numbers players report with the values in recordings, not from
the client code.
