//! Claude Code credential backend.
//!
//! A Claude login is two pieces:
//!
//! - the OAuth tokens (`claudeAiOauth`) — on Linux in the `claudeAiOauth` key of
//!   `~/.claude/.credentials.json`; on macOS in the login Keychain under service
//!   `Claude Code-credentials` (Claude Code reads the Keychain there, not a file).
//! - the account identity (`oauthAccount`) — in `~/.claude.json` on both platforms.
//!
//! `capture` bundles both into `{claudeAiOauth, oauthAccount}`; `restore` writes
//! them back, patching only those keys so everything else is left untouched.

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use std::path::PathBuf;

use crate::util::{home, patch_json, read_json_key};

/// Claude Code's config home: `$CLAUDE_CONFIG_DIR` or `~/.claude`.
pub fn config_home() -> Result<PathBuf> {
    match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(dir) if !dir.is_empty() => Ok(PathBuf::from(dir)),
        _ => Ok(home()?.join(".claude")),
    }
}

/// `~/.claude/.credentials.json` — the Linux credentials file (`claudeAiOauth`).
#[cfg(not(target_os = "macos"))]
fn credentials_path() -> Result<PathBuf> {
    Ok(config_home()?.join(".credentials.json"))
}

/// `~/.claude.json` — holds `oauthAccount`. Sits at `$HOME` (or `$CLAUDE_CONFIG_DIR`),
/// NOT inside `~/.claude/`.
fn global_config_path() -> Result<PathBuf> {
    let base = match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => home()?,
    };
    Ok(base.join(".claude.json"))
}

/// Read the live account as `(email, {claudeAiOauth, oauthAccount})`.
pub fn capture() -> Result<(String, Value)> {
    let claude_ai_oauth = read_active_oauth()?
        .ok_or_else(|| anyhow!("no active Claude login found (run `claude auth login` first)"))?;
    let config = global_config_path()?;
    let oauth_account = read_json_key(&config, "oauthAccount")?.ok_or_else(|| {
        anyhow!(
            "no account identity found (missing `oauthAccount` in {})",
            config.display()
        )
    })?;
    let email = oauth_account
        .get("emailAddress")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();
    Ok((
        email,
        json!({ "claudeAiOauth": claude_ai_oauth, "oauthAccount": oauth_account }),
    ))
}

/// Make a captured `{claudeAiOauth, oauthAccount}` payload the live account.
pub fn restore(data: &Value) -> Result<()> {
    let oauth = data
        .get("claudeAiOauth")
        .cloned()
        .ok_or_else(|| anyhow!("saved Claude account is missing `claudeAiOauth`"))?;
    let account = data
        .get("oauthAccount")
        .cloned()
        .ok_or_else(|| anyhow!("saved Claude account is missing `oauthAccount`"))?;
    write_active_oauth(&oauth)?;
    patch_json(&global_config_path()?, "oauthAccount", account)?;
    Ok(())
}

pub fn clear_oauth() -> Result<()> {
    write_active_oauth(&Value::Null)?;
    patch_json(&global_config_path()?, "oauthAccount", Value::Null)
}

/// The live `claudeAiOauth` payload (tokens + expiry), or `None` if not signed in.
/// Claude Code keeps this one fresh, so it's the token to poll usage with.
pub fn live_oauth() -> Result<Option<Value>> {
    read_active_oauth()
}

/// The live account's email, or `None` if no OAuth login is active.
pub fn live_email() -> Result<Option<String>> {
    if read_active_oauth()?.is_none() {
        return Ok(None);
    }
    Ok(
        read_json_key(&global_config_path()?, "oauthAccount")?.and_then(|a| {
            a.get("emailAddress")
                .and_then(|v| v.as_str())
                .map(String::from)
        }),
    )
}

