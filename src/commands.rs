//! Implementations of the subcommands: add, switch, del, list, whoami, usage.

use anyhow::{anyhow, Context, Result};
use serde_json::Value;
use std::io::{self, IsTerminal, Write};

use crate::renewal::{self, Reason};
use crate::state::{self, Account, ProviderState, State};
use crate::usage::{self, Observation};
use crate::{claude, config, policy};

/// Aliases with special meaning to `switch` that can't be saved as accounts.
const RESERVED: &[&str] = &["-", "next"];

fn validate_alias(alias: &str) -> Result<()> {
    if alias.contains("sk-ant-") {
        return Err(anyhow!(
            "enter API keys only at the masked add-key prompt; choose a separate alias"
        ));
    }
    let ok = !alias.is_empty()
        && !RESERVED.contains(&alias)
        && alias
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok {
        Ok(())
    } else {
        Err(anyhow!(
            "invalid alias '{alias}': use letters, digits, '.', '_', '-' (not `-`/`next`)"
        ))
    }
}

/// Outcome of re-capturing the live credentials into a saved alias.
#[derive(Debug, PartialEq)]
enum Refreshed {
    Wrote,
    /// Nothing live to capture, or the alias is not saved.
    Skipped,
    /// The live login is a different account, so the alias was left alone.
    Mismatch {
        live: String,
        saved: String,
    },
}

/// Snapshot the live account into `ps.accounts[alias]` (no-op if there is no
/// live account, so it is safe to call before destructive ops).
fn refresh_snapshot(ps: &mut ProviderState, alias: &str) -> Refreshed {
    match claude::capture() {
        Ok((email, data)) => apply_snapshot(ps, alias, &email, data),
        Err(_) => Refreshed::Skipped,
    }
}

/// Write captured credentials into `alias`, but only when they belong to the
/// same account. Logging in as someone else (Claude now forces a fresh login
/// every 7 days) must not silently repoint an alias at another account.
fn apply_snapshot(ps: &mut ProviderState, alias: &str, email: &str, data: Value) -> Refreshed {
    let Some(acct) = ps.accounts.get_mut(alias) else {
        return Refreshed::Skipped;
    };
    if acct.is_key() {
        return Refreshed::Skipped;
    }
    if acct.email != email && acct.email != "unknown" {
        return Refreshed::Mismatch {
            live: email.to_string(),
            saved: acct.email.clone(),
        };
    }
    acct.email = email.to_string();
    acct.data = data;
    Refreshed::Wrote
}

/// Whether the live credential is newer than the one saved under an alias.
/// `stored` is a saved account's `data`; `live` is the live `claudeAiOauth`.
fn live_is_newer(stored: &Value, live: &Value) -> bool {
    let expires_at = |v: &Value| v.get("expiresAt").and_then(Value::as_i64);
    match (
        stored.get("claudeAiOauth").and_then(expires_at),
        expires_at(live),
    ) {
        (Some(saved), Some(live)) => live > saved,
        (None, Some(_)) => true,
        _ => false,
    }
}

/// Resolve a requested switch target: `-` means the previous alias.
fn resolve_target(ps: &ProviderState, requested: &str) -> Result<String> {
    if requested == "-" {
        ps.previous
            .clone()
            .ok_or_else(|| anyhow!("no previous account to switch to"))
    } else {
        Ok(requested.to_string())
    }
}

/// Update `current`/`previous` after a switch to `target` — the outgoing alias
/// becomes `previous`, so `switch -` toggles back (the caller handles no-ops).
fn record_switch(ps: &mut ProviderState, target: &str) {
    ps.previous = ps.current.take();
    ps.current = Some(target.to_string());
}

pub fn add_key(alias: &str) -> Result<()> {
    validate_alias(alias)?;
    let _credentials = crate::accounts::credential_lock()?;
    let _lock = state::lock()?;
    let mut state = State::load()?;
    if state.claude().accounts.contains_key(alias) {
        return Err(anyhow!(
            "alias '{alias}' already exists; delete it before adding a key"
        ));
    }
    let key = crate::login::read_secret("Anthropic API key: ")?;
    crate::accounts::validate_key(&key)?;
    let hint = crate::accounts::key_hint(&key);
    crate::accounts::save_key(alias, &crate::accounts::KeySecrets { key })?;
    state.claude_mut().accounts.insert(
        alias.into(),
        Account {
            kind: Some(state::AccountKind::ApiKey {
                key_hint: hint.clone(),
            }),
            email: String::new(),
            data: serde_json::json!({}),
        },
    );
    if let Err(error) = state.save() {
        let _ = crate::accounts::delete_key(alias);
        return Err(error);
    }
    println!("Saved '{alias}' [key] {hint}. Use cs run --account {alias}.");
    Ok(())
}

