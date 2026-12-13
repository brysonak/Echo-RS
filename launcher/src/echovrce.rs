//! Signing game servers in to EchoVRCE with Discord, as the Echo VR
//! launcher's Server host does: EchoVRCE gives a code, the host approves it
//! on echovrce.com (signed in with Discord), and the sign-in that comes back
//! becomes the server's account file (`--account-file`), which the server
//! keeps renewed. Shared by the launcher and the VM app (`#[path]`).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const CONFIG_URL: &str = "https://echovrce.com/config.json";
const DEFAULT_API: &str = "https://g.echovrce.com/v2";
const WEB: &str = "https://echovrce.com";

/// Where a sign-in is.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Flow {
    #[default]
    Idle,
    /// Asking EchoVRCE for a code.
    Asking,
    /// Waiting for the host to approve `code` on `url`.
    Waiting { code: String, url: String, until: Instant },
    /// Approved and saved on the VM: whose it is.
    Done { username: String, discord_id: String },
    Failed(String),
}

/// What a finished sign-in sends to the VM: the account file.
pub struct Approved {
    pub file: String,
    pub username: String,
    pub discord_id: String,
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new().timeout(Duration::from_secs(20)).build()
}

fn read(r: Result<ureq::Response, ureq::Error>) -> Result<(u16, Value), String> {
    let (code, resp) = match r {
        Ok(resp) => (resp.status(), resp),
        Err(ureq::Error::Status(code, resp)) => (code, resp),
        Err(e) => return Err(format!("EchoVRCE couldn't be reached: {e}")),
    };
    let body = resp.into_string().ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
    Ok((code, body))
}

fn message(body: &Value) -> String {
    body.get("message").or_else(|| body.get("error")).and_then(Value::as_str).unwrap_or("no details").chars().take(160).collect()
}

/// (API base, HTTP key): echovrce.com's own web app publishes them.
fn api(a: &ureq::Agent) -> Result<(String, String), String> {
    let (_, cfg) = read(a.get(CONFIG_URL).call())?;
    let get = |k: &str| cfg.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    let base = match get("VITE_NAKAMA_API_BASE") {
        b if b.starts_with("https://") => b.trim_end_matches('/').to_string(),
        _ => DEFAULT_API.to_string(),
    };
    let key = get("VITE_NAKAMA_HTTP_KEY");
    if key.is_empty() {
        return Err("echovrce.com's settings have no API key".into());
    }
    Ok((base, key))
}

fn rpc(a: &ureq::Agent, base: &str, key: &str, name: &str, body: Value) -> Result<(u16, Value), String> {
    let enc: String = key.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    let url = format!("{base}/rpc/{name}?unwrap&http_key={enc}");
    read(a.post(&url).set("Content-Type", "application/json").send_string(&body.to_string()))
}

/// The page that approves `code`, with it filled in.
pub fn approve_url(code: &str) -> String {
    let plain: String = code.chars().filter(char::is_ascii_alphanumeric).collect();
    format!("{WEB}/login/device?code={plain}")
}

/// Opens `url` in the browser.
pub fn open(url: &str) {
    #[cfg(windows)]
    let _ = std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).spawn();
    #[cfg(not(windows))]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
}

