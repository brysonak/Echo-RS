# Changelog

All notable changes to echo-rust-server and its launcher. The server and the
launcher share one version number.

## 0.8.5 (2026-12-25)

### Fixed
- Arena: a shot counts when its thrower's game goes quiet for a second, or
  they leave, before the disc is in the goal. The server flies the disc on
  itself then (since 0.6.3), but never checked that flight against the
  goals: the disc went in with no score and no relaunch, and could lie in the
  net while play went on. It now scores and relaunches as any goal does. The
  thrower is credited if they are still in the match.
- Christmas lobby: the disc in the main room, which stock and christmas
  players share, no longer flies into the christmas room's walls and
  decorations and sticks there. The server moved it by the stock lobby's
  surfaces, also with only christmas players in the lobby. It now goes by the
  christmas ones while every player there has the christmas lobby. As soon as a
  stock player is in it, the disc goes by the stock ones again; if it is inside
  something christmas-only when the last stock player leaves, it comes back out
  on the side it went in from. The christmas lobby's own props already had its
  surfaces (0.7.9), which match the current map file.
- Lobby objects let go of in a narrow place (between branches, in a gap) no
  longer stay wedged there. One the server cannot push out goes back to the
  last place where all of it was outside the walls; until now only its centre
  was looked at. The christmas decorations have many such places.
- Blocks, punches and movement no longer reach the other players late. Since
  0.6.7 the server holds a player's state when it comes in a clump, but a game
  sends two packets every frame (ping echo, then body and hands 1-3 ms later),
  and the second was taken for a clump. The wait grew to 0.1 s, dropped to
  nothing and grew again; worst for games at 60 frames a second or fewer and
  for the steadiest connections. Only the packets with the player's pose are
  timed now, so a steady player is never held. The stun message itself was
  never held.
- A block, a stun taking hold, a hand on or off another player (pulls and
  regrabs) and a catch, save or steal go to everyone the moment they arrive,
  also in the middle of a lag clump. They waited for the next server frame, up
  to 8 ms at 120 Hz. Stun messages, grab answers and a thrown disc already
  went at once.
- Logging: the 30 s "link" debug line shows how many of a player's packets
  were held and for how long (`state_held`, `state_held_avg_ms`), and
  `paced_avg_ms` is now the time held. It showed how late they were let go.

### Added
- Game servers tell an Atlas (nakama) backend which version they run, for
  example "EchoRustServer 0.8.5", so a bug report can be matched to a build.
  Before, only the game's own compatibility value was sent. A backend that
  only knows the legacy registration gets the same one as before.

### Changed
- `tools/gen_combat_collision.py` reads a christmas map's `.kfclvl` as it is,
  can check the collision in the repo against it (`--check`), and stops when a
  level is missing instead of writing a file without it.

## 0.8.4 (2026-12-24)

### Fixed
- Private payload matches on Fission and Surge (Gauss): the doors go back for
  the second half, a restart and a rematch. The server reset their state but
  never told the clients' doors to follow it, so the first section could stay
  shut.
- A payload sped up with PAYLOAD SPEED moves smoothly. Clients were sent the
  normal speed with it, so every update pulled it forward, and its corners at
  the track's points are now rounded. At normal speed nothing changes.
- A manual vent counts even when the server's own shot count had already
  called the gun overheated, which PULSAR reaches most easily: the heat meter
  ignored the vent then.
- Lobby props no longer jam in walls and rattle there. One that jitters on
  the spot in its owner's game is taken back by the server and put to rest;
  one let go of inside a wall comes back out on the side it went in from.
- The server keeps a match going when the backend (Atlas) goes down, instead
  of ending it. An Atlas that can take running matches back gets the match
  again when it returns; with any other, the match is played to its end first
  and nobody new is sent to it. In a longer outage a player's own game may
  still leave, as it does without its login connection.

## 0.8.3 (2026-12-23)

### Fixed
- Cosmetics were not kept between matches. The server never told the player's
  game that their change was saved, so the game went back to the cosmetics it
  signed in with at the next match. It now confirms every change to the game.
- A cosmetic switch counts by itself. Some games do not ask for a save after
  it, and then nothing was stored and nobody else saw it.
- A save only holds what the player changed. It held the whole loadout, so a
  game that came in with an old one put its old items over newer stored ones.
- A cosmetic is stored 0.2 s after the switch (was 1.5 s), also while the
  player keeps switching.
- The built-in backend never stored cosmetics at all.

### Added
- The headless client can put cosmetics on and show who sees them
  (`--probe-equip slot=item,...`) and come back as the same player
  (`--probe-account`).

## 0.8.2 (2026-12-22)

### Fixed
- Lobby objects the Fury presses on or turns against no longer flicker between
  two or three places. The server only parted objects flying at each other; the
  ship turned into one, or held against it, was left inside it. Every game then
  pushed the two apart, and each server state put them back. The server now
  moves them apart itself, and what presses an object into a wall gives way.
- The christmas cube sat, bumped but not grabbed, stays with that player for a
  second. The server took it back at once, so it changed hands over and over
  while they touched it.
- How often an object was put back where it starts is counted as the game
  does, 0 to 14. Ours went on to 15, which to the game means "none yet".
- Combat, Surge (Gauss): the checkpoint doors stay open. Each door follows a
  value the server owns (1 shut, 0 open). The server sent the doors' open
  events but left that value at shut for the whole match. It now opens them
  21.4 s after checkpoint 1 and 5 s after checkpoint 2, for players who join
  later too, and shuts checkpoint 1's again behind the payload, as native does.
- Combat: ability stations come back for everyone after use. Native's server
  marks a station used and, 30 s or more later, ready again. Ours had only
  some of the stations, and on Surge none that came back.
- DETONATOR: it goes off where it is. The server kept one position per player,
  so a mine or DRONE of the same player could take the DETONATOR's place, and
  it did not read the messages games send with two or more thrown objects out.
  STUN FIELD, DOT FIELD, DRONE, ARC MINE and INSTANT REPAIR had the same fault.
- DETONATOR: a player or dummy in front of one that had landed is hit. The
  server took everyone ahead of its flight to be behind a wall; the map's own
  walls and barriers decide now.
- DETONATOR: it reaches 2 m to a body's surface, as native's does (it was
  1.5 m; a quarter of native's recorded hits were further out than ours
  reached). Damage falls off with distance, from 65 close by to 45 at the
  edge, where ours did 65 at any distance.
- DETONATOR and METEOR: a dummy is hit if any part of it is in sight, not only
  its nearest part.
- METEOR: a hit on a player who has just moved away does the damage of where
  the shooter saw them. It counted as a hit but could do no damage.

## 0.8.1 (2026-12-22)

### Fixed
- Lobby objects thrown among players, or hit by the Fury, no longer show in
  two or three places. When two games touched the same object at about the same
  time, the server gave it to each of them in turn, and it went back and
  forth. As on native's server, one whose game had not yet heard who has the
  object is now turned down.
- Only an object's owner moves it. A game's states of an object it had not
  been given made the server stop sending that object for up to two seconds.
  Owners' states are passed on under the server's own count, as native does.
- Broken christmas snowballs are gone for everyone, also for those who join
  later. The server ignored the games telling it that one broke.
- The cube sat makes new snowballs: at each stop a broken one comes back, in
  the next of its three shapes. The games kept them hidden before.
- The sat's own snowball, the one it shoots, no longer hangs in the lobby.
- An object let go of at rest stays awake a second more, as native's.

## 0.8.0 (2026-12-22)

### Fixed
- The christmas cube sat flies as native's does. It follows the level's own
  path, turns its nose the way it flies and to the snowball at each stop,
  and speeds up and slows down as recorded. Let go of, it is the server's at
  once (it was two seconds later), and finds its way: to the nearest point of
  its route it can see, or back the way it was carried. Before, it made for
  the nearest point through whatever wall was in between, and hung there. If
  nothing else works it is put back at its first stop.