pub fn add(alias: &str, current: bool, force: bool, switch: bool) -> Result<()> {
    let _credentials = crate::accounts::credential_lock()?;
    validate_alias(alias)?;
    let _lock = state::lock()?;
    let mut state = State::load()?;
    if state.claude().accounts.contains_key(alias) && !force {
        return Err(anyhow!(
            "alias '{alias}' already exists (run `cs refresh` to update its saved \
             credentials, `--force` to overwrite it, or `cs del {alias}` first)"
        ));
    }
    if state
        .claude()
        .accounts
        .get(alias)
        .is_some_and(Account::is_key)
    {
        return Err(anyhow!(
            "delete the key alias before replacing it with a subscription"
        ));
    }

    if !current {
        // Login overwrites the shared credentials. Persist rotated outgoing
        // credentials even if login is cancelled or capture later fails.
        if let Some(cur) = state.claude().current.clone() {
            refresh_snapshot(state.claude_mut(), &cur);
        }
        state.save()?;
    }
    let original_account = state
        .claude()
        .current
        .as_ref()
        .and_then(|cur| state.claude().accounts.get(cur))
        .cloned();
    let captured = if current {
        claude::capture().context("no active account to snapshot (log in first, or drop --current)")
    } else {
        println!("Launching claude login for '{alias}'…");
        claude::login()
            .and_then(|()| claude::capture().context("could not read the account after login"))
    };
    let (email, data) = match captured {
        Ok(captured) => captured,
        Err(error) => {
            if !current {
                if let Some(account) = &original_account {
                    if restore_shared_account(account).is_err() {
                        return Err(error.context(
                            "the previous login could not be restored after login failed",
                        ));
                    }
                }
            }
            return Err(error);
        }
    };
    let previous_account =
        original_account.filter(|_| state.claude().current.as_deref() != Some(alias));
    state.claude_mut().accounts.insert(
        alias.to_string(),
        Account {
            kind: None,
            email: email.clone(),
            data: data.clone(),
        },
    );
    let reason = if switch {
        None
    } else if let Some(account) = previous_account {
        if restore_shared_account(&account).is_ok() {
            state.save()?;
            println!("Saved account '{alias}' ({email}); not active. Run `cs switch {alias}` to use it (or add with --switch).");
            return Ok(());
        }
        // A restore can fail after writing one half of the login. Reapply both
        // halves before claiming that the newly captured account is live.
        claude::restore(&data)
            .context("could not restore either live account; saved selection unchanged")?;
        Some("the previous active account could not be restored")
    } else if state.claude().current.as_deref() == Some(alias) {
        Some("this alias was already active")
    } else {
        Some("there was no other restorable active account")
    };
    let ps = state.claude_mut();
    if ps.current.as_deref() != Some(alias) {
        record_switch(ps, alias);
    }
    state.save()?;
    match reason {
        Some(reason) => println!("Saved account '{alias}' ({email}) and set it active ({reason})."),
        None => println!("Saved account '{alias}' ({email}) and set it active."),
    }
    Ok(())
}

pub fn switch(requested: &str, yes: bool) -> Result<()> {
    let _credentials = crate::accounts::credential_lock()?;
    let _lock = state::lock()?;
    let mut state = State::load()?;
    let target = if requested == "next" {
        next_target(state.claude())?
    } else {
        resolve_target(state.claude(), requested)?
    };

    if !state.claude().accounts.contains_key(&target) {
        return Err(anyhow!("unknown alias '{target}' (see `cs list`)"));
    }

    if !yes && !confirm_if_running()? {
        println!("Aborted.");
        return Ok(());
    }

    let email = perform_switch(&mut state, &target)?;
    println!("Switched to '{target}' ({email}).");
    drop(_lock);
    drop(_credentials);
    crate::launch::switch_targeted(&target, None, None, false).context(
        "shared login switched, but managed conversations were not queued; check cs sessions",
    )
}

/// The least-used (5h) other account, per the configured ceiling.
fn next_target(ps: &ProviderState) -> Result<String> {
    let cfg = config::load()?;
    // Fresh numbers for everyone (idle 0), but still honoring any 429 backoff.
    let obs = usage::observe(ps, Observation::load()?.as_ref(), usage::now(), 0);
    let current = ps.current.as_deref();
    policy::pick_target(&obs, cfg.routing.five_hour_ceiling as u8, current)
        .or_else(|| policy::pick_expired_fallback(&obs, current))
        .map(String::from)
        .ok_or_else(|| {
            anyhow!(
                "no other account is known and below {}%:\n{}",
                cfg.routing.five_hour_ceiling as u8,
                usage::format_lines(&obs, usage::now()).join("\n")
            )
        })
}

