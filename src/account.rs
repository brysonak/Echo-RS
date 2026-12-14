//! The host's EchoVRCE account, signed in with Discord instead of a password
//! (`--account-file`).
//!
//! The file holds a refresh token from a device code the host approved on
//! echovrce.com (the VM app and the launcher get one). From it the server
//! mints a session (about an hour long) whenever one is needed and sends it
//! as `Authorization: Bearer` on each ServerDB registration, on EchoVRCE's
//! token route (`ws://g.echovrce.com:80/nevr`), as nEVR's game servers do
//! (nevr-runtime `docs/adr/0001-serverdb-token-auth.md`).
//!
//! The refresh token changes with every renewal, so the file is written
//! again each time (only the owner can read it). Renewals are one at a time:
//! two at once would both spend the same refresh token. A refresh token not
//! used for 30 days runs out: sign in again then.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tracing::{info, warn};

/// EchoVRCE's web app's settings: where its API is and its public HTTP key.
const CONFIG_URL: &str = "https://echovrce.com/config.json";
const DEFAULT_API: &str = "https://g.echovrce.com/v2";
/// EchoVRCE's ServerDB token route (nEVR's `services.serverdb_uri`).
pub const TOKEN_ROUTE: &str = "ws://g.echovrce.com:80/nevr";
/// A session with less than this left is renewed first.
const MARGIN_S: i64 = 300;

/// EchoVRCE refused the sign-in: only signing in with Discord again helps,
/// so trying again (a service restart) would only be refused again.
#[derive(Debug)]
pub struct SignedOut(pub String);

impl std::fmt::Display for SignedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SignedOut {}

/// What the file keeps. Only `refresh_token` is needed; the rest says whose
/// it is (shown by the VM app) and is never secret.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    pub refresh_token: String,
    pub discord_id: String,
    pub username: String,
    /// The API and HTTP key to use instead of echovrce.com's published ones.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub api: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub http_key: String,
}

impl std::fmt::Debug for Saved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Saved").field("discord_id", &self.discord_id).field("username", &self.username).finish_non_exhaustive()
    }
}

struct State {
    path: PathBuf,
    saved: Saved,
    /// The session now, and when it runs out (Unix seconds).
    token: Option<(String, i64)>,
}

static ACCOUNT: OnceLock<Mutex<State>> = OnceLock::new();

/// Reads the account file. Called once at start.
pub fn load(path: &Path) -> Result<Saved> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading the account file {}", path.display()))?;
    let saved: Saved = serde_json::from_str(&text).context("the account file isn't the JSON it should be")?;
    if saved.refresh_token.is_empty() {
        return Err(SignedOut("the account file has no sign-in: sign in with Discord again".into()).into());
    }
    let _ = ACCOUNT.set(Mutex::new(State { path: path.to_path_buf(), saved: saved.clone(), token: None }));
    Ok(saved)
}

/// Whether the servers sign in with the account file.
pub fn in_use() -> bool {
    ACCOUNT.get().is_some()
}

/// A session good for at least five more minutes, renewed when due.
pub async fn bearer() -> Result<String> {
    let Some(m) = ACCOUNT.get() else { bail!("no account file") };
    let mut st = m.lock().await;
    let now = unix_now();
    if let Some((t, exp)) = &st.token
        && exp - now > MARGIN_S
    {
        return Ok(t.clone());
    }
    let saved = st.saved.clone();
    let (token, refresh) = tokio::task::spawn_blocking(move || renew(&saved)).await.context("renewing the session")??;
    let exp = jwt_exp(&token).unwrap_or(now + 3600);
    if let Some(r) = refresh.filter(|r| *r != st.saved.refresh_token) {
        st.saved.refresh_token = r;
        if let Err(e) = write_private(&st.path, &serde_json::to_vec_pretty(&st.saved)?) {
            // The old refresh token is spent: the next start can't sign in.
            warn!(error = %e, file = %st.path.display(), "could not keep the renewed sign-in: sign in with Discord again before the next start");
        }
    }
    info!(minutes = (exp - now) / 60, "EchoVRCE session renewed");
    st.token = Some((token.clone(), exp));
    Ok(token)
}