pub fn configured_email() -> Result<Option<String>> {
    Ok(
        read_json_key(&global_config_path()?, "oauthAccount")?.and_then(|a| {
            a["emailAddress"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(String::from)
        }),
    )
}

const TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";

/// Exchange a saved `claudeAiOauth` payload's refresh token for fresh tokens,
/// the same request Claude Code makes. Returns the payload with new tokens and
/// expiry; other keys (`subscriptionType`, …) are kept. The server rotates the
/// refresh token, so the result MUST be persisted or the account is logged out.
pub fn refresh_oauth(oauth: &Value, now_ms: i64) -> Result<Value> {
    #[cfg(test)]
    return crate::testenv::exchange(oauth, now_ms);
    #[cfg(not(test))]
    exchange(oauth, now_ms)
}

#[cfg_attr(test, allow(dead_code))]
fn exchange(oauth: &Value, now_ms: i64) -> Result<Value> {
    let refresh_token = oauth
        .get("refreshToken")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("no refresh token saved"))?;
    let scopes: Vec<&str> = oauth
        .get("scopes")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut body = json!({
        "grant_type": "refresh_token",
        "refresh_token": refresh_token,
        "client_id": CLIENT_ID,
    });
    if !scopes.is_empty() {
        body["scope"] = json!(scopes.join(" "));
    }
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(30))
        .build();
    let resp = match agent
        .post(TOKEN_URL)
        .set("Content-Type", "application/json")
        .send_string(&body.to_string())
    {
        Ok(r) => r,
        Err(ureq::Error::Status(code, r)) => {
            let detail = r
                .into_string()
                .ok()
                .and_then(|b| serde_json::from_str::<Value>(&b).ok())
                .and_then(|v| v.get("error").and_then(Value::as_str).map(String::from))
                .unwrap_or_default();
            return Err(anyhow!("token refresh failed: HTTP {code} {detail}"));
        }
        Err(e) => return Err(anyhow!("token refresh failed: {e}")),
    };
    let resp: Value =
        serde_json::from_str(&resp.into_string()?).context("parsing token refresh response")?;
    apply_token_response(oauth, &resp, now_ms)
}

fn apply_token_response(oauth: &Value, resp: &Value, now_ms: i64) -> Result<Value> {
    let access = resp
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("token refresh response has no access_token"))?;
    let expires_in = resp
        .get("expires_in")
        .and_then(Value::as_i64)
        .ok_or_else(|| anyhow!("token refresh response has no expires_in"))?;
    let mut out = oauth.clone();
    out["accessToken"] = json!(access);
    out["expiresAt"] = json!(now_ms + expires_in * 1000);
    if let Some(rt) = resp.get("refresh_token").and_then(Value::as_str) {
        out["refreshToken"] = json!(rt);
    }
    if let Some(scope) = resp.get("scope").and_then(Value::as_str) {
        out["scopes"] = json!(scope.split_whitespace().collect::<Vec<_>>());
    }
    Ok(out)
}

/// Drive Claude Code's interactive login.
pub fn login() -> Result<()> {
    crate::login::run()
}

pub fn read_profile_oauth(path: &std::path::Path) -> Result<Option<Value>> {
    #[cfg(target_os = "macos")]
    if let Some(value) = macos::read_profile(path)? {
        return Ok(Some(value));
    }
    read_json_key(&path.join(".credentials.json"), "claudeAiOauth")
}

pub fn write_live_oauth(oauth: &Value) -> Result<()> {
    write_active_oauth(oauth)
}

pub fn write_profile_oauth(path: &std::path::Path, oauth: &Value) -> Result<()> {
    #[cfg(target_os = "macos")]
    if let Err(error) = macos::write_profile(path, oauth) {
        // A new profile may use Claude's file fallback when SSH cannot create a Keychain item.
        if macos::read_profile(path)?.is_some() {
            return Err(error);
        }
    }
    crate::util::atomic_write(
        &path.join(".credentials.json"),
        &serde_json::to_vec(&json!({"claudeAiOauth":oauth}))?,
    )
}

// --- Active OAuth credential backend: file on Linux, Keychain on macOS --------

#[cfg(not(target_os = "macos"))]
fn read_active_oauth() -> Result<Option<Value>> {
    Ok(read_json_key(&credentials_path()?, "claudeAiOauth")?.filter(|v| !v.is_null()))
}

#[cfg(not(target_os = "macos"))]
fn write_active_oauth(value: &Value) -> Result<()> {
    patch_json(&credentials_path()?, "claudeAiOauth", value.clone())
}

#[cfg(target_os = "macos")]
fn read_active_oauth() -> Result<Option<Value>> {
    macos::read_oauth()
}

#[cfg(target_os = "macos")]
fn write_active_oauth(value: &Value) -> Result<()> {
    macos::write_oauth(value)
}

/// macOS Keychain backend for the active OAuth credential. Shells out to the
/// pinned `/usr/bin/security`, mirroring how Claude Code (and claude-swap)
/// access the `Claude Code-credentials` generic-password item.
#[cfg(target_os = "macos")]
pub(crate) mod macos {
    use crate::util::patch_value;
    use anyhow::{anyhow, Context, Result};
    use serde_json::Value;
    use std::io::Write;
    use std::process::{Command, Stdio};