fn restore_shared_account(account: &Account) -> Result<()> {
    if account.is_key() {
        claude::clear_oauth()
    } else {
        claude::restore(&account.data)
    }
}

/// Re-capture the outgoing account, make `target` live, and record the switch.
/// The caller holds `state::lock()` and has validated `target`. Returns the
/// target's email or redacted key description.
pub fn perform_switch(state: &mut State, target: &str) -> Result<String> {
    // Re-capture the outgoing account so rotated refresh tokens aren't lost.
    if let Some(cur) = state.claude().current.clone() {
        if let Refreshed::Mismatch { live, saved } = refresh_snapshot(state.claude_mut(), &cur) {
            eprintln!(
                "⚠ live login is {live} but alias '{cur}' is {saved}; leaving its saved \
                 credentials alone (run `cs refresh` to resync)."
            );
        }
    }
    let account = state
        .claude()
        .accounts
        .get(target)
        .ok_or_else(|| anyhow!("unknown alias '{target}'"))?
        .clone();
    if account.is_key() {
        crate::accounts::read_key(target)?;
    }
    restore_shared_account(&account).with_context(|| format!("switching to '{target}'"))?;
    if state.claude().current.as_deref() != Some(target) {
        record_switch(state.claude_mut(), target);
    }
    state.save()?;
    Ok(account
        .key_hint()
        .map(|hint| format!("[key] {hint}"))
        .unwrap_or(account.email))
}

