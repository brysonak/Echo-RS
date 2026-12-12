//! Match replays: the server's replay options, and "Send to replay bot",
//! which links this launcher to the bot through Discord's own Authorise page.
//!
//! Linking: the launcher asks the bot for a link and a poll secret
//! (`POST /replays/link/start`), opens the link in the browser (Discord's
//! Authorise page, identify only), and polls with the secret, which the
//! browser never sees (`POST /replays/link/poll`). Once the hoster has
//! authorised, the bot hands over their key once. It is kept in
//! `replay-key.json` next to the launcher and reaches the server only as
//! `ERS_REPLAY_KEY` in its environment, never on its command line.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use serde::{Deserialize, Serialize};

/// The replay bot (the Echo-RS replay bot's service).
pub const BOT_URL: &str = "https://sparkapi-production-e6df.up.railway.app/replays";

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Which {
    All,
    Public,
    Private,
}

impl Which {
    pub fn arg(self) -> &'static str {
        match self {
            Which::All => "all",
            Which::Public => "public",
            Which::Private => "private",
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Replays {
    /// Record arena matches.
    pub on: bool,
    pub hz: u32,
    pub which: Which,
    /// Matches shorter than this (s) are not kept.
    pub min_secs: u32,
    /// Older replays are deleted (0: kept).
    pub keep_days: u32,
    /// Send each kept replay to the replay bot (needs a linked key). The
    /// posts name the server after the Discord account that linked it.
    pub upload: bool,
}

impl Default for Replays {
    fn default() -> Self {
        Self { on: false, hz: 60, which: Which::All, min_secs: 60, keep_days: 0, upload: false }
    }
}

pub fn dir() -> PathBuf {
    super::exe_dir().join("replays")
}

fn key_path() -> PathBuf {
    super::exe_dir().join("replay-key.json")
}

/// The key the bot gave this launcher, and whose Discord it is.
#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct Linked {
    pub key: String,
    pub user: String,
}

pub fn load_key() -> Option<Linked> {
    let l: Linked = serde_json::from_str(&std::fs::read_to_string(key_path()).ok()?).ok()?;
    valid_key(&l.key).then_some(l)
}

fn save_key(l: &Linked) -> std::io::Result<()> {
    std::fs::write(key_path(), serde_json::to_string_pretty(l).unwrap_or_default())
}

pub fn forget_key() {
    let _ = std::fs::remove_file(key_path());
}

/// `erk_<id>.<secret>`, as the bot makes them.
fn valid_key(k: &str) -> bool {
    let ok = |s: &str, n: usize| s.len() >= n && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    k.strip_prefix("erk_").and_then(|r| r.split_once('.')).is_some_and(|(id, secret)| ok(id, 8) && ok(secret, 32))
}

/// Server flags for these options (the key goes in the environment).
pub fn args(r: &Replays, linked: Option<&Linked>) -> Vec<String> {
    if !r.on {
        return Vec::new();
    }
    let mut a = vec![
        "--replay-dir".into(),
        dir().display().to_string(),
        "--replay-hz".into(),
        r.hz.clamp(1, 240).to_string(),
        "--replay-matches".into(),
        r.which.arg().into(),
        "--replay-min-secs".into(),
        r.min_secs.to_string(),
        "--replay-keep-days".into(),
        r.keep_days.to_string(),
    ];
    if r.upload && linked.is_some() {
        a.extend(["--replay-bot-url".into(), BOT_URL.into()]);
    }
    a
}

/// Where a link to the bot stands.
#[derive(Clone, Debug, Default)]
pub enum Link {
    #[default]
    Idle,
    /// Asking the bot for a link.
    Starting,
    /// Waiting for the hoster to authorise in the browser.
    Waiting { url: String },
    Done(Linked),
    Failed(String),
}

pub type LinkState = Arc<Mutex<Link>>;

/// Starts linking on a thread of its own: the browser opens on Discord's
/// Authorise page, and the state turns to Done once the hoster says yes.
pub fn start_link(state: &LinkState, ctx: &egui::Context) {
    *state.lock().expect("link") = Link::Starting;
    let (state, ctx) = (state.clone(), ctx.clone());
    std::thread::spawn(move || {
        let r = link(&state, &ctx);
        let mut s = state.lock().expect("link");
        *s = match r {
            Ok(l) => match save_key(&l) {
                Ok(()) => Link::Done(l),
                Err(e) => Link::Failed(format!("Could not save the key: {e}")),
            },
            Err(e) => Link::Failed(e),
        };
        ctx.request_repaint();
    });
}

fn link(state: &LinkState, ctx: &egui::Context) -> Result<Linked, String> {
    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(20)).build();
    let start = json(post(&agent, "start", serde_json::json!({})).map_err(reach)?)
        .ok_or_else(|| "The replay bot sent something unexpected.".to_string())?;
    let field = |k: &str| start.get(k).and_then(|v| v.as_str()).map(str::to_string);
    let (Some(id), Some(poll), Some(url)) = (field("link_id"), field("poll"), field("url")) else {
        return Err("The replay bot sent something unexpected.".into());
    };
    // Only ever the bot's own address, which sends the browser to Discord.
    if !url.starts_with(&format!("{BOT_URL}/link/go/")) {
        return Err("The replay bot sent an unexpected link.".into());
    }
    ctx.open_url(egui::OpenUrl::new_tab(&url));
    *state.lock().expect("link") = Link::Waiting { url };
    ctx.request_repaint();
    let until = Instant::now() + Duration::from_secs(600);
    while Instant::now() < until {
        std::thread::sleep(Duration::from_secs(2));
        if matches!(*state.lock().expect("link"), Link::Idle) {
            return Err("Cancelled.".into());
        }
        match post(&agent, "poll", serde_json::json!({ "link_id": id, "poll": poll })) {
            Ok(r) if r.status() == 200 => {
                let v = json(r).ok_or_else(|| "The replay bot sent something unexpected.".to_string())?;
                let key = v.get("key").and_then(|k| k.as_str()).unwrap_or_default().to_string();
                if !valid_key(&key) {
                    return Err("The replay bot sent a malformed key.".into());
                }
                let user = v.get("user").and_then(|k| k.as_str()).unwrap_or("?").chars().filter(|c| !c.is_control()).take(40).collect();
                return Ok(Linked { key, user });
            }
            Ok(_) => {} // 202: not authorised yet
            Err(ureq::Error::Status(404, _)) => return Err("The sign-in link ran out. Try again.".into()),
            Err(e @ ureq::Error::Status(403, _)) => return Err(reach(e)),
            Err(ureq::Error::Status(code, _)) => return Err(format!("The replay bot answered {code}.")),
            Err(_) => {} // a blip: keep trying
        }
    }
    Err("Nobody authorised within 10 minutes. Try again.".into())
}

fn reach(e: ureq::Error) -> String {
    match e {
        // The bot says why (`{"detail": ...}`), in plain words.
        ureq::Error::Status(code, r) => json(r)
            .and_then(|v| v.get("detail").and_then(|d| d.as_str()).map(|d| d.chars().filter(|c| !c.is_control()).take(160).collect::<String>()))
            .map_or_else(|| format!("The replay bot answered {code}."), |d| format!("The replay bot: {d}.")),
        ureq::Error::Transport(_) => "Can't reach the replay bot.".into(),
    }
}

fn post(agent: &ureq::Agent, what: &str, body: serde_json::Value) -> Result<ureq::Response, ureq::Error> {
    agent.post(&format!("{BOT_URL}/link/{what}")).set("Content-Type", "application/json").send_string(&body.to_string())
}

fn json(r: ureq::Response) -> Option<serde_json::Value> {
    serde_json::from_str(&r.into_string().ok()?).ok()
}