    const SECURITY: &str = "/usr/bin/security";
    const SERVICE: &str = "Claude Code-credentials";
    const NOT_FOUND_RC: i32 = 44; // errSecItemNotFound
    const STDIN_LINE_LIMIT: usize = 4096 - 64; // security -i reads stdin with a BUFSIZ fgets buffer

    fn key_service(alias: &str) -> String {
        use sha2::{Digest, Sha256};
        format!("cs-api-key-{:x}", Sha256::digest(alias.as_bytes()))
    }

    pub fn read_key(alias: &str) -> Result<Option<String>> {
        get(&account(), &key_service(alias))
            .map_err(|_| anyhow!("could not read API key from Keychain"))
    }

    pub fn save_key(alias: &str, secret: &str) -> Result<()> {
        let service = key_service(alias);
        // API secrets must always fit the stdin protocol; never use the argv fallback.
        if secret.len() * 2 + quote(&account()).len() + service.len() + 64 > STDIN_LINE_LIMIT {
            return Err(anyhow!("key credential exceeds Keychain input limit"));
        }
        set(&account(), &service, secret).map_err(|_| anyhow!("could not save API key in Keychain"))
    }

    pub fn delete_key(alias: &str) -> Result<()> {
        let output = Command::new(SECURITY)
            .args([
                "delete-generic-password",
                "-a",
                &account(),
                "-s",
                &key_service(alias),
            ])
            .output()
            .context("deleting API key from Keychain")?;
        if output.status.success() || output.status.code() == Some(NOT_FOUND_RC) {
            Ok(())
        } else {
            Err(anyhow!("could not delete API key from Keychain"))
        }
    }

    fn profile_service(path: &std::path::Path) -> Result<String> {
        use sha2::{Digest, Sha256};
        let path = path
            .to_str()
            .ok_or_else(|| anyhow!("profile path must be UTF-8"))?;
        let digest = format!("{:x}", Sha256::digest(path.as_bytes()));
        Ok(format!("{SERVICE}-{}", &digest[..8]))
    }

    pub fn read_profile(path: &std::path::Path) -> Result<Option<Value>> {
        let Some(secret) = get(&account(), &profile_service(path)?)? else {
            return Ok(None);
        };
        let value: Value =
            serde_json::from_str(&secret).context("parsing native profile credentials")?;
        Ok(value.get("claudeAiOauth").cloned())
    }

    pub fn write_profile(path: &std::path::Path, oauth: &Value) -> Result<()> {
        let service = profile_service(path)?;
        let existing = get(&account(), &service)?
            .map(|s| serde_json::from_str(&s))
            .transpose()?;
        let value = patch_value(existing, "claudeAiOauth", oauth.clone())?;
        set(&account(), &service, &serde_json::to_string(&value)?)
    }

    pub fn read_oauth() -> Result<Option<Value>> {
        let Some(secret) = get(&account(), SERVICE)? else {
            return Ok(None);
        };
        let root: Value = serde_json::from_str(&secret)
            .context("parsing the Claude Code keychain credential as JSON")?;
        Ok(root.get("claudeAiOauth").filter(|v| !v.is_null()).cloned())
    }

    pub fn write_oauth(value: &Value) -> Result<()> {
        // Read-modify-write so other keys in the secret (e.g. mcpOAuth) survive.
        let existing = match get(&account(), SERVICE)? {
            Some(s) => Some(
                serde_json::from_str(&s)
                    .context("parsing the existing Claude Code keychain credential")?,
            ),
            None => None,
        };
        let root = patch_value(existing, "claudeAiOauth", value.clone())?;
        set(&account(), SERVICE, &serde_json::to_string(&root)?)
    }

    /// The keychain `-a` account. Claude Code keys its item on the unix username:
    /// `$USER`, else the effective-uid name, else the literal `claude-code-user`.
    fn account() -> String {
        if let Ok(u) = std::env::var("USER") {
            if !u.is_empty() {
                return u;
            }
        }
        // SAFETY: geteuid/getpwuid are read-only libc calls; pw_name is copied
        // into an owned String immediately and the returned pointer is not kept.
        unsafe {
            let pw = libc::getpwuid(libc::geteuid());
            if !pw.is_null() && !(*pw).pw_name.is_null() {
                if let Ok(name) = std::ffi::CStr::from_ptr((*pw).pw_name).to_str() {
                    if !name.is_empty() {
                        return name.to_string();
                    }
                }
            }
        }
        "claude-code-user".to_string()
    }