/// Returns whether the switch should proceed. If Claude Code is running, warn;
/// when attached to a terminal, ask for confirmation.
fn confirm_if_running() -> Result<bool> {
    let pids = claude::running_pids();
    if pids.is_empty() {
        return Ok(true);
    }
    let list = pids
        .iter()
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    eprintln!("⚠ Claude Code appears to be running (pid {list}). Switching now may disrupt it.");
    if !io::stdin().is_terminal() {
        eprintln!("(continuing; pass --yes to silence this)");
        return Ok(true);
    }
    eprint!("Switch anyway? [y/N] ");
    io::stderr().flush().ok();
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

pub fn del(alias: &str) -> Result<()> {
    let _credentials = crate::accounts::credential_lock()?;
    let _lock = state::lock()?;
    let mut state = State::load()?;
    let ps = state.claude_mut();
    if !ps.accounts.contains_key(alias) {
        return Err(anyhow!("unknown alias '{alias}'"));
    }
    crate::accounts::delete_key(alias)?;
    ps.accounts.remove(alias);
    crate::routing::store::Store::default_path()?.update(|s| {
        s.key_sessions.retain(|_, saved| saved != alias);
        s.key_session_started_at_ms
            .retain(|root, _| s.key_sessions.contains_key(root));
        Ok(())
    })?;
    if let Some(mut obs) = Observation::load()? {
        obs.accounts.remove(alias);
        obs.save()?;
    }
    if ps.current.as_deref() == Some(alias) {
        ps.current = None;
    }
    if ps.previous.as_deref() == Some(alias) {
        ps.previous = None;
    }
    state.save()?;
    println!("Deleted alias '{alias}'. (Live credentials were not changed.)");
    Ok(())
}

pub fn list() -> Result<()> {
    let state = State::load()?;
    let ps = state.claude();
    if ps.accounts.is_empty() {
        println!("No accounts saved yet. Add one with `cs add <alias>`.");
        return Ok(());
    }
    for (alias, acct) in &ps.accounts {
        let marker = if ps.current.as_deref() == Some(alias) {
            '*'
        } else if ps.previous.as_deref() == Some(alias) {
            '-'
        } else {
            ' '
        };
        if let Some(hint) = acct.key_hint() {
            println!("{marker} {alias:<16} [key] {hint}");
        } else {
            println!("{marker} {alias:<16} {}", acct.email);
        }
    }
    Ok(())
}

/// Show the live signed-in account, with the matching alias.
pub fn whoami() -> Result<()> {
    let state = State::load()?;
    let ps = state.claude();
    if let Some((alias, account)) = ps
        .current
        .as_ref()
        .and_then(|alias| ps.accounts.get(alias).map(|account| (alias, account)))
    {
        if let Some(hint) = account.key_hint() {
            println!("{alias} [key] {hint} (selected for cs run)");
            return Ok(());
        }
    }
    let line = match claude::live_email() {
        Ok(Some(email)) => {
            let tag = matched_alias(ps, &email)
                .map(|a| format!("({a})"))
                .unwrap_or_else(|| "(not saved)".to_string());
            format!("{email:<30} {tag}")
        }
        Ok(None) => "— not signed in".to_string(),
        Err(e) => format!("— {e}"),
    };
    println!("{line}");
    Ok(())
}

/// Re-capture the live credentials into the alias they belong to. The alias is
/// matched by email, so this can never write one account's tokens into another
/// account's alias. Also fixes `current` when the live login drifted (a `/login`
/// run outside cs).
pub fn refresh() -> Result<()> {
    let _credentials = crate::accounts::credential_lock()?;
    let _lock = state::lock()?;
    let mut state = State::load()?;
    let (email, data) = claude::capture()
        .context("no active Claude login to capture (run `claude auth login` first)")?;
    let ps = state.claude_mut();
    let alias = matched_alias(ps, &email).ok_or_else(|| {
        anyhow!("live account {email} is not saved yet (run `cs add <alias> --current`)")
    })?;
    if apply_snapshot(ps, &alias, &email, data) != Refreshed::Wrote {
        return Err(anyhow!("could not refresh '{alias}'"));
    }
    let moved = ps.current.as_deref() != Some(alias.as_str());
    if moved {
        record_switch(ps, &alias);
    }
    state.save()?;
    println!("Refreshed '{alias}' ({email}).");
    if moved {
        println!("It is now the current account (the live login had drifted).");
    }
    Ok(())
}

/// Keep the current alias's saved credentials fresh while it stays active.
/// Claude rotates the live token every few hours, and a saved copy left behind
/// can expire outright, so the daemon re-captures it whenever the live one is
/// newer. Returns the alias when it wrote. A live login belonging to a different
/// account is left to the daemon's own identity warning.
pub fn refresh_current_if_stale() -> Result<Option<String>> {
    let _credentials = crate::accounts::credential_lock()?;
    let state = State::load()?;
    let Some(alias) = state.claude().current.clone() else {
        return Ok(None);
    };
    let Some(acct) = state.claude().accounts.get(&alias) else {
        return Ok(None);
    };
    if acct.is_key() {
        return Ok(None);
    }
    let Some(live) = claude::live_oauth()? else {
        return Ok(None);
    };
    if !live_is_newer(&acct.data, &live) {
        return Ok(None);
    }
    let _lock = state::lock()?;
    let mut state = State::load()?;
    if refresh_snapshot(state.claude_mut(), &alias) != Refreshed::Wrote {
        return Ok(None);
    }
    state.save()?;
    Ok(Some(alias))
}

/// Refresh a token this long before it expires, so a poll never races expiry.
const REFRESH_MARGIN_MS: i64 = 5 * 60 * 1000;

fn renewal_login(
    live: Option<(String, Value)>,
    identity: Option<String>,
) -> Option<(String, Value)> {
    live.or_else(|| identity.map(|email| (email, serde_json::json!({}))))
}

fn saved_expires_at(data: &Value) -> Option<i64> {
    data.get("claudeAiOauth")?.get("expiresAt")?.as_i64()
}

/// Refresh the saved tokens of every non-current account whose access token has
/// (nearly) expired, so their usage stays pollable. The daemon renews the current
/// account separately through the guarded native renewal path. Each
/// success is saved immediately: the old refresh token is dead once exchanged.
fn refresh_is_owned(
    alias: &str,
    current: Option<&str>,
    account: &Account,
    live: Option<&(String, Value)>,
) -> bool {
    if account.is_key() {
        return false;
    }
    let Some((email, data)) = live else {
        return false;
    };
    let shared_token = ["accessToken", "refreshToken"].iter().any(|key| {
        let saved = account.data["claudeAiOauth"][key]
            .as_str()
            .filter(|s| !s.is_empty());
        saved.is_some() && saved == data["claudeAiOauth"][key].as_str()
    });
    current != Some(alias) && account.email != *email && !shared_token
}

pub fn refresh_idle_expired(skip: impl Fn(&str) -> bool) -> Result<Vec<(String, Result<()>)>> {
    let _credentials = crate::accounts::credential_lock()?;
    let now_ms = usage::now() * 1000;
    let initial = State::load()?;
    let live = renewal_login(
        claude::capture().ok(),
        claude::configured_email().ok().flatten(),
    );
    let counts = renewal::session_counts();
    let mut results = Vec::new();
    for (alias, account) in &initial.claude().accounts {
        if !refresh_is_owned(
            alias,
            initial.claude().current.as_deref(),
            account,
            live.as_ref(),
        ) || skip(alias)
        {
            continue;
        }
        let Some(reason) = renewal::decide(
            now_ms,
            saved_expires_at(&account.data),
            REFRESH_MARGIN_MS,
            renewal::sessions_in(counts.as_ref(), alias),
        ) else {
            continue;
        };
        let result = rotate_saved(alias, account, now_ms, reason).map(|_| ());
        results.push((alias.clone(), result));
    }
    Ok(results)
}

/// Spend `account`'s saved grant and persist the rotated one, then hand the new access token to
/// its native profile. The caller holds `credential_lock`; the profile lock keeps any other
/// writer of this profile out from the exchange until the new grant is saved.
fn rotate_saved(alias: &str, account: &Account, now_ms: i64, reason: Reason) -> Result<Value> {
    let attempt = || -> Result<Value> {
        let _profile = renewal::profile_lock(alias)?;
        let original = account
            .data
            .get("claudeAiOauth")
            .ok_or_else(|| anyhow!("missing credentials"))?;
        let unchanged = |latest: &State| {
            latest.claude().accounts.get(alias).is_some_and(|t| {
                t.email == account.email && t.data.get("claudeAiOauth") == Some(original)
            })
        };
        if !unchanged(&State::load()?) {
            return Err(anyhow!(
                "credentials changed before renewal; refusing to spend a stale grant"
            ));
        }
        let refreshed = claude::refresh_oauth(original, now_ms)?;
        {
            let _lock = state::lock()?;
            let mut latest = State::load()?;
            if !unchanged(&latest) {
                return Err(anyhow!(
                    "credentials changed during refresh; refusing to overwrite them"
                ));
            }
            latest
                .claude_mut()
                .accounts
                .get_mut(alias)
                .ok_or_else(|| anyhow!("account removed during refresh"))?
                .data["claudeAiOauth"] = refreshed.clone();
            latest.save()?;
        }
        renewal::log_renewed(alias, reason, refreshed["expiresAt"].as_i64());
        if let Err(error) = crate::native::sync_renewed(alias, &account.email, &refreshed) {
            crate::daemon::record(
                "credentials",
                &format!("{alias}: renewed token not yet in native profile: {error:#}"),
            );
        }
        Ok(refreshed)
    };
    attempt().map_err(|error| renewal::failed(alias, reason, error))
}

pub fn renew_native_account(alias: &str, email: &str) -> Result<()> {
    renew_native_account_within(alias, email, REFRESH_MARGIN_MS)
}

/// Renew when the saved access token expires within `margin_ms`, or within
/// `renewal::NEAR_EXPIRY_MS` while live sessions use the account.
pub fn renew_native_account_within(alias: &str, email: &str, margin_ms: i64) -> Result<()> {
    let _credentials = crate::accounts::credential_lock()?;
    let initial = State::load()?;
    let account = initial
        .claude()
        .accounts
        .get(alias)
        .context("native account was removed")?;
    if account.is_key() {
        return Ok(());
    }
    if account.email != email {
        return Err(anyhow!(
            "{alias}: account identity changed; refusing credential renewal"
        ));
    }
    let now_ms = usage::now() * 1000;
    let Some(reason) = renewal::decide(
        now_ms,
        saved_expires_at(&account.data),
        margin_ms,
        renewal::live_sessions(alias),
    ) else {
        return Ok(());
    };
    let live = renewal_login(
        claude::capture().ok(),
        claude::configured_email().ok().flatten(),
    )
    .context("cannot identify shared login before renewing credentials")?;
    let shared = live.0 == account.email
        && ["accessToken", "refreshToken"].iter().any(|key| {
            let saved = account.data["claudeAiOauth"][key]
                .as_str()
                .filter(|s| !s.is_empty());
            saved.is_some() && saved == live.1["claudeAiOauth"][key].as_str()
        });
    if !shared
        && !refresh_is_owned(
            alias,
            initial.claude().current.as_deref(),
            account,
            Some(&live),
        )
    {
        return Err(anyhow!("{alias}: shared login credentials are unavailable or changed; refusing to rotate a different login's grant"));
    }
    if shared {
        let sessions = crate::accounts::unmanaged_claude();
        if !sessions.is_empty() {
            return Err(renewal::Blocked {
                alias: alias.to_string(),
                left_ms: reason.left_ms,
                sessions,
            }
            .into());
        }
    }
    // Verify write access before rotating the grant shared with the native login.
    if shared {
        claude::write_live_oauth(&live.1["claudeAiOauth"])?;
    }
    let refreshed = rotate_saved(alias, account, now_ms, reason)?;
    if shared {
        claude::write_live_oauth(&refreshed)?;
    }
    Ok(())
}

/// Show every Claude account's 5h/7d usage — from the daemon's last observation,
/// or polled right now with `--live`; `--json` prints a JSON array instead.
pub fn usage(live: bool, json: bool) -> Result<()> {
    let now = usage::now();
    let previous = Observation::load()?;
    let mut obs = if live {
        for (alias, res) in refresh_idle_expired(|_| false)? {
            if let Err(e) = res {
                eprintln!("{alias}: {e:#}");
            }
        }
        let state = State::load()?;
        let ps = state.claude();
        if ps.accounts.is_empty() {
            return Err(anyhow!("no accounts saved yet (see `cs add`)"));
        }
        usage::observe(ps, previous.as_ref(), now, 0)
    } else {
        match previous.clone() {
            Some(obs) => obs,
            None if State::load()?
                .claude()
                .accounts
                .values()
                .any(Account::is_key) =>
            {
                Observation::default()
            }
            None => {
                return Err(anyhow!(
                    "no observation yet — run `cs start` (or `cs usage --live`)"
                ))
            }
        }
    };
    let state = State::load()?;
    obs.accounts
        .retain(|alias, _| state.claude().accounts.contains_key(alias));
    if obs.observed_at == 0 {
        obs.observed_at = now;
    }
    obs.save()?;
    let counts = crate::routing::store::Store::default_path()?.update(|s| Ok(s.counts()))?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&usage::format_json(&obs, now, &counts))?
        );
        return Ok(());
    }
    for line in usage::format_lines_with_counts(&obs, now, usage::colors_enabled(), &counts) {
        println!("{line}");
    }
    if !live {
        println!(
            "observed {} ago",
            usage::fmt_duration(now - obs.observed_at)
        );
    }
    Ok(())
}