/// The URL a registration dials with the session: EchoVRCE's token route
/// with what the configured address (`upstream`) says about where to host
/// (`guilds`, `regions`), as nEVR sends them; its Discord ID and password
/// stay out. An address already on a token route (`/nevr`) is kept whole.
pub fn route(upstream: Option<&str>) -> String {
    let Some(u) = upstream else { return TOKEN_ROUTE.to_string() };
    let (base, query) = u.split_once('?').unwrap_or((u, ""));
    if base.trim_end_matches('/').ends_with("/nevr") && !query.contains("password=") {
        return u.to_string();
    }
    let keep: Vec<&str> = query.split('&').filter(|kv| matches!(kv.split('=').next(), Some("guilds" | "regions"))).collect();
    if keep.is_empty() { TOKEN_ROUTE.to_string() } else { format!("{TOKEN_ROUTE}?{}", keep.join("&")) }
}

/// A Discord guild the account is in on EchoVRCE.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Guild {
    /// The Discord server ID (what `guilds=` takes).
    pub id: String,
    pub name: String,
    /// Has the guild's server host role: EchoVRCE lets the account's game
    /// servers host for it.
    pub host: bool,
}

/// The guilds the signed-in account is in, and which it can host for (as
/// EchoVRCE decides at registration: the guild's server host role).
pub async fn guilds() -> Result<Vec<Guild>> {
    let token = bearer().await?;
    let saved = match ACCOUNT.get() {
        Some(m) => m.lock().await.saved.clone(),
        None => bail!("no account file"),
    };
    tokio::task::spawn_blocking(move || guilds_with(&saved, &token)).await.context("listing guilds")?
}

fn guilds_with(saved: &Saved, token: &str) -> Result<Vec<Guild>> {
    let (base, _) = api(saved)?;
    let uid = claims(token).and_then(|c| c.get("uid").and_then(Value::as_str).map(str::to_string)).context("the session has no user ID")?;
    let get = |url: &str| -> Result<Value> {
        let r = ureq::get(url).timeout(Duration::from_secs(20)).set("Authorization", &format!("Bearer {token}")).call();
        match r {
            Ok(resp) => resp.into_string().ok().and_then(|t| serde_json::from_str(&t).ok()).context("EchoVRCE's answer wasn't JSON"),
            Err(ureq::Error::Status(code, _)) => bail!("EchoVRCE answered {code}"),
            Err(e) => bail!("EchoVRCE couldn't be reached: {e}"),
        }
    };
    // The account's guild groups.
    let mut groups: Vec<Value> = Vec::new();
    let mut cursor = String::new();
    for _ in 0..20 {
        let mut url = format!("{base}/user/{}/group?limit=100", urlencode(&uid));
        if !cursor.is_empty() {
            url += &format!("&cursor={}", urlencode(&cursor));
        }
        let page = get(&url)?;
        groups.extend(member_guild_groups(&page));
        cursor = page.get("cursor").and_then(Value::as_str).unwrap_or_default().to_string();
        if cursor.is_empty() {
            break;
        }
    }
    if groups.is_empty() {
        return Ok(Vec::new());
    }
    // Their role lists (who has which role), from EchoVRCE's guildgroup RPC.
    let ids: Vec<&str> = groups.iter().filter_map(|g| g.get("id").and_then(Value::as_str)).collect();
    let answer = get(&format!("{base}/rpc/guildgroup?ids={}", urlencode(&ids.join(","))))?;
    let full: Value = match answer.get("payload") {
        Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(Value::Null),
        Some(v) => v.clone(),
        None => answer,
    };
    Ok(guilds_from(&groups, &full, &uid))
}

/// Pure: the guild groups (`lang_tag` "guild") the account is a member of
/// (not just invited or asking) in a `/user/{id}/group` page.
fn member_guild_groups(page: &Value) -> Vec<Value> {
    let Some(list) = page.get("user_groups").and_then(Value::as_array) else { return Vec::new() };
    list.iter()
        .filter(|ug| ug.get("state").and_then(Value::as_i64).unwrap_or(0) <= 2)
        .filter_map(|ug| ug.get("group"))
        .filter(|g| g.get("lang_tag").and_then(Value::as_str) == Some("guild"))
        .cloned()
        .collect()
}