- Snowballs come back. The server only told the games so, on a timer, and
  never moved its own snowballs. Now the one at the sat's stop goes back when
  the sat settles there, as native does it, also one a player threw and left
  lying (native leaves those).
- Lobby objects a player had thrown could be ignored by the others: the
  server's own states were stamped with the machine's uptime, which is past
  32 bits on any server up for more than 71 minutes. They now carry the same
  32-bit session stamp as the arena disc.
- A player's late states of a lobby object that is another's by then, or the
  server's again, are no longer used or passed on (as with the arena disc).
- A thrown object knocks others by weight, taken from their size: a snowball
  at 10 m/s sent whatever it met off at 15 m/s, the Fury included.
- The christmas set's messages fit one packet, and go out only for what
  moves; what is at rest is sent a few times a second.
- The disc in the main room is one and the same for stock and christmas
  players in a lobby.
- A christmas player is not sent the stock lobby's objects while their level
  loads.

### Known issues
- The weights are by size alone: the level's own are not known.
- The cube sat does not take the side trips the level has for players near
  certain places, and does not shoot snowballs at players.

## 0.7.9 (2026-12-21)

### Added
- Christmas lobby (`--season none|ask|xmas`, `ask` by default): a player
  whose game asks for the christmas lobby gets it, and the others in the
  same lobby get the stock one. Everything the two share (discs, combat
  room, quarter court) stays shared; what differs goes only to those it is
  for. `xmas`, the launcher's "Christmas lobby for everyone", gives it to
  every player; `none` turns it off. For its players, as a native server
  running the PC christmas map plays it:
  - Its 36 lobby objects where they start (stock has 18), so every player
    sees them in the same place.
  - The Fury flies as in the stock lobby, on the christmas lobby's own
    entries (ship 28, controller 44).
  - The cube sat is the server's: it flies its loop of stops for everyone,
    and goes on from wherever a player lets go of it. Its snowballs come
    back every 5 to 7 s for everyone. One stretch of its loop is not
    native's (the recording missed it), and it does not home on players
    or shoot at them.
  - The train's whistle every 35 to 41 s, as native's server sends it.
  With `xmas`, players without the map see its objects in the wrong places.
- Lobby combat room: the props there move when shot or caught in a blast,
  as on a native server (a bullet's damage in m/s along its flight).
- Lobby objects knock each other: one the Fury or a thrown object runs into
  is moved by the server, for everyone.

### Fixed
- Lobby objects no longer jump between two places when the server takes one
  over from a player. It now moves the object's touch generation on, as
  native does; the player's game ignored a state sent under its own.
- Objects the server has (lobby props and discs, the Fury, an arena disc
  whose holder left) hit things with less shaking and jumping. They were balls
  that never turned, so after a hit the players' games, which use the real
  shapes, had them part in a wall, and the two pulled them back and forth.
  Now they have the game's own shapes, turn, spin and tumble, checked
  against recorded native bounces; the christmas room's own surfaces count
  for its players.
- An arena disc the server takes over stays turned, and spins, as its
  holder last had it.
- The Fury works again after a player bumps it: the server takes it back a
  second later, or at once when the trigger is pressed. Its engine is heard
  in the christmas lobby too.

### Known issues
- Lobby props the server has can still jump about after they hit something.

## 0.7.8 (2026-12-19)

### Fixed
- Arena: a long shot's points follow the game's own 3-point bubble. The
  arena's level data puts zone 0 (2 points) inside an 8 m sphere around a
  point 0.67 m behind each goal's middle, tested where the disc was thrown
  from; ours measured 7 m from where the disc went into the goal, so the
  line was not where the game draws it. The 55 m zone 2 stays as before.
- Arena: a match's own rules (`game-balance`, the Games page's per-match
  card) reach the server's scoring, timers and mercy rule, not only the
  players' games: a long shot set to 4 for one match stayed 3. This
  server's own scoring keys (`two_point_goals_public` and the like) work
  per match too, and no longer log "settings the game does not have".

## 0.7.7 (2026-12-19)

### Added
- `open-doors PORT|LOBBY|all` on the server's command line: a running Gauss
  match's doors for every checkpoint reached so far are opened again,
  without a restart.

### Fixed
- Gauss: the checkpoint doors open. Native's server toggles each group of
  doors itself (checkpoint 1's 21.4 s after it is reached, checkpoint 2's
  5 s after, and two more as the payload first reaches trackpoints 116 and
  157); ours never sent those, so the doors stayed shut.
- A spectator's game that comes back to a finished match is let in and
  sent back to the lobby again, instead of being refused with "Server is
  locked" (0.7.6). It still does not keep the match open.
- Combat: a player who died no longer comes back alive where they died
  before their game moves them to the spawn. The server revived everyone
  itself 6.65 s after the kill; native's server never does: each victim's
  own game asks when its respawn is due (it depends on the mode) and the
  server passes that on at once. Ours now does the same, and only brings
  someone back itself if their game never asks within 15 s.
- Combat: hits name the player who landed them. The health update after a
  hit carried slot 0 as the shooter for every hit, where native carries
  the shooter's own player handle. The outline on an enemy you damage,
  and the kill feed's killer ("invalid", or the wrong person), most likely
  come from it.
- Combat: REPAIR MATRIX heals keep the last hit's details, as native's
  do, instead of showing as plain regeneration.
- Combat: a player in a reused slot gets the right id in kills and hits
  from the start, not only once their first body update arrives.

## 0.7.6 (2026-12-18)

### Fixed
- A finished match closes. A spectator's game sent back to the lobby
  rejoined the same finished match within a second, was sent back again
  and came back again, so the match stayed open for up to a minute. A game
  that leaves a finished match after being sent back is now refused if it
  tries to rejoin; someone the matchmaker sends there for the first time is
  still let in and sent to the lobby.
- A finished match ends the moment it is empty, not 3 seconds later.
  Spectators left in it no longer hold it open for the 30 s that players
  (party members leaving after their leader) still get.