/// The saved alias whose email matches `email`, preferring the current one.
fn matched_alias(ps: &ProviderState, email: &str) -> Option<String> {
    if let Some(cur) = &ps.current {
        if ps.accounts.get(cur).map(|a| a.email.as_str()) == Some(email) {
            return Some(cur.clone());
        }
    }
    ps.accounts
        .iter()
        .find(|(_, a)| !a.is_key() && a.email == email)
        .map(|(name, _)| name.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn acct(email: &str) -> Account {
        Account {
            kind: None,
            email: email.into(),
            data: json!({"token": email}),
        }
    }

    fn ps_with(current: Option<&str>, previous: Option<&str>) -> ProviderState {
        let mut ps = ProviderState::default();
        for name in ["work", "personal"] {
            ps.accounts
                .insert(name.into(), acct(&format!("{name}@x.com")));
        }
        ps.current = current.map(Into::into);
        ps.previous = previous.map(Into::into);
        ps
    }

    #[test]
    fn locked_shared_keychain_does_not_block_other_accounts() {
        let account = Account {
            kind: None,
            email: "work@x".into(),
            data: json!({"claudeAiOauth":{"accessToken":"work","refreshToken":"work-refresh"}}),
        };
        let live = renewal_login(None, Some("personal@x".into()));
        assert!(refresh_is_owned(
            "work",
            Some("personal"),
            &account,
            live.as_ref()
        ));
        let shared = renewal_login(None, Some("work@x".into()));
        assert!(!refresh_is_owned(
            "work",
            Some("personal"),
            &account,
            shared.as_ref()
        ));
        assert!(!refresh_is_owned(
            "work",
            Some("work"),
            &account,
            live.as_ref()
        ));
        assert!(!refresh_is_owned(
            "work",
            None,
            &account,
            renewal_login(None, None).as_ref()
        ));
    }

    #[test]
    fn refresh_excludes_actual_shared_identity_even_after_login_drift() {
        let account = Account {
            kind: None,
            email: "b@x".into(),
            data: json!({"claudeAiOauth":{"accessToken":"b","refreshToken":"rb"}}),
        };
        let live = ("b@x".into(), account.data.clone());
        assert!(!refresh_is_owned("b", Some("a"), &account, Some(&live)));
        assert!(!refresh_is_owned("b", None, &account, None));
        let other = (
            "c@x".into(),
            json!({"claudeAiOauth":{"accessToken":"c","refreshToken":"rc"}}),
        );
        assert!(refresh_is_owned("b", Some("a"), &account, Some(&other)));
        assert!(!refresh_is_owned("b", Some("b"), &account, Some(&other)));
        let token_match = (
            "unknown".into(),
            json!({"claudeAiOauth":{"accessToken":"other","refreshToken":"rb"}}),
        );
        assert!(!refresh_is_owned("b", None, &account, Some(&token_match)));
    }

    #[test]
    fn alias_validation() {
        for good in ["work", "a.b_c-1", "Personal"] {
            assert!(validate_alias(good).is_ok(), "{good} should be valid");
        }
        for bad in ["", "-", "next", "a/b", "a b", "a:b"] {
            assert!(validate_alias(bad).is_err(), "{bad:?} should be invalid");
        }
    }

    #[test]
    fn resolve_dash_uses_previous() {
        let ps = ps_with(Some("work"), Some("personal"));
        assert_eq!(resolve_target(&ps, "-").unwrap(), "personal");
        assert_eq!(resolve_target(&ps, "work").unwrap(), "work");
    }

    #[test]
    fn resolve_dash_without_previous_errors() {
        let ps = ps_with(Some("work"), None);
        assert!(resolve_target(&ps, "-").is_err());
    }

    #[test]
    fn switch_sets_previous_to_outgoing() {
        let mut ps = ps_with(Some("work"), Some("personal"));
        record_switch(&mut ps, "personal");
        assert_eq!(ps.current.as_deref(), Some("personal"));
        assert_eq!(ps.previous.as_deref(), Some("work"));
    }

    #[test]
    fn switch_dash_toggles_back() {
        let mut ps = ps_with(Some("work"), Some("personal"));
        let t1 = resolve_target(&ps, "-").unwrap();
        record_switch(&mut ps, &t1);
        let t2 = resolve_target(&ps, "-").unwrap();
        record_switch(&mut ps, &t2);
        assert_eq!(ps.current.as_deref(), Some("work"));
        assert_eq!(ps.previous.as_deref(), Some("personal"));
    }

    #[test]
    fn snapshot_refuses_to_repoint_an_alias_at_another_account() {
        let mut ps = ps_with(Some("work"), None);
        let fresh = json!({"claudeAiOauth": {"accessToken": "new"}});
        // Same account: written.
        assert_eq!(
            apply_snapshot(&mut ps, "work", "work@x.com", fresh.clone()),
            Refreshed::Wrote
        );
        assert_eq!(
            ps.accounts["work"].data["claudeAiOauth"]["accessToken"],
            json!("new")
        );
        // Different account: refused, alias untouched.
        assert_eq!(
            apply_snapshot(
                &mut ps,
                "work",
                "someone@else.com",
                json!({"claudeAiOauth": {}})
            ),
            Refreshed::Mismatch {
                live: "someone@else.com".into(),
                saved: "work@x.com".into(),
            }
        );
        assert_eq!(ps.accounts["work"].email, "work@x.com");
        assert_eq!(
            ps.accounts["work"].data["claudeAiOauth"]["accessToken"],
            json!("new")
        );
        // Unknown alias is a no-op.
        assert_eq!(
            apply_snapshot(&mut ps, "nope", "work@x.com", json!({})),
            Refreshed::Skipped
        );
    }

    #[test]
    fn live_is_newer_compares_expiry() {
        let stored = |ms: i64| json!({"claudeAiOauth": {"expiresAt": ms}});
        assert!(live_is_newer(&stored(100), &json!({"expiresAt": 101})));
        assert!(!live_is_newer(&stored(100), &json!({"expiresAt": 100})));
        assert!(!live_is_newer(&stored(100), &json!({"expiresAt": 99})));
        // Nothing saved yet, but something live: worth capturing.
        assert!(live_is_newer(&json!({}), &json!({"expiresAt": 1})));
        // No usable live timestamp: leave the saved copy alone.
        assert!(!live_is_newer(&stored(100), &json!({})));
    }

    #[test]
    fn whoami_matches_alias_by_email() {
        let ps = ps_with(Some("work"), None);
        assert_eq!(matched_alias(&ps, "work@x.com").as_deref(), Some("work"));
        assert_eq!(
            matched_alias(&ps, "personal@x.com").as_deref(),
            Some("personal")
        );
        assert_eq!(matched_alias(&ps, "nobody@x.com"), None);
    }
}

#[cfg(all(test, not(target_os = "macos")))]
mod renewal_tests {
    use super::*;
    use crate::{routing::store::Store, testenv::TestEnv};
    use serde_json::json;

    const MIN: i64 = 60_000;

    fn save_account(alias: &str, refresh: &str, left_ms: i64) {
        let email = format!("{alias}@example.test");
        let mut state = State::load().unwrap();
        state.claude_mut().accounts.insert(
            alias.into(),
            Account {
                kind: None,
                email: email.clone(),
                data: json!({
                    "claudeAiOauth": {
                        "accessToken": "access-old",
                        "refreshToken": refresh,
                        "expiresAt": usage::now() * 1000 + left_ms,
                        "scopes": ["user:inference"],
                    },
                    "oauthAccount": {"emailAddress": email},
                }),
            },
        );
        state.save().unwrap();
    }

    fn email(alias: &str) -> String {
        format!("{alias}@example.test")
    }

    fn saved(alias: &str) -> Value {
        State::load().unwrap().claude().accounts[alias].data["claudeAiOauth"].clone()
    }

    fn live_session(alias: &str) {
        Store::default_path()
            .unwrap()
            .register_pinned(alias, &email(alias))
            .unwrap();
    }

    fn assert_no_secrets(log: &str) {
        for secret in ["access-", "refresh-", "sk-", "refreshToken", "accessToken"] {
            assert!(!log.contains(secret), "{secret} leaked into: {log}");
        }
    }

    #[test]
    fn live_session_blocks_early_renewal_of_current_alias() {
        let env = TestEnv::new();
        save_account("work", "refresh-old", 20 * MIN);
        let mut state = State::load().unwrap();
        state.claude_mut().current = Some("work".into());
        state.save().unwrap();
        live_session("work");
        renew_native_account_within("work", &email("work"), 30 * MIN).unwrap();
        renew_native_account("work", &email("work")).unwrap();
        assert_eq!(env.exchanges(), 0);
        assert_eq!(saved("work")["refreshToken"], "refresh-old");
        assert_eq!(env.log(), "");
    }

    #[test]
    fn near_expiry_renews_despite_live_sessions_and_logs_without_secrets() {
        let env = TestEnv::new();
        env.unrelated_live_login();
        env.profile_for("work", &email("work"));
        save_account("work", "refresh-old", 10 * MIN);
        live_session("work");
        live_session("work");
        renew_native_account("work", &email("work")).unwrap();
        assert_eq!(env.exchanges(), 1);
        assert_eq!(saved("work")["refreshToken"], "refresh-new");
        let profile = claude::read_profile_oauth(&env.profile("work"))
            .unwrap()
            .unwrap();
        assert_eq!(profile["accessToken"], "access-new");
        assert!(profile.get("refreshToken").is_none());
        let log = env.log();
        assert!(
            log.contains("work: renewed (near expiry, ")
                && log.contains("m left, 2 live sessions); new token expires 20"),
            "{log}"
        );
        assert_no_secrets(&log);
    }

    #[test]
    fn idle_alias_renews_when_due_and_fresh_ones_wait() {
        let env = TestEnv::new();
        env.unrelated_live_login();
        save_account("due", "refresh-old", 4 * MIN);
        save_account("fresh", "refresh-old", 20 * MIN);
        let results = refresh_idle_expired(|_| false).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, "due");
        assert!(results[0].1.is_ok());
        assert_eq!(env.exchanges(), 1);
        assert_eq!(saved("due")["refreshToken"], "refresh-new");
        assert_eq!(saved("fresh")["refreshToken"], "refresh-old");
        let log = env.log();
        assert!(log.contains("due: renewed (idle, no sessions, "), "{log}");
        assert_no_secrets(&log);
    }

    #[test]
    fn concurrent_refreshers_of_one_profile_exchange_once() {
        let env = TestEnv::new();
        env.unrelated_live_login();
        env.profile_for("work", &email("work"));
        save_account("work", "refresh-old", 4 * MIN);
        env.slow_exchange(300);
        let poll = std::thread::spawn(|| refresh_idle_expired(|_| false).unwrap());
        let maintain = std::thread::spawn(|| renew_native_account("work", &email("work")));
        let polled = poll.join().unwrap();
        maintain.join().unwrap().unwrap();
        assert!(polled.iter().all(|(_, result)| result.is_ok()));
        assert_eq!(env.exchanges(), 1);
        assert_eq!(saved("work")["refreshToken"], "refresh-new");
        assert_eq!(env.log().matches("work: renewed").count(), 1);
    }

    #[test]
    fn profile_lock_holds_off_the_exchange() {
        let env = TestEnv::new();
        env.unrelated_live_login();
        save_account("work", "refresh-old", 4 * MIN);
        let held = renewal::profile_lock("work").unwrap();
        let renew = std::thread::spawn(|| renew_native_account("work", &email("work")));
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(env.exchanges(), 0);
        drop(held);
        renew.join().unwrap().unwrap();
        assert_eq!(env.exchanges(), 1);
    }

    #[test]
    fn failed_renewal_is_logged_once_with_its_reason() {
        let env = TestEnv::new();
        env.unrelated_live_login();
        save_account("work", "refresh-spent", 4 * MIN);
        let error = renew_native_account("work", &email("work")).unwrap_err();
        crate::accounts::log_renewal_failure("work", &error);
        let log = env.log();
        assert_eq!(log.lines().count(), 1, "{log}");
        assert!(
            log.contains("work: renewal (idle, no sessions, ")
                && log.contains("failed: token refresh failed: HTTP 400 invalid_grant"),
            "{log}"
        );
        assert_eq!(saved("work")["refreshToken"], "refresh-spent");
        assert_no_secrets(&log);
    }
}