/// Pure: the guilds, from the groups and the guildgroup RPC's answer
/// (`guild_groups`: each with `guild_id`, `roles.server_host` and
/// `state.role_cache[role][user]`). Hosts first, then by name.
fn guilds_from(groups: &[Value], full: &Value, uid: &str) -> Vec<Guild> {
    let rpc: Vec<&Value> = full.get("guild_groups").and_then(Value::as_array).map(|a| a.iter().collect()).unwrap_or_default();
    let mut out: Vec<Guild> = groups
        .iter()
        .filter_map(|g| {
            let gid = g.get("id").and_then(Value::as_str)?;
            let meta: Value = g.get("metadata").and_then(Value::as_str).and_then(|m| serde_json::from_str(m).ok()).unwrap_or(Value::Null);
            let found = rpc.iter().find(|r| r.get("group").and_then(|x| x.get("id")).and_then(Value::as_str) == Some(gid));
            let id = found.and_then(|r| r.get("guild_id")).or_else(|| meta.get("guild_id")).and_then(Value::as_str).filter(|s| !s.is_empty())?.to_string();
            let name = g.get("name").and_then(Value::as_str).unwrap_or(&id).to_string();
            let host = found.is_some_and(|r| {
                let role = r.get("roles").and_then(|x| x.get("server_host")).and_then(Value::as_str).unwrap_or_default();
                !role.is_empty() && r.get("state").and_then(|s| s.get("role_cache")).and_then(|c| c.get(role)).and_then(|m| m.get(uid)).and_then(Value::as_bool).unwrap_or(false)
            });
            Some(Guild { id, name, host })
        })
        .collect();
    out.sort_by(|a, b| b.host.cmp(&a.host).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    out.dedup_by(|a, b| a.id == b.id);
    out
}

/// Where the guild list is kept for the launcher and the VM app: next to
/// the account file (nothing secret in it).
pub fn guilds_cache_path(account_file: &Path) -> PathBuf {
    let stem = account_file.file_stem().and_then(|s| s.to_str()).unwrap_or("account");
    account_file.with_file_name(format!("{stem}-guilds.json"))
}

/// (API base, HTTP key): the file's, else echovrce.com's published ones.
fn api(saved: &Saved) -> Result<(String, String)> {
    if !saved.api.is_empty() && !saved.http_key.is_empty() {
        return Ok((saved.api.trim_end_matches('/').to_string(), saved.http_key.clone()));
    }
    let cfg: Value = ureq::get(CONFIG_URL).timeout(Duration::from_secs(20)).call().context("echovrce.com couldn't be reached")?.into_string().ok().and_then(|t| serde_json::from_str(&t).ok()).context("echovrce.com's settings couldn't be read")?;
    let get = |k: &str| cfg.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    let base = match get("VITE_NAKAMA_API_BASE") {
        b if b.starts_with("https://") => b.trim_end_matches('/').to_string(),
        _ => DEFAULT_API.to_string(),
    };
    let key = get("VITE_NAKAMA_HTTP_KEY");
    if key.is_empty() {
        bail!("echovrce.com's settings have no API key");
    }
    Ok((base, key))
}

/// A new session from the refresh token: (session, the next refresh token).
fn renew(saved: &Saved) -> Result<(String, Option<String>)> {
    let (base, key) = api(saved)?;
    let url = format!("{base}/rpc/device/auth/refresh?unwrap&http_key={}", urlencode(&key));
    let r = ureq::post(&url).timeout(Duration::from_secs(20)).set("Content-Type", "application/json").send_string(&json!({ "refresh_token": saved.refresh_token }).to_string());
    let body: Value = match r {
        Ok(resp) => resp.into_string().ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null),
        Err(ureq::Error::Status(code, resp)) => {
            let body: Value = resp.into_string().ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
            let msg = body.get("message").or_else(|| body.get("error")).and_then(Value::as_str).unwrap_or("no details").chars().take(160).collect::<String>();
            if matches!(code, 400 | 401 | 403 | 404) {
                return Err(SignedOut(format!("EchoVRCE refused the sign-in ({code}: {msg}): sign in with Discord again")).into());
            }
            bail!("EchoVRCE didn't renew the session ({code}: {msg})");
        }
        Err(e) => bail!("EchoVRCE couldn't be reached: {e}"),
    };
    tokens_in(&body).context("EchoVRCE's answer had no session in it")
}