/// The whole sign-in, on its own thread: a code, the browser on the page that
/// approves it, then waiting for the approval. `flow` shows where it is;
/// `cancel` stops the wait. The approved sign-in is handed to `done`, which keeps it.
pub fn sign_in(flow: Arc<Mutex<Flow>>, cancel: Arc<std::sync::atomic::AtomicBool>, repaint: impl Fn() + Send + 'static, done: impl FnOnce(Approved) -> Result<(), String> + Send + 'static) {
    std::thread::spawn(move || {
        let set = |f: Flow| {
            *flow.lock().expect("flow") = f;
            repaint();
        };
        set(Flow::Asking);
        let a = agent();
        let r = (|| {
            let (base, key) = api(&a)?;
            let (status, body) = rpc(&a, &base, &key, "device/auth/request", json!({}))?;
            let code = body.get("code").and_then(Value::as_str).filter(|_| status == 200).ok_or_else(|| format!("EchoVRCE didn't give a sign-in code ({status}: {})", message(&body)))?.to_string();
            let secs = body.get("expires_in").and_then(Value::as_u64).unwrap_or(300);
            let url = approve_url(&code);
            let until = Instant::now() + Duration::from_secs(secs);
            set(Flow::Waiting { code: code.clone(), url: url.clone(), until });
            open(&url);
            while Instant::now() < until {
                for _ in 0..10 {
                    std::thread::sleep(Duration::from_millis(500));
                    if cancel.load(std::sync::atomic::Ordering::SeqCst) {
                        return Err("Cancelled.".to_string());
                    }
                }
                let (status, body) = match rpc(&a, &base, &key, "device/auth/poll", json!({ "code": code })) {
                    Ok(x) => x,
                    // Not answering now isn't the code's fault: ask again.
                    Err(_) => continue,
                };
                if let Some((token, refresh)) = tokens_in(&body).filter(|_| status == 200) {
                    let Some(refresh) = refresh else {
                        return Err("EchoVRCE's sign-in has no refresh token: the server couldn't keep it".into());
                    };
                    return Ok(approved(&token, &refresh));
                }
                let pending = status == 200 && body.get("status").and_then(Value::as_str) == Some("pending");
                if !pending && !matches!(status, 429 | 500..=599) {
                    return Err(format!("The sign-in code didn't work ({status}: {}). Try again.", message(&body)));
                }
            }
            Err("The code ran out before it was approved. Try again.".into())
        })();
        match r {
            Ok(ok) => {
                let (username, discord_id) = (ok.username.clone(), ok.discord_id.clone());
                match done(ok) {
                    Ok(()) => set(Flow::Done { username, discord_id }),
                    Err(e) => set(Flow::Failed(e)),
                }
            }
            Err(e) => set(Flow::Failed(e)),
        }
    });
}

/// Pure: (session, refresh token) from an answer.
fn tokens_in(body: &Value) -> Option<(String, Option<String>)> {
    let s = |k: &str| body.get(k).and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_string);
    Some((s("token").or_else(|| s("access_token"))?, s("refresh_token").or_else(|| s("refreshToken"))))
}

/// Pure: the account file for an approved sign-in, and whose it is (from the
/// session's claims: `usn`, `vrs.did`).
pub fn approved(token: &str, refresh: &str) -> Approved {
    let c = claims(token).unwrap_or(Value::Null);
    let s = |v: Option<&Value>| v.and_then(Value::as_str).unwrap_or_default().to_string();
    let username = s(c.get("usn"));
    let discord_id = s(c.pointer("/vrs/did"));
    let file = json!({ "refresh_token": refresh, "discord_id": discord_id, "username": username }).to_string();
    Approved { file, username, discord_id }
}

/// Pure: a JWT's claims (unchecked: only to read whose it is).
fn claims(token: &str) -> Option<Value> {
    let part = token.split('.').nth(1)?;
    let mut padded: String = part.trim_end_matches('=').chars().map(|c| match c { '-' => '+', '_' => '/', c => c }).collect();
    while padded.len() % 4 != 0 {
        padded.push('=');
    }
    serde_json::from_slice(&b64_decode(&padded)?).ok()
}

fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_approved_sign_in_says_whose_it_is() {
        // {"usn":"host","vrs":{"did":"123"}}
        let t = "x.eyJ1c24iOiJob3N0IiwidnJzIjp7ImRpZCI6IjEyMyJ9fQ.y";
        let a = approved(t, "refresh");
        assert_eq!((a.username.as_str(), a.discord_id.as_str()), ("host", "123"));
        let f: Value = serde_json::from_str(&a.file).unwrap();
        assert_eq!(f["refresh_token"], "refresh");
        assert!(!a.file.contains("x.eyJ"), "the session itself is not kept");
    }

    #[test]
    fn the_code_page_has_the_code() {
        assert_eq!(approve_url("AB-CD 12"), "https://echovrce.com/login/device?code=ABCD12");
    }
}
