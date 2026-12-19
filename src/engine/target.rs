//! Which running games a host command is for: every one, or those named by
//! their game server's UDP port or their lobby id (both are in the status
//! file, `--status-file`). Used by god voice (`god-target`) and the
//! per-game rule changes (`game-rule`).

use std::sync::{Arc, OnceLock};

use tokio::sync::broadcast;
use uuid::Uuid;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Target {
    #[default]
    All,
    /// Ports or lobby ids (a lobby id's first 8+ hex digits are enough).
    Some(Vec<String>),
}

impl Target {
    /// `all` (or `*`, or nothing), else a list split on commas or spaces.
    pub fn parse(s: &str) -> Self {
        let names: Vec<String> = s.split([',', ' ']).map(str::trim).filter(|x| !x.is_empty()).map(str::to_ascii_lowercase).collect();
        if names.is_empty() || names.iter().any(|n| n == "all" || n == "*") { Target::All } else { Target::Some(names) }
    }

    pub fn matches(&self, port: u16, lobby: Option<Uuid>) -> bool {
        match self {
            Target::All => true,
            Target::Some(names) => names.iter().any(|n| {
                n.parse::<u16>().is_ok_and(|p| p == port)
                    || lobby.is_some_and(|l| {
                        let id = l.to_string();
                        n.len() >= 8 && (id == *n || id.starts_with(n.as_str()) || id.replace('-', "").starts_with(n.as_str()))
                    })
            }),
        }
    }
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Target::All => f.write_str("all"),
            Target::Some(n) => f.write_str(&n.join(",")),
        }
    }
}

/// A host command for one or more running games.
#[derive(Clone, Debug)]
pub enum GameCmd {
    /// An arena match's rule (`rules::API_NAMES`, case ignored) set now, as
    /// if a player had set it on the RULES screen.
    Rule { name: String, value: i32 },
    /// The match's own balance changes (as the Balance tab's file: document
    /// -> partial object), on top of the server's; replaces any it had.
    /// Combat, arena and the social lobby alike.
    Balance(serde_json::Map<String, serde_json::Value>),
    /// `open-doors TARGET`: a Gauss match's doors for the checkpoints the
    /// payload has reached, sent again (doors that stayed shut).
    OpenDoors,
}

fn channel() -> &'static broadcast::Sender<Arc<(Target, GameCmd)>> {
    static TX: OnceLock<broadcast::Sender<Arc<(Target, GameCmd)>>> = OnceLock::new();
    TX.get_or_init(|| broadcast::channel(64).0)
}

/// For each game server: host commands as they come.
pub fn subscribe() -> broadcast::Receiver<Arc<(Target, GameCmd)>> {
    channel().subscribe()
}

/// How many game servers took it (0: none running).
pub fn send(to: Target, cmd: GameCmd) -> usize {
    channel().send(Arc::new((to, cmd))).unwrap_or(0)
}

/// `game-rule TARGET NAME... VALUE`: the rule name may have spaces
/// (`ROUND COUNT`); `on`/`off` and `true`/`false` are 1 and 0.
pub fn parse_game_rule(line: &str) -> Option<(Target, GameCmd)> {
    let mut w = line.split_whitespace();
    if w.next()? != "game-rule" {
        return None;
    }
    let target = Target::parse(w.next()?);
    let rest: Vec<&str> = w.collect();
    let (value, name) = rest.split_last()?;
    let value = match value.to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" => 1,
        "off" | "false" | "no" => 0,
        v => v.parse::<f64>().ok()?.round() as i32,
    };
    let name = name.join(" ");
    (!name.is_empty()).then_some((target, GameCmd::Rule { name, value }))
}

/// `game-balance TARGET {JSON}`: the JSON is the rest of the line (`{}`:
/// back to the server's own).
pub fn parse_game_balance(line: &str) -> Option<(Target, GameCmd)> {
    let rest = line.trim_start().strip_prefix("game-balance")?;
    let rest = rest.trim_start();
    let (target, json) = rest.split_once(char::is_whitespace)?;
    let serde_json::Value::Object(m) = serde_json::from_str(json.trim()).ok()? else { return None };
    Some((Target::parse(target), GameCmd::Balance(m)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_name_games_by_port_or_lobby() {
        let l = Uuid::parse_str("14bef87e-3c5b-45d9-b485-8fabe2656c7a").unwrap();
        assert!(Target::parse("all").matches(6792, None));
        assert!(Target::parse("").matches(6792, Some(l)));
        let t = Target::parse("6793, 6795");
        assert!(t.matches(6793, Some(l)) && t.matches(6795, None) && !t.matches(6792, Some(l)));
        assert!(Target::parse("14bef87e").matches(1, Some(l)));
        assert!(Target::parse("14BEF87E-3C5B-45D9-B485-8FABE2656C7A").matches(1, Some(l)));
        assert!(!Target::parse("14be").matches(1, Some(l)), "too short to be a lobby id");
        assert!(!Target::parse("deadbeef").matches(1, Some(l)));
    }

    #[test]
    fn game_rule_lines() {
        let (t, GameCmd::Rule { name, value }) = parse_game_rule("game-rule 6793 ROUND COUNT 5").unwrap() else { panic!() };
        assert_eq!((t, name.as_str(), value), (Target::Some(vec!["6793".into()]), "ROUND COUNT", 5));
        let (_, GameCmd::Rule { name, value }) = parse_game_rule("game-rule all overtime off").unwrap() else { panic!() };
        assert_eq!((name.as_str(), value), ("overtime", 0));
        assert!(parse_game_rule("game-rule 6793 5").is_none(), "no rule name");
        assert!(parse_game_rule("rules-reload").is_none());
    }

    #[test]
    fn game_balance_lines() {
        let (t, GameCmd::Balance(m)) = parse_game_balance(r#"game-balance 6792 {"mp_arena_punch": {"a b": 2}}"#).unwrap() else { panic!() };
        assert_eq!(t, Target::Some(vec!["6792".into()]));
        assert_eq!(m["mp_arena_punch"]["a b"], 2);
        assert!(parse_game_balance("game-balance 6792 {}").is_some());
        assert!(parse_game_balance("game-balance 6792 [1]").is_none());
        assert!(parse_game_balance("game-balance 6792").is_none());
    }
}