/// Pure: (session, refresh token) from an answer.
fn tokens_in(body: &Value) -> Option<(String, Option<String>)> {
    let s = |k: &str| body.get(k).and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_string);
    Some((s("token").or_else(|| s("access_token"))?, s("refresh_token").or_else(|| s("refreshToken"))))
}

/// Pure: a JWT's `exp`.
pub fn jwt_exp(token: &str) -> Option<i64> {
    claims(token)?.get("exp")?.as_i64()
}

/// Pure: a JWT's claims (unchecked: only to read whose and how long).
pub fn claims(token: &str) -> Option<Value> {
    let part = token.split('.').nth(1)?;
    serde_json::from_slice(&b64url(part)?).ok()
}

fn b64url(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        } as u32)
    };
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.trim_end_matches('=').bytes() {
        acc = (acc << 6) | val(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

fn urlencode(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Writes `data` to `path` readable by its owner only, whole or not at all.
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let mut f = o.open(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_guilds_come_from_the_server_host_role() {
        let page = json!({ "user_groups": [
            { "state": 2, "group": { "id": "g1", "name": "EML", "lang_tag": "guild", "metadata": "{\"guild_id\":\"111\"}" } },
            { "state": 2, "group": { "id": "g2", "name": "Echo VR Lounge", "lang_tag": "guild", "metadata": "{\"guild_id\":\"222\"}" } },
            { "state": 3, "group": { "id": "g3", "name": "Asked to join", "lang_tag": "guild", "metadata": "{\"guild_id\":\"333\"}" } },
            { "state": 2, "group": { "id": "g4", "name": "Not a guild", "lang_tag": "en" } },
        ]});
        let groups = member_guild_groups(&page);
        assert_eq!(groups.len(), 2);
        let full = json!({ "guild_groups": [
            { "guild_id": "111", "roles": { "server_host": "r1" }, "state": { "role_cache": { "r1": { "me": true } } }, "group": { "id": "g1" } },
            { "guild_id": "222", "roles": { "server_host": "r2" }, "state": { "role_cache": { "r2": { "someone": true } } }, "group": { "id": "g2" } },
        ]});
        let g = guilds_from(&groups, &full, "me");
        assert_eq!(g, vec![Guild { id: "111".into(), name: "EML".into(), host: true }, Guild { id: "222".into(), name: "Echo VR Lounge".into(), host: false }]);
        assert_eq!(guilds_cache_path(Path::new("/x/echovrce-account.json")), PathBuf::from("/x/echovrce-account-guilds.json"));
    }

    #[test]
    fn reads_a_session_and_its_claims() {
        // {"exp":1700000000,"usn":"host"}
        let t = "x.eyJleHAiOjE3MDAwMDAwMDAsInVzbiI6Imhvc3QifQ.y";
        assert_eq!(jwt_exp(t), Some(1_700_000_000));
        assert_eq!(claims(t).unwrap()["usn"], "host");
        assert_eq!(jwt_exp("not a jwt"), None);
    }

    #[test]
    fn the_route_keeps_where_to_host_and_drops_the_password() {
        assert_eq!(route(None), TOKEN_ROUTE);
        assert_eq!(route(Some("wss://g.example/serverdb?discordid=1&password=p&guilds=9&regions=uk&api_key=k")), format!("{TOKEN_ROUTE}?guilds=9&regions=uk"));
        assert_eq!(route(Some("ws://h:80/nevr?guilds=5")), "ws://h:80/nevr?guilds=5");
        assert_eq!(route(Some("ws://h/serverdb?discordid=1&password=p")), TOKEN_ROUTE);
    }

    #[test]
    fn tokens_from_either_name() {
        assert_eq!(tokens_in(&json!({"token": "a", "refresh_token": "r"})), Some(("a".into(), Some("r".into()))));
        assert_eq!(tokens_in(&json!({"access_token": "a"})), Some(("a".into(), None)));
        assert_eq!(tokens_in(&json!({"status": "pending"})), None);
    }

    #[test]
    fn the_file_is_never_printed_with_its_token() {
        let s = Saved { refresh_token: "secret".into(), discord_id: "1".into(), ..Default::default() };
        assert!(!format!("{s:?}").contains("secret"));
    }
}