    /// `security find-generic-password -a <acct> -w -s <service>`.
    fn get(account: &str, service: &str) -> Result<Option<String>> {
        let out = Command::new(SECURITY)
            .args(["find-generic-password", "-a", account, "-w", "-s", service])
            .output()
            .with_context(|| format!("running {SECURITY}"))?;
        match out.status.code() {
            Some(0) => {
                let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
                // `-w` appends exactly one newline; strip just that one.
                if s.ends_with('\n') {
                    s.pop();
                }
                Ok(Some(s))
            }
            Some(NOT_FOUND_RC) => Ok(None),
            _ => Err(anyhow!(
                "security find-generic-password failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )),
        }
    }

    /// `security add-generic-password -U -a <acct> -s <service> -X <hex>`.
    /// The secret is passed as hex via `security -i` stdin so it never appears in
    /// argv; falls back to argv only if the stdin line would overflow the buffer.
    fn set(account: &str, service: &str, secret: &str) -> Result<()> {
        let hex: String = secret.bytes().map(|b| format!("{b:02x}")).collect();
        let line = format!(
            "add-generic-password -U -a {} -s {} -X {hex}\n",
            quote(account),
            quote(service),
        );
        let out = if line.len() <= STDIN_LINE_LIMIT {
            let mut child = Command::new(SECURITY)
                .arg("-i")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .with_context(|| format!("running {SECURITY} -i"))?;
            child
                .stdin
                .take()
                .expect("stdin was piped")
                .write_all(line.as_bytes())?;
            child.wait_with_output()?
        } else {
            Command::new(SECURITY)
                .args([
                    "add-generic-password",
                    "-U",
                    "-a",
                    account,
                    "-s",
                    service,
                    "-X",
                    &hex,
                ])
                .output()
                .with_context(|| format!("running {SECURITY}"))?
        };
        if out.status.success() {
            Ok(())
        } else {
            Err(anyhow!(
                "security add-generic-password failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }

    /// Quote a value for the `security -i` line parser (it re-parses shell-style).
    fn quote(value: &str) -> String {
        format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

/// A live Claude Code session from `~/.claude/sessions/<pid>.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveSession {
    pub pid: i64,
    pub session_id: Option<String>,
    pub name: Option<String>,
    pub cwd: Option<String>,
}

/// Live Claude Code sessions, found via `~/.claude/sessions/*.json` (each carries a `pid`)
/// cross-checked for liveness with `kill(pid, 0)`.
pub fn live_sessions() -> Vec<LiveSession> {
    let mut sessions = Vec::new();
    let Ok(dir) = config_home().map(|h| h.join("sessions")) else {
        return sessions;
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return sessions;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let text = |key: &str| {
            v.get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(String::from)
        };
        if let Some(pid) = v.get("pid").and_then(Value::as_i64) {
            if pid_alive(pid) {
                sessions.push(LiveSession {
                    pid,
                    session_id: text("sessionId"),
                    name: text("name"),
                    cwd: text("cwd"),
                });
            }
        }
    }
    sessions
}

/// PIDs of live Claude Code sessions; see `live_sessions`.
pub fn running_pids() -> Vec<i64> {
    live_sessions().into_iter().map(|s| s.pid).collect()
}

/// Whether a process is alive, via `kill(pid, 0)` — works on Linux and macOS.
/// Signal 0 delivers nothing; it only probes existence/permission. An `EPERM`
/// result means the process exists but we may not signal it — still alive.
pub fn pid_alive(pid: i64) -> bool {
    // SAFETY: kill() with signal 0 performs no signal delivery and has no
    // memory effects; it only returns an existence/permission status.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_process_is_alive() {
        assert!(pid_alive(std::process::id() as i64));
    }

    #[test]
    fn token_response_rotates_tokens_and_keeps_other_keys() {
        let saved = json!({"accessToken": "a", "refreshToken": "r", "expiresAt": 1,
            "scopes": ["x"], "subscriptionType": "max"});
        let resp = json!({"access_token": "a2", "refresh_token": "r2", "expires_in": 3600,
            "scope": "x y"});
        let out = apply_token_response(&saved, &resp, 1000).unwrap();
        assert_eq!(out["accessToken"], "a2");
        assert_eq!(out["refreshToken"], "r2");
        assert_eq!(out["expiresAt"], 1000 + 3_600_000);
        assert_eq!(out["scopes"], json!(["x", "y"]));
        assert_eq!(out["subscriptionType"], "max");
        // No rotated refresh token in the response: keep the saved one.
        let out = apply_token_response(&saved, &json!({"access_token": "b", "expires_in": 1}), 0)
            .unwrap();
        assert_eq!(out["refreshToken"], "r");
        assert!(apply_token_response(&saved, &json!({}), 0).is_err());
    }
}