### Added
- Combat logging: when a player leaves a combat match, one line with the
  shots that landed on them, the damage they took, their deaths, the hits
  the server dropped and why (PHASE SHIFT, just respawned, a teammate's),
  their own shots on a player the server couldn't identify, and their
  PHASE SHIFT and REPAIR MATRIX uses and healing received. Each REPAIR
  MATRIX use is logged, and so is a heal bubble the server doesn't know.
- docs/ping.md: how ping is measured, and why the in-game estimate reads
  10-20 ms above the network ping, as native's did.

## 0.7.5 (2026-12-18)

### Added
- Per-match balance, for every mode: on the Games page (launcher and VM
  app) each running match has "Edit for this match", the Balance tab's
  editor for that match alone. Its changes go on top of the Balance tab's
  and reach its players as soon as you apply them; "Back to the server's"
  undoes them. Combat matches and the social lobby can be changed this way
  as well as arena. On the command line: `game-balance PORT {JSON}` (the
  JSON as in the balance file; `{}` for the server's own).

### Changed
- The Games page shows where god voice goes (every match, or which ones)
  and, on each match, whether it hears it; every button confirms what it
  sent. A server older than 0.7.4 is named as such instead of every match
  showing "only arena matches have rules".
- The status file lists each match's own balance changes.

## 0.7.4 (2026-12-18)

### Fixed
- Black screen after a public match, mostly for party members. When a match
  ended the server told the backend at once that the session had ended; the
  backend then shuts the match down and, 2 seconds later, disconnects every
  player still in it from the backend itself. Most players are gone by then,
  but party members wait for their leader and leave a few seconds later:
  their game lost its login, went black and had to be restarted. The backend
  now hears the match is locked when it ends (nobody new is sent in) and that
  it has ended only once the last player has left.
- Combat, Surge (Gauss): reaching the second checkpoint opens its locked
  doors. Only the first checkpoint's doors opened before; the second's
  stayed shut for the rest of the match.
- Arena: the disc can no longer come loose after a goal. A goal could move
  the server's disc reset count backwards, behind games that were already
  ahead, and those games then ignored the server's disc and kept their own.
- Arena: a safety net for the disc going out of sync for everyone at once.
  If the holder's game keeps reporting a disc count ahead of the server's,
  the server catches up to it instead of everyone else disagreeing with the
  holder (logged as "disc desync").
- A disc or prop whose holder leaves no longer freezes in mid-air. The
  server takes it over at its last speed as native does, however slow, and
  it keeps drifting and bouncing until it comes to rest against something.
  Before, anything slower than 0.2 m/s stopped dead where it was.
- Private arena matches: changing a rule unreadies both teams.
- Private arena matches: a restart sets the scoreboard back to 0 for
  everyone (player and team stats), as native does, and the stats are sent
  every 3 seconds before the match starts.

### Added
- Per-match rules: the Games page of the launcher and the VM app lists each
  running match. Pick a rule, set its value and press "Apply to this match":
  only that match changes, at once, as if set on its RULES screen. The
  Balance tab still changes every server. On the command line:
  `game-rule PORT RULE VALUE` (a match by its UDP port or lobby ID, several
  separated by commas, or `all`; the rule as named on the RULES screen,
  such as `ROUND COUNT`, `on`/`off` for switches).
- God voice to one match: "Speak only here" on a running match sends god
  voice to that match alone, without interrupting the others; "Speak to all"
  goes back to every match. On the command line: `god-target PORT|LOBBY|all`.
  The control app can also set it over the god voice connection (frame
  kind 2).
- The status file lists each arena match's rules and whether it hears god
  voice.

## 0.7.3 (2026-12-18)

### Fixed
- 8v8: joining a match that already has 11 or more people in it no longer
  crashes the joiner's game as it leaves the loading screen. The game starts
  the scripts of every player it knows of in its first frame in the arena,
  and with 12 or more known that overflowed a fixed queue in the game
  ("CDeferredMethodQueue buffer has exceeded max number of calls (960)").
  Players already in the match were fine, so a full match kept losing
  whoever joined, about 15 seconds after they appeared. The server now tells
  a joining game of at most nine others (a full 5v5, as native) and
  introduces the rest one at a time, starting half a second after it is in
  the match, the way the game already takes players who join later. The same
  holds when a match fills up with everyone loading at once. For a second or
  two after spawning in a match of more than ten, the last few players (those
  watching first) are not there yet. The social lobby is unchanged.

### Logging
- "full match: the rest of the players are introduced once the game is in",
  with how many a joiner was told of and how many come later.

## 0.7.2 (2026-12-15)

### Fixed
- A player's body no longer stays frozen for others after a lag spike while
  the disc in their hand moves on. The game sends most updates as changes on
  the one before. When one was lost, the server could not use the ones after
  it and never said so, so the game kept sending changes, for 15 seconds or
  more. The server now tells the game which updates it could not read, as
  the native server does, and the game sends those whole.

### Logging
- `told` in the "player left" lines: how often that player's game was told.

## 0.7.1 (2026-12-15)

### Added
- Arena cheat checks, under the existing cheat checks setting. The server
  logs a warning, with the player's name and ping, for a disc grabbed from
  over 2.5 m away, a grab with a hand over 1.6 m from the head, a stun from
  over 4 m, a disc that steers or speeds up by itself in flight, and 8 s
  over 20 m/s. The limits are past what native public matches show. They
  only log, in every mode, and are kept out of the posted match replays
  until live matches show they flag nobody honest.

### Fixed
- Joining an arena match over a lossy connection no longer hangs on the
  loading screen. The full set of match vars was sent once; if that packet
  was lost, the game waited for it forever. It now goes out again every half
  second until the game confirms it. The lobby and Combat already sent it
  again, but could stop before it had arrived.

## 0.7.0 (2026-12-15)

### Fixed
- Less traffic to every player in arena matches, which hit players on
  Wi-Fi (Quest) hardest. The server sent every match var (16 bytes each)
  with every frame; it now sends a var only for a quarter second after it
  changes, and all of them once a second, as native sends only what changed.

## 0.6.9 (2026-12-15)

The first release since 0.6.6: 0.6.7 and 0.6.8 were never published
(their release stopped on the launcher's version). Both are below.

### Fixed
- A spectator pressing team switch while the team their game asks for is
  full (blue at 5, orange at 4) is put on the other team instead of
  staying a spectator.

## 0.6.8 (2026-12-15)

### Fixed
- Spectators hear both teams again when team-only voice is on, so F6 and
  F7 (listen to blue, listen to orange) work. Players still hear only their
  own team.
- A scored disc stays still in the goal until the relaunch. A player's game
  that kept flying its own copy there (its disc count not behind the
  server's) is made to snap back to the pinned disc.
- The announcer is less repetitive: no line of his plays again within 20 s,
  and a pick prefers lines he hasn't said lately. A line due while another
  of his is still playing waits 2.5 s from its start instead of cutting
  it off.

## 0.6.7 (2026-12-15)

### Fixed
- Public arena matches no longer end up lopsided (a 5v3): a player joining
  on their own who would put their team 2 ahead plays on the other team.
  A party arriving together (joining the same team within 15 s) still stays
  together. Private matches and Combat keep the team each player asks for.
- Social lobby discs and toys the server flies after their thrower lets go
  or leaves no longer sail off through the gaps in the lobby's collision
  (windows, open doorways) for ever: one that leaves the lobby goes back
  where it started.
- Lobby discs and toys nobody has touched for 5 minutes go back where they
  started, as native's do.
- A public arena match sends everyone back to the lobby a second sooner
  (42 s after the end, not 43 s).
- A player whose updates arrive in clumps (a lagging Wi-Fi link) no longer
  freezes and jumps for everyone. Each player's state frames are handled
  and passed on in order. A frame that comes in a clump (within 30% of
  that player's usual frame gap after the one before) waits, and the clump
  goes out spaced 80% of the gap apart, as it was sent, instead of all at
  once. Players whose frames come steadily are never held. Frames held over
  100 ms go at once. The link line shows `paced`
  (frames that waited) and `paced_avg_ms`.

## 0.6.6 (2026-12-14)

### Fixed
- An update the game sends as changes on one this side doesn't have frees
  that base again, as the game's own decoder does. 0.6.5 kept the last 8
  versions instead; since the frame number those changes name wraps every
  64 frames, a kept version could match a much later change and give a
  player a wrong position. The reordering hold from 0.6.5 stays.

## 0.6.5 (2026-12-14)

### Fixed
- Players whose packets arrive out of order no longer freeze and teleport
  for everyone. The game sends most of a player's updates as changes on
  their previous one. A frame that came ahead of the one before it was
  taken at once and the late one dropped, so those changes had nothing to
  apply to and were thrown away, and one that failed also threw away what
  the next ones needed: a player on a reordering link could stay frozen for
  others for half a minute. A frame up to two ahead now waits up to 6 ms
  for the missing one, the last 8 versions of each update are kept to
  apply changes to, and a change that can't be applied leaves them as they
  were.

### Logging
- `undecoded` in the link and "player left" lines: a player's updates
  that could not be applied (their base never arrived).

## 0.6.4 (2026-12-14)

### Fixed
- A held disc no longer slides out of a lagging holder's hand and snaps
  back. When the holder's game goes quiet whole (nearly every held-disc
  gap in recent public matches), everyone sees their hand frozen, and the
  disc now stays in it until both move on, as on native. When only the
  disc's updates are missing, the disc is kept where it sat in the hand the
  holder's latest pose shows, instead of being moved on at the hand's
  last speed.

### Logging
- The 30 s link line (now "link: poor") also tells a player whose states
  come in clumps from one whose game stalls: `stalls_50ms` and
  `stalled_ms` count their frames that came 50 ms or more after the one
  before, and `same_pose_pct` the poses that repeated the one before
  exactly. It is logged for a player with 10 or more stalls or 10% repeated
  poses too, not only for loss. The "player left" line has the match totals.

## 0.6.3 (2026-12-14)

### Fixed
- A thrown disc no longer stalls and jumps when the thrower's connection
  drops packets: while their updates are late (up to half a second), the
  others see it flown on in the server's physics, bounces included, until
  the thrower's real updates take over again.
- Fewer stutters for players whose own connection drops packets: each disc
  update goes out twice, and players on a lossy link get the other
  players' movement twice, so one lost packet no longer loses an update.
- After a public match, players whose game was still on its way back to the
  lobby were disconnected 5 s after the end ("disconnected from server")
  and their screen stayed black until they restarted. The server now lets
  them leave on their own, as native does: the session ends once everyone
  has gone (at most 35 s after the match).
- A disc whose holder leaves (or goes silent) mid-flight no longer stops
  dead and shakes against a wall: the server takes it and flies it on in
  its own physics, bouncing off the arena's walls as native's disc does.
- The same in the social lobby: a disc or toy whose owner leaves while it
  moves flies on and bounces off the lobby (all three of its sections)
  until it comes to rest, instead of freezing in mid-air.

### Changed
- Combat maps' walls include the celebration rooms they load, and the
  social lobby has walls now (both its arena and combat sections): blasts
  in the lobby's combat room stop at walls, as in the Combat maps.

## 0.6.2 (2026-12-14)

### New
- Arena awards SPEEDSTER: the fastest player, if they flew 40 m/s or more
  on their own.

### Changed
- The "Ring... Ding... Dong..." stun line plays a quarter as often as each
  other stun line.
- The ping players see is the fastest measured round trip less half a
  client frame (the average wait for the headset's next frame).
- Launcher: the guild list opens below its box instead of as a pop-up the
  window edge cut off.

## 0.6.1 (2026-12-14)

### New
- Releases carry an ARM Linux build too, `echo-rust-server-linux-arm64.zip`
  (Oracle A1 and other ARM hosts); the launcher on ARM Linux updates from it.
- Choose the guilds to host for. Signed in with Discord, the launcher lists
  the account's guilds and which ones it has the server host role in (tick
  one or more); with a pasted config, type the guild IDs. Server:
  `--guilds`, and `--list-guilds` to print them. At each start the server
  logs which guilds it hosts for, and warns about chosen ones it can't.
- Public matchmaking can be turned off: allocate only (`--allocate-only`).
  The game servers then stay out of the `default` region and are used only
  through `/allocate` and `/create`.

## 0.6.0 (2026-12-13)

### Fixed
- The ping players see is the fastest measured round trip, as measured.
  A whole client frame (8-14 ms) was taken off it as well, so players a
  few ms from the server showed 0. The scoreboard, status file, "player
  left" lines and replays all use it; lag compensation is unchanged.
- `--region` takes several regions, comma-separated
  (`default,Testrust`): each goes in EchoVRCE's `regions=`, with
  `default` (the public pool) always first and once. A list was sent as
  one region with an encoded comma.
- The launcher checks for a new release every 10 minutes (was 30).

## 0.5.9 (2026-12-13)

### New
- Game rules change live. `rules-reload [FILE]` on the server's command
  line reads the rules file again: public matches use the new values at
  once, and a private match gets each starting value the host changed put
  on its RULES screen (rows the host left alone keep what the players
  chose). Everyone connected gets the new balance block. The launcher's
  Rules page now works while the server runs, with an "Apply now" button,
  and the VM app applies saved rules without a restart.
- Two scoring rules, for public and private matches each:
  `close_goal_points_public/private` makes goals thrown from within
  `close_goal_distance` (2 m) worth that many points (0: off; slam dunks
  count as close), and `two_point_goals_public/private` off makes other
  zone 0 goals pass straight through, as an own goal does with self goaling
  off, so only 3-pointers (and the close zone, if set) count.
- Held-disc gap filling: while a lossy holder's disc states are missing,
  the others see the disc moved on at the hand's speed instead of standing
  still and jumping. Only what others see changes: the holder gets none, and
  goals, stats and grabs go by the holder's real states. `--no-disc-fill`
  or `disc-fill off` turns it off.
- Host with a Discord sign-in instead of a password, as the Echo VR
  launcher's Server host does. `--account-file FILE` holds the sign-in from
  a code approved on echovrce.com. The server renews it itself, writes it
  back each time, and registers its game servers on EchoVRCE's token route
  (`ws://g.echovrce.com:80/nevr`, the guilds and regions of `--upstream`
  kept) with the session as `Authorization: Bearer`. A refused sign-in
  stops the server cleanly instead of restarting it over and over. The VM
  app has "Sign in with Discord" in Settings, with the config file as the
  other choice.
- Link quality in the log: every 30 s, a player losing over 1% gets a
  line with frames lost and packets that never reached the server, apart,
  and anything thrown away here. The "player left" line has both too.

### Fixed
- Replay uploads: a bot address ending in `/replays` (as the launcher and
  VM app save it) was posted to `/replays/replays`. Any 4xx from the bot
  now stops the upload at once, and each failed try is logged.
- Replay posts list spectators and players who left mid-match.
- The joust call only plays for a grab in the middle of the map soon after
  a centre launch, not for a disc grabbed in a team's half.

## 0.5.8 (2026-12-12)

### New
- Match replays. With `--replay-dir`, every arena match is saved as a
  `.butter` file (Spark ButterReplays v3), which the Demo Viewer and Spark
  open as they are: heads, bodies, hands, the disc, score, goals, stats,
  possession and pings, about 170 KB a minute at 60 frames a second.
  `--replay-hz`, `--replay-matches all|public|private`, `--replay-min-secs`
  (shorter matches aren't kept) and `--replay-keep-days` (older replays are
  deleted) set it up.
- Replays to Discord. With `--replay-bot-url` and the hoster's key in
  `ERS_REPLAY_KEY`, each kept replay is signed and sent to the Echo-RS
  replay bot, which checks it and posts it with the score, players, goals
  and the match's cheat-check flags, under the hoster's Discord name.
- Launcher: a Replays card on the Settings page (record, which matches,
  frames a second, shortest kept, delete after, open the folder). "Send to
  replay bot" opens Discord's Authorise page; once authorised, the
  launcher gets its key by itself. No key to copy, and it reaches the
  server only through its environment.
- God voice (`--god-voice-port`): the VM control app's microphone or music
  is played to every player of every running session, from every team
  seat, with players' own voice held back while it plays.

### Cheat checks
- The speed check now covers arena players too (their bodies didn't reach
  it before).

### Logging
- After a goal, clients' disc states that the server holds back while the
  disc is pinned are logged (the first 60, then every 30th).

## 0.5.7 (2026-12-11)

### Fixes
- Parties stay on the team the matchmaker gave them. A public match moved
  a joiner whose team was ahead to the other team, but a party joins one
  player at a time, so its second player always found its team ahead by
  one and was moved: parties were split across the teams (73 times on one
  server in a week). A joiner now keeps the matchmaker's team whenever it
  has room; only a full team sends them to the other. Switching teams
  during a match still can't make one team outnumber the other.
- Arena: a disc that only its last holder could grab is freed. When the
  server names a holder who has the disc out of hand while other players'
  games show someone else (or nobody) holding it, their grabs were all
  refused. After 1 s of that, the next player to grab gets it. A disc in
  someone's hand is never taken this way.
- Arena: a player whose grab requests are numbered ahead of what the
  server expects (one never arrived) had every later grab dropped. After
  three in a row the server takes up the player's numbering.

- The disc throw speed check no longer flags throws at the game's cap. The
  server measures a throw from the disc's positions and timestamps, and a
  throw at 18.95 m/s read 18.96. It now flags only past 19.25.

### Logging
- A player refused or dropped 3 grabs in a row is logged (`grabs refused in
  a row`) with who the server and the player think holds the disc, so a
  stuck disc can be traced from the normal log.

## 0.5.6 (2026-12-10)

### Fixes
- Current nEVR clients get the EchoCombat tac mods and drone again. They
  no longer take VeilNet's answer as proof that a server runs EchoCombat:
  they read the server's lobby settings (`"nevr_server": {"features":
  ["echocombat", ...]}`, nevr-runtime #2333), and without it they stop
  their hellos and hide the tac mods. The server now gives every player it
  accepts that document (`echocombat`, plus `echocombat_medigun` when
  MEDIGUN is on). Stock games ignore the key.

## 0.5.5 (2026-12-10)

### Fixes
- EchoCombat players whose router gives their game a different port from
  VeilNet's packets get EchoCombat's gear again (extra tac mods, drone):
  VeilNet's hello was taken for a stranger's, so the server sent them the
  stock gear tables. VeilNet now counts as the player at the same IP when
  only one player in the match has it.
- The christmas lobby's snowstorm terminal: a press now starts the snow
  for everyone (the server answers `nevt_server_start_storm` with
  `nevt_all_start_storm`, as the level script does on a native server).

## 0.5.4 (2026-12-10)

### Fixes
- Christmas season lobbies (the pc-xmas-8516c604 lobby map) work on
  Echo-RS: the lobby's object list now also names the 38 networked
  objects only the christmas lobby has, so its props and combat room no
  longer break. Players with the normal lobby skip those names, so both
  kinds can share one lobby; the server does not need to tell them apart.

### Tools
- `tools/level_net_ids.py` builds a level's networked-object list from the
  game's level files (matches native's recordings).

## 0.5.3 (2026-12-10)

### Fixes
- A finished public match tells the backend it has ended as soon as
  everyone is sent back to the lobby (before, only "locked"): the
  matchmaker no longer puts spectators straight back into it.
- Players who join a finished match can no longer keep it open: the wait
  for them ends at most 20 s after the match's own end (each one used to
  add 20 s more).
- Pass calls only for clean, direct passes: none for a pass that came
  off a wall or turned on the way.

## 0.5.2 (2026-12-09)

### Launcher
- "Start with Windows" (next to Auto-update): when you sign in to
  Windows, the launcher starts, starts the servers and goes to the tray.

## 0.5.1 (2026-12-09)

### Fixes
- Overtime (public and private) matches native: the round counter stays
  put, the launch gates no longer open at time up, the draw call and the
  "round over" state reach clients (time up's first frame was lost), and
  the walk back to the launchers sends its two states a frame apart.
- No more "hit the post" lines ("No dice...", "Ohhh..."): native servers
  never play them.
- Fewer announcer lines: clear calls at most one per 8 s, pass calls only
  for passes over 20 m, joust calls only when the disc launches from the
  middle.
- The disc stays where it was when a match ends; a disc held on a team's
  spawn no longer jumps to the middle.
- Training dummies (lobby and war room): ARC MINEs go off on them and stun
  them, and a STUN FIELD stuns every dummy in it, not only the first.

### Tools
- `ERS_PROBE_DUMP=<dir>` makes the probe client record what it receives.

## 0.5.0 (2026-12-09)

### Fixes
- `--allow-8v8` now fills matches to 8 a team: the built-in matchmaker
  still seated only 4 a team in arena and 5 in combat, so extra players
  were refused or put in another match. Without `--allow-8v8` it seats
  4 (arena) and 5 (combat) as before. Reported by Coastermaster77.
- On/off settings given as environment variables (`ERS_ALLOW_8V8`,
  `ERS_NO_VEILNET`, `ERS_NO_UPNP`, `ERS_REQUIRE_PASSWORD`,
  `ERS_NO_UNLOCK_ALL`) take 1/0, yes/no and on/off as well as true/false.
  Before, `ERS_ALLOW_8V8=1` stopped the server from starting.

## 0.4.9 (2026-12-09)

### Launcher
- Renamed Echo-RS, with a new icon on the window, the taskbar, the tray and
  the .exe itself. The file is still `echo-server-launcher.exe`, so updates
  and shortcuts keep working.
- A simpler window with four tabs:
  - **Home:** Start/Stop, the running matches and the server log.
  - **Games:** how many servers, the frame rate, modes and maps.
  - **Balance.**
  - **Settings:** the connection, server options, appearance and updates.
- The first time it opens, it asks for the backend config, how players reach
  you and how many game servers to run.
- After that the connection stays folded away in Settings until you click
  Edit, and folds again when you leave the page. Setups saved with a working
  config skip the first-run screen.
- Light and dark mode: the sun/moon button in the header, or under
  Settings → Appearance.
- Corrected wording:
  - "Faster player updates" is no longer called experimental or untried.
  - The frame rate's default is 120 Hz, not 20.
  - Balance changes reach combat matches too.
- A quieter server log. Normally it keeps to what matters: the server
  starting, the backend, players joining and leaving, matches, goals, kills,
  link quality and problems.
  - Every explosion, gear use, pillar, disc grab and loadout save now only
    shows with Debug logging on.
  - Debug logging now covers the whole server, not just the match code.
- A setup file saved with a byte-order mark (by some text editors) loads
  instead of being ignored.

### Fixes
- Combat: everyone sees everyone's guns again. Each map's gear stands have
  two replicated vars that native's server sets as guns are taken, holstered,
  drawn and put back; ours never set them in a match, so other players' guns
  stayed hidden. Fission's are native's; Gauss, Dyson and Combustion's come
  from their captured baselines.
- The payload moves on every client again. Its physics frames carried only the
  low 32 bits of the server's clock (the PC's uptime), so once the PC had been
  up over about 72 minutes clients ignored them: the payload stood still at
  0 m while the server pushed it on. Lobby props had the same cut.
- ARC MINE works as native's. It is live as soon as its owner's game says it
  is armed. The server's own state, which we sent 3.26 s after that, is
  native's "set off": we sent it with nobody near, so the mine went off on
  screen with no stun, then stunned whoever walked over it later. It now goes
  out as an enemy comes near, the stun follows 1 s later, and each victim gets
  native's after-hit 1.27 s after that. A chained mine sends it too.
- Fission: all eight end-game pillars move. 0x101, 0x102 and 0x107 had no
  var; theirs come from the same handle hash the other five follow exactly.
- METEOR splash hits as hard and as far as native's. It is measured to each
  body part's surface, not its centre (0.5 m out). Native matches mostly gave
  the full 40, or 28 on an arm and 20 on a leg; ours gave falloff values and
  never a full 40 on an enemy. The reach now ends at about 2.25 m from the
  body (native: hit at 2.27, missed at 2.34), where ours stopped at 2.05.
- METEOR, COMET and DETONATOR blasts are measured against the victim where
  the thrower's game drew them, 100 ms behind their latest update, as well
  as by ping. On a LAN, ping is about 0, so blasts at a running player's edge
  missed.

## 0.4.8 (2026-12-08)

### Fixes
Matched to a native Fission match recording (a server and two clients,
2026-12-08):
- The payload explodes at the end of the track again. Snapped onto the end
  from just short of it, it never counted as reaching the last trackpoint, so
  the level's end vars and the explosion event were never sent. Native's
  order is now kept: the payload's end state, the end vars a frame later,
  then the explosion event.
- Fission's end-game pillars move when shot. Each pillar has a level var
  (1.0 down, 0 raised) that native sets with its raise and lower events.
  Ours sent only the events. The recording maps five of the eight pillars to
  their vars; the other three (handles 0x101, 0x102, 0x107) were never shot
  in it.
- Payload overtime follows native: contested, the overtime meter holds;
  with no attacker on the payload it drains over the overtime time (4 s);
  attackers alone fill it again. Before, it refilled while contested.
- Manual venting works for every gun, PULSAR included. The meter drains at
  the gun's venting rate from where it is. An overheat now drains from full
  at the gun's overheat rate instead of clearing almost at once.
- The payload sends native's claim event whenever attackers get on or off
  it, or it becomes or stops being contested (Gauss and Fission). Its
  feedback events now follow its state, as native's do.
- A blast on a pillar is reported at native's point, in the level's space.


### Fixes
- Social lobby gear stations: taking a gun now updates that station for
  everyone, as native does (both of its replicated vars go to 0, and back to
  1.0 when it is put back or the player leaves). Before, only PULSAR showed
  on other players' stands and hands.
- Combat room props players shoot come to rest where native's do (the
  combat area's object frame is now sent).
- Combat, matched to the native lobby recording:
  - Training dummies are hit per body part, as native's are.
  - A COMET splash on a dummy does native's damage.
  - The detonator's blast lands one frame after it goes off, with native's
    reach through barriers.
  - The stun field grows to its full size as native's does.
  - Barrier break events repeat at native's frame timing.
- Private matches:
  - Ready and Restart presses reach every other player, so the other team
    sees a restart request.
  - After a goal, the disc spawns in the colour of the team scored on, not
    grey. The first launch uses the DISC LOCATION side's colour.
  - Everyone sees a launcher move when one player uses it (clients'
    launcher events are relayed).
  - The podium stays up after the match until Lobby is pressed, which
    takes everyone back to the lobby. Before, it went after about 30 s.
  - The team switch reply carries the player's team slot, as native's does.
  - RULES screen: row 1.1 is GOAL STOPS TIME and row 5.1 is GOALIE PING
    ADV (they were swapped).
  - OVERTIME rule: 0 (the default) gives overtime for any round tied at time
    up, 1 (MATCH END) only for the round that would end the match. Overtime
    runs on a 2:00 clock, and a scoreless overtime round starts another
    without a second draw call.
  - ROUNDS PLAYED on best of needs half the round count, rounded up (one
    round of two ends the match, as native).

## 0.4.6 (2026-12-06)

### Fixes
- Levels this server has no data for (e.g. `mpl_arena_mini`, hosted on
  `mpl_arena_a`'s data since 0.4.4) hung at "waiting for ids": the ids
  response and the replicated vars named `mpl_arena_a`, and the client
  dropped them. Both now carry the level the client loaded. The net-id list
  is still the host map's until the level's own is captured.

## 0.4.5 (2026-12-06)

### Fixes
- Private match rules: TEAM ONLY VOICE and GOAL STOPS TIME were swapped.
  The server read team-only voice from the GOAL STOPS TIME switch and the
  clock stop from the TEAM ONLY VOICE switch, so turning team-only voice off
  did nothing until a restart, and the clock kept stopping after goals with
  GOAL STOPS TIME off. Team-only voice (row 4.2) starts on and switches off
  at once, before the match starts too; GOAL STOPS TIME (row 5.1) starts off.
- After a private match restart nobody could stun until the next goal: the
  cease fire left on by the round's end stayed on in every game. A restart
  now lifts it.
- No two players on a team share a spawn point: each team's team slots are
  renumbered 0, 1, 2... whenever the roster goes out, and the roster goes
  out again after a restart and before every launch (a whole team had
  spawned on one spot, with scoreboards that differed from player to
  player).
- Just after the launch, a disc reported far from the spawn is taken for a
  game's stale copy and ignored, so everyone keeps the server's disc (at a
  private match's first start a waiting-room disc 10 m off had won).

### Changes
- `--heard ID,ID` (`ERS_HEARD`) and `heard ID` / `unheard ID` on stdin: players
  everyone hears, team-only voice or not.

## 0.4.4 (2026-12-06)

### Changes
- Game servers host any level the backend asks for, custom ones included
  (like mpl_arena_mini_test). Clients load the level asked for; the server
  runs it on its game type's usual map's data and rules (arena modes on
  mpl_arena_a's, combat modes on Dyson's, social modes on the lobby's).
- A combat match asked for on a non-combat map keeps that map: only a combat
  match with no map, or the lobby's, still gets a combat map picked for it.

## 0.4.3 (2026-12-05)

### Changes
- Goals scored from 55 m or more count as zone 2 and score the zone 2 point
  value from the game rules (3 by default, so nothing changes unless a host
  raises it). Shots under 7 m score zone 0, the rest zone 1.
- The round start line is gone: the game already says "round starting in".
- Hosts can mute a player's voice for everyone on the server: `mute ID` /
  `unmute ID` on the server's input, or `--muted ID,ID` (`ERS_MUTED`) at
  start, with the player's XPID (like OVR_ORG-123). The status file now
  lists each player's id and whether they are muted.

## 0.4.2 (2026-12-05)

### Changes
- Goalie saves count as saves. A save used to be called an interception
  (with the interception line and stat) whenever the shot's last moves on
  the shooter's client no longer pointed into the goal ring, as when the
  disc turns off the goalie's hand or the shot is headed for the goal's
  edge. A throw that was on goal at any point, or one thrown toward the goal
  and taken in front of it (8 m out, 4.5 m from its centre), is now a save.
- The server logs each catch from the other team with its call (save,
  interception or steal) and why.
- The announcer calls passes when they happen: a pass caught by a teammate
  10 m or more from where it was thrown gets a pass line (at most one every
  12 s). Goals no longer use the pass lines.
- Winner and draw calls pick from all of each team's lines; the end of a
  match says a match-over line ("That's all she wrote...") instead of the
  round-over one.
- A round start line ("Here we go...", "It's game on...") plays just before
  the doors to the launchers open.

## 0.4.1 (2026-12-04)

### Changes
- Teams hold 5 players. A private match let a joiner onto a team of up to
  8: a sixth player spawned in the middle of the arena and was missing from
  the scoreboard. A joiner whose team is full now plays on the other team, or
  watches if both are full; switching onto a full team is refused.
- New "Allow 8v8" option (launcher; server `--allow-8v8`): up to 8 a team.
  Players past the fifth share their team's five spawn points; the game's
  scoreboard still lists five a team.
- A player left past a team's fifth place moves into the first place that
  frees up, so the scoreboard lists them again.
- Pausing and unpausing a private match no longer leaves the scoreboard at
  zero until play resumes.

## 0.4.0 (2026-12-03)

### Changes
- Hosting through playit.gg
  - Launcher: a "Use playit.gg" option for when ports can't be opened
    (Starlink, mobile, carrier-grade NAT). Paste the UDP tunnel's address;
    the ? next to it explains how to set the tunnel up.
  - Server: `--public-addr host:port[,…]` (or `host:first-last`) tells
    EchoVRCE where players reach each game server; one game server per
    address, UPnP off.
- Launcher: a Servers tab shows every running match: mode, map, score,
  players with team and ping, and a copyable lobby ID (from the server's new
  `--status-file`).
- Launcher: "Max at once" and "Kept running" are one setting, Game servers:
  all of them run, waiting for players.
- Launcher: faster player updates are on by default.
- Players are no longer kicked when the backend reports it lost their
  connection to it (reject code Disconnected).
- Combat, Fission: the pillars rise when shot.

## 0.3.9 (2026-12-01)

### Changes
- Gun heat for every gun, fewer announcer calls, goals before saves
  - Gun heat: other players' heat meters cool at each gun's
    heat_cooling_rate after its delay, as native does (we used the venting
    rate, 3-4x faster, so only PULSAR ever showed an overheat). A RIFLE
    burst adds two shots' heat, and an overheat drains at the gun's
    overheat venting rate before reaching 0.
  - Arena announcer: a clear is judged where the throw crosses centre,
    uncaught, still at 5 m/s, and not off a headbutt. Forward passes,
    flicks and dropped discs in the own end no longer count. Punch calls
    play at most once every 15 s; rampage calls are unchanged.
  - Arena disc: if the shooter's late states show the disc was in the
    goal before a goalie's catch, the goal counts instead of the save.
  - Combat: the server no longer sends the countdown and capture point
    announcer lines; the clients' own scripts say them, and every line
    was playing twice.
  - Grenades held after their release are not refunded early.

## 0.3.8 (2026-11-30)

### Changes
- Loadouts are saved again 20 s and 40 s after the last change

## 0.3.7 (2026-11-27)

### Changes
- Quest players' cosmetics are saved
- Loadouts of any length are kept, shown and saved

## 0.3.6 (2026-11-26)

### Changes
- Loadout saves reach nakama, player names in the log
- Log: a player's name and id when they are identified
- Loadout saves reach nakama as its protobuf save

## 0.3.5 (2026-11-26)

### Changes
- Capture point announcer lines
- Capture point: "point unlocking in", "contested", "captured" and "stolen" play
  - "point unlocking in" with 7 s of lock left, then five .. one;
  - "point contested" once both teams have been on the unlocked point for
    0.25 s, once per contention and at most every 5 s;
  - on a change of hands, "point captured" to the new holder's team and
    spectators, "point stolen" to the other team.

## 0.3.4 (2026-11-26)

### Changes
- Respawn fix and native combat announcer lines
- Respawn: no capturing or damage before the body reaches the spawn
- Combat announcer: native's payload lines play, extra lines removed

## 0.3.3 (2026-11-25)

### Changes
- Launcher no longer uses CPU while hidden to the tray
- Launcher: no CPU use while hidden to the tray
  - Hidden to the tray, the launcher kept one CPU core busy until shown again (worst on PCs using Windows' software renderer): the redraw that hiding asks for never reached the hidden window, so the window's event loop kept polling for it. While hidden, the launcher now delivers that redraw itself and goes idle

## 0.3.2 (2026-11-25)

### Changes
- Guns and overheat show for everyone, OVERCHARGE works in full lobbies
  - Every player's gun heat is sent from the moment they join, in matches and in the lobby, as native does; it was only sent after a player's first shot and never in the lobby, so other players' guns stayed hidden or stuck on PULSAR and no overheat showed
  - OVERCHARGE: each player gets their own heal bubble settings back on entering the combat area; the server kept only the last sender's, so in a full lobby OVERCHARGE never started and its tac mod stayed stuck
  - DETONATOR blasts are logged with where they went off, how fresh that position was and how far the nearest dummy was
  - Heal bubbles the server does not know are logged

## 0.3.1 (2026-11-25)

### Changes
- Security hardening, faster player updates (experimental), even server frames
  - Accounts: salted PBKDF2 password hashes (old SHA-256 ones upgraded at login), lockout after 5 wrong passwords (1 min, doubling to 1 h), 20 new accounts an hour per address, --require-password
  - Admin endpoints: POST only, from this machine, Host localhost and an X-ERS-Admin header; /status hides private lobbies from other machines
  - /fleet: remote game servers need --fleet-token; a game server only changes its own lobbies and its own players' stats
  - Moderator team and -moderateuser into private or locked lobbies only for --moderators
  - Limits: 32 service connections per address, 8 MiB of unread replies, resource names, stat sizes, fragment buffers; VeilNet answers strangers once
  - Profile updates can no longer abort the process with a non-object value
  - Per-link packet rates and relay waits in the 30 s link log
  - Event drive: no 10 ms service pass; timed work wakes at its own deadline, state checks ride on the server frames
  - Relayed player state goes out --relay-hold-us (500) after it arrives, paced to one early packet per client frame
  - No server frames while nobody is connected
  - Launcher: "Faster player updates (experimental)", off by default
  - Ticks land just after each wire frame boundary: drifting against the wire clock, up to 11% of frames were skipped then sent two at once
  - Pings and the link log run on wall time, so a skipped frame no longer drops them
  - 30 s frame cadence log (gaps, repeats, bursts)
  - --probe-udp joins over UDP, plays and reports state age, arrival gaps, hitches and bandwidth
  - --probe-delay-ms, --probe-jitter-ms, --probe-loss-pct simulate a bad network

## 0.3.0 (2026-11-24)

### Changes
- EchoCombat-only gear hidden from players without the mod
  - Players without EchoCombat no longer see UMBRAL VEIL, OVERCHARGE, NEUTRON or DRONE in the loadout terminal
- EchoCombat players get their own gear tables first
  - A game that asks for its gear tables before VeilNet has recognised it waits up to 2.5 s; EchoCombat games then get EchoCombat's tables first instead of the stock ones (which left their EchoCombat guns and gear missing)
  - Games without EchoCombat still get the stock tables, at most 2.5 s later while loading

## 0.2.9 (2026-11-24)

### Changes
- THREAT SCANNER pings reach teammates
  - Each THREAT SCANNER ping goes to its user's teammates (the server used to drop them)
- Every network message named
  - docs/network-messages.md lists all 146 message types in the native recordings, with names, sizes, and whether this server handles and sends them
- Release notes keep each change on its own line
  - A commit message with no blank line after its title is split into its bullets
  - The 0.2.8 changelog entry is rewritten as separate changes

## 0.2.8 (2026-11-24)

### Fixed
- Fission: a payload rolling back after checkpoint 1 stops at the bottom of
  the lift. It used to roll back up the lift to the checkpoint.

### Added
- Gun heat: each player's heat meter is sent as native's server sends it, up
  with each shot, down after the gun's cooldown, empty after an overheat
  (an approximation of native's; player slots 0-9).
- Automatic builds and releases on GitHub: raising the version on main builds
  Windows and Linux, runs the tests and publishes the release. Release notes
  come from this file, or from the commit messages since the last release.

## 0.2.7 (2026-11-24)

### Fixed
- **STUN FIELD** works as native: the bubble rides on its grenade for its
  whole 6 seconds and stuns whoever it reaches. It no longer jumps to the
  thrower's next ordnance or another object and stuns people far from it.
- Dyson and Combustion: the server sends the match area's off-map object set
  (three objects under the map) every other frame, as native does. It was
  never sent on these maps.
- A player leaving a combat match has their gear bits cleared for everyone,
  as native does.

### Changed
- **OVERCHARGE:** linked teammates can't die for 6.5 seconds (was 5), and its
  user's hits deal +1.5 on the body and +2.5 on the head (were +1 and +2).
- Players without EchoCombat no longer see an ENERGY BARRIER where someone
  used UMBRAL VEIL or NEUTRON (and their shots no longer stop on it).
  NEUTRON's stun still hits them. For UMBRAL
  VEIL they get the stock DETONATOR smoke at the veil instead (a puff every
  2 seconds for the veil's 8), since only EchoCombat can draw the veil itself.
- UMBRAL VEIL no longer counts as a barrier on the server: it stops no blasts
  and takes no damage, as in EchoCombat.

### Added
- A log line for each stun-field hit: thrower, victim, distance from the
  field, its age, and whether it was following its grenade.
- A recharge safety net: a tac mod still in use well past its duration
  (its duration plus 30 seconds) gets its cooldown from the server, and a
  thrown ordnance not given back 5 seconds after its lifetime and cooldown
  gets its refund. Each is logged as a warning.
- **Rejoins:** the server holds a player's stats for 90 seconds after they
  leave a match. If they come back in that time, they get their stats back
  on the scoreboard, in the team totals and for the end-of-match awards and
  XP, and their old team if it has room.
- **Lag compensation for blasts:** DETONATOR, METEOR and COMET blasts also
  hit a player where the thrower's game showed them (up to 250 ms back, by
  the thrower's ping), not only where they are now. Bullet hits were already
  measured this way.
- **Even teams in public matches:** a joiner asking for the bigger team goes
  on the smaller one, and nobody can switch onto a team that would outnumber
  the other. Private matches are unchanged.

### Known issues
- Other players' guns don't show in their hands. Not fixed yet.
- Props and the disc held by others look less smooth than on native. The
  relay measures the same as native; native runs at 120 Hz, so try the
  frame rate slider at 120.

## 0.2.6 (2026-11-23)

### Changed
- The default frame rate is now 120 Hz, for the server (`--frame-hz`) and the
  launcher. Player movement and the held disc used to go out only 20 times a
  second, which made bodies, grabs and saves feel late. A saved launcher
  setting keeps its own value.
- Atlas is told which maps a server hosts when some are excluded
  (`--exclude-maps`), so the matchmaker skips this server for those maps
  instead of the server refusing the match after it was assigned.

### Added
- Connection-quality logging: each player's ping, jitter, packet loss, late
  packets and resends every 30 seconds and when they leave.
- Contested-grab logging in arena: when a grab loses to someone who got the
  disc less than 200 ms earlier, both players' pings and the gap are logged.

### Fixed
- **INSTANT REPAIR** now heals when it is thrown, not only when it is let go
  of, and heals around the grenade itself instead of where an older grenade
  was.
- **STUN FIELD** follows its grenade as it rolls. It used to stay for its whole
  6 seconds where the grenade was thrown, often the thrower's hand, so it
  stunned people nowhere near the visible field.
- **Countdown:** on capture maps the announcer counts all the way from ten to
  one. It stopped at six.
- **Payload checkpoints** count when the payload is let go of just short of
  them (within 0.35 m). Players saw it reach the checkpoint, but the server's
  payload had stopped slightly behind, so it only counted on the next push.
- **Payload dive bombing:** the payload always stays level. It pitched
  nose-down at the edge of Fission's lift.
- Launcher: no longer redraws while hidden in the tray.

### Known issues
- Other players' guns sometimes don't show in their hands. Not fixed yet.

## 0.2.5 (2026-11-22)

### Changed
- The server's network code is now its own (packet encryption, message
  format, name hashes, backend messages). It replaces the nevr crates and was
  checked byte for byte against them. No `protoc` needed to build.

### Fixed
- A STUN FIELD never stuns its own thrower.
- Players joining a match that has already finished are let in and sent back
  to the lobby. A match left with only spectators sends them back too.
- The log warns when a player has no cease-fire value.

## 0.2.4 (2026-11-21)

### Added
- Fission's checkpoint and track events: the lift, doors, gates and the end.
- Arena sends a goal log to Atlas at each goal, so its match score is right.
- Logs for kills and INSTANT REPAIR.

### Fixed
- REPAIR MATRIX heals everyone within 8 m, without needing line of sight.
- Health updates carry the direction a shot came from.
- Cease fire follows each player's reported generation, and unknown loadout
  requests go to the owner.
- Joins are refused once a public match is over, and no award is given twice.
- The payload stays level on Fission's vertical drop.

## 0.2.3 (2026-11-21)

### Added
- Launcher updates drain the servers first (lock running matches, stop idle
  ones), install, restart them, then restart the launcher.
- Kicks from nakama and Atlas take effect at once.
- Players without EchoCombat get the stock gear tables.
- Fission's end-game pillars rise after 50 damage and come back down with full
  health 25 seconds later. They never break.

### Fixed
- Combat matches send every player's cease-fire value, as native does: guns
  unfold, ordnance stays, tac mods recharge.
- STUN FIELD, ARC MINE and NEUTRON stun in matches. ARC MINE uses its own
  blast.
- DETONATOR damage to barriers fades out at 3 m, not 2.5 m.
- Dyson and Surge barrier health and damage checked against native.

## 0.2.1 (2026-11-20)

### Added
- Team-only voice: off in public matches, on by default in private ones, until
  the match is over.
- Host defaults for every private arena rule.
- About 140 more arena announcer lines: dunks, bounce shots, hat tricks,
  assists, punches, rampages, clears, posts, near misses, jousts and loose-disc
  possession.
- Capture-point entry sounds per player, and Gauss's door event after
  checkpoint 1.

## 0.2.0 (2026-11-20)

### Added
- UPnP port forwarding for game servers and the hub (`--no-upnp` turns it off).
- Server-side cheat checks (`--cheat-checks off|log|enforce`): damage, fire
  rate, hits far from the victim or through walls, speed and throws.

### Fixed
- Players who rejoin can be hurt again.
- COMET hits use COMET's barrier multiplier.
- REPAIR MATRIX no longer repeats its hit sound, and OVERCHARGE's cheat death
  happens once per use.

## 0.1.7 (2026-11-19)

### Added
- Arena match rules split into public, private and both in the settings page.
  Private matches start from the private values, and the RULES screen still
  changes them.
- Goalie ping advantage, on or off separately for public and private matches.
  A defender's grab near their own goal wins over an opponent's grab that came
  in less than the defender's round trip earlier.
- Arena award Bruiser (stuns). Combat sends MVP, Guard, Defender, Specialist
  and Cannoneer, like native.
- Private combat: the ready button toggles, restart requests from every team
  restart the match, and the end screen offers a rematch or the lobby.
- Arena announcer calls for saves, interceptions, steals and goals, picked from
  the game's own tables.

### Changed
- The payload moves at one speed along the whole track, faster only with more
  attackers.

### Fixed
- A throw's release no longer counts as a bounce, so most goals are no longer
  called bounce shots.
- Cease fire for lobby slots 10 to 15.

## 0.1.6 (2026-11-19)

### Added
- Lobby: quarter-court goal worth 2 or 3 points, all 11 combat-room barriers,
  and the level scripts' events relayed between players.
- Arena: native sudden-death sequence. The disc stays live at time up.
- Combat: native explosion targeting and whole-body damage.

### Fixed
- Lobby: every player gets their own cease fire, and only the brawler room
  lifts it. Late joiners could stun and block anywhere.
- Arena: mercy ends the match instantly.

## 0.1.5 (2026-11-18)

- Version bump.

## 0.1.4 (2026-11-16 to 2026-11-17)

### Added
- Combat matches on all four maps (Dyson, Combustion, Fission, Gauss), rebuilt
  from native recordings: round flow, capture points, the payload, barriers,
  war rooms, stats and XP.
- End-of-match awards (MVP, goals, passes, catches) and tier XP for goals,
  assists and saves.
- Frame rate up to 240 Hz, changeable while games run.
- Public matches lock to new players in the last minute and once over.
- Punching and blocking in the lobby's brawler room.
- IPv6 support, so players can reach hosts behind CGNAT.
- Launcher updates come from echo-vrce/Echo-RS.

### Fixed
- Match timing runs on real time, so high frame rates no longer slow games
  down.
- Orange goals play orange's celebration.

## 0.1.3 (2026-11-16)

### Fixed
- A headbutted disc is shown to everyone.
- The spectator HUD's disc speed after a goal no longer reads 0 m/s.
- Gear stations are freed 3.5 seconds after leaving the lobby's combat area.

## 0.1.2 (2026-11-16)

### Fixed
- A caught or headbutted disc no longer snaps back: only the current holder's
  disc is forwarded.

### Added
- `--decode-netrec` turns a NetRecorder folder into a message list.

## 0.1.1 (2026-11-16)

### Added
- Lobby props, discs and the Fury transport.
- Bullet damage, kills and automatic respawn.
- Launcher with updates from GitHub releases, a debug logging setting and a
  frame rate slider.

## 0.1.0 (2026-11-12)

- First release: a standalone, all-Rust Echo VR server with its own login,
  config and matchmaking services and its own game-server engine.
