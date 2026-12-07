//! When cs may rotate a saved OAuth grant.
//!
//! Exchanging a refresh token revokes the previous access token. Claude sessions launched
//! through `cs t3-claude` hold only an access token and cannot re-read it mid-request, so a
//! rotation under a live session can kill an in-flight request. Accounts with live sessions
//! therefore renew only when the token is actually about to expire; idle accounts keep the
//! caller's earlier due time so their usage stays pollable.

use crate::{routing::store::Store, state};
use anyhow::Result;
use std::{collections::BTreeMap, fmt, os::unix::fs::DirBuilderExt};

/// Renewal threshold for an account with live sessions. Claude Code treats a token as expired
/// about 5 minutes early, and the daemon polls every minute, so 12 minutes leaves room for a
/// fresh access token to land in the profile before any session gives up on the old one.
pub const NEAR_EXPIRY_MS: i64 = 12 * 60 * 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sessions {
    Known(usize),
    /// The session store could not be read; treated as live.
    Unknown,
}

impl Sessions {
    fn idle(self) -> bool {
        self == Sessions::Known(0)
    }
}

/// Why a renewal is due; rendered into `daemon.log`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reason {
    pub left_ms: i64,
    pub sessions: Sessions,
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let left = if self.left_ms <= 0 {
            "expired".to_string()
        } else {
            format!("{}m left", self.left_ms / 60_000)
        };
        match self.sessions {
            Sessions::Known(0) => write!(f, "idle, no sessions, {left}"),
            Sessions::Known(1) => write!(f, "near expiry, {left}, 1 live session"),
            Sessions::Known(n) => write!(f, "near expiry, {left}, {n} live sessions"),
            Sessions::Unknown => write!(f, "near expiry, {left}, live sessions unknown"),
        }
    }
}

/// Decide whether to rotate a grant now. `idle_margin_ms` is the caller's usual due time and
/// applies only when no session uses the account; otherwise only `NEAR_EXPIRY_MS` counts.
pub fn decide(
    now_ms: i64,
    expires_at: Option<i64>,
    idle_margin_ms: i64,
    sessions: Sessions,
) -> Option<Reason> {
    let left_ms = expires_at?.saturating_sub(now_ms);
    let margin = if sessions.idle() {
        idle_margin_ms
    } else {
        NEAR_EXPIRY_MS
    };
    (left_ms <= margin).then_some(Reason { left_ms, sessions })
}

/// Live sessions per alias, from the routing leases (`cs run` and `cs t3-claude` alike).
pub fn session_counts() -> Option<BTreeMap<String, usize>> {
    Store::default_path()
        .and_then(|store| store.read(|s| Ok(s.counts())))
        .ok()
}

pub fn sessions_in(counts: Option<&BTreeMap<String, usize>>, alias: &str) -> Sessions {
    counts.map_or(Sessions::Unknown, |counts| {
        Sessions::Known(counts.get(alias).copied().unwrap_or(0))
    })
}

pub fn live_sessions(alias: &str) -> Sessions {
    sessions_in(session_counts().as_ref(), alias)
}

/// Serialises every writer of one profile's credentials (exchange, `.credentials.json`, and the
/// macOS Keychain item), so two refreshers can never both spend the same grant. Taken after
/// `accounts::credential_lock` and before `state::lock`. Not re-entrant within a process.
pub fn profile_lock(alias: &str) -> Result<state::LockGuard> {
    let profile = crate::native::profile_path(alias)?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&profile)?;
    state::lock_at(&profile.join(".credentials.lock"), true)
}

/// Context on a failed rotation attempt; `log_renewal_failure` skips errors carrying it because
/// the attempt already logged itself.
#[derive(Debug)]
pub struct Failed(pub Reason);

impl fmt::Display for Failed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "renewal ({}) failed", self.0)
    }
}

/// Renewal of a shared login refused because Claude sessions cs did not start use it. Rotating
/// the grant would spend the refresh token those sessions hold and log them out, so cs waits
/// for them to exit (or to renew the login themselves). `Display` is the full user-facing notice.
#[derive(Debug)]
pub struct Blocked {
    pub alias: String,
    pub left_ms: i64,
    pub sessions: Vec<crate::claude::LiveSession>,
}

const BLOCKED_LISTED: usize = 5;

impl Blocked {
    /// Identifies the set of blocking processes, so a notice repeats only when it changes.
    pub fn key(&self) -> String {
        let mut pids: Vec<_> = self.sessions.iter().map(|s| s.pid).collect();
        pids.sort_unstable();
        pids.iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(",")
    }

    /// One line for `cs logs`.
    pub fn summary(&self) -> String {
        let listed: Vec<_> = self
            .sessions
            .iter()
            .take(BLOCKED_LISTED)
            .map(|s| {
                format!(
                    "pid {} ({})",
                    s.pid,
                    s.cwd.as_deref().unwrap_or("cwd unknown")
                )
            })
            .collect();
        let more = self.sessions.len().saturating_sub(BLOCKED_LISTED);
        let login = if self.left_ms > 0 {
            "login not expired"
        } else {
            "token expired, those sessions renew it themselves"
        };
        format!(
            "account \"{}\": credential renewal paused, {login}; in use by Claude sessions cs did not start: {}{}",
            self.alias,
            listed.join(", "),
            if more > 0 { format!(", +{more} more") } else { String::new() }
        )
    }
}

impl fmt::Display for Blocked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let one = self.sessions.len() == 1;
        let status = if self.left_ms > 0 {
            format!(
                "your login has not expired, {}m left",
                self.left_ms / 60_000
            )
        } else {
            let who = if one {
                "session below renews"
            } else {
                "sessions below renew"
            };
            format!("not a problem with your login: the {who} it when next used")
        };
        writeln!(
            f,
            "account \"{}\": credential renewal is paused ({status}).",
            self.alias
        )?;
        if one {
            writeln!(f, "  A Claude session that cs did not start is using this account's login, and renewing now would log it out:")?;
        } else {
            writeln!(f, "  {} Claude sessions that cs did not start are using this account's login, and renewing now would log them out:", self.sessions.len())?;
        }
        for s in self.sessions.iter().take(BLOCKED_LISTED) {
            write!(f, "    pid {}", s.pid)?;
            if let Some(name) = &s.name {
                write!(f, "  {name:?}")?;
            }
            write!(f, "  {}", s.cwd.as_deref().unwrap_or("(cwd unknown)"))?;
            if let Some(id) = s.session_id.as_deref().filter(|_| !one) {
                write!(f, "  session {id}")?;
            }
            writeln!(f)?;
        }
        let more = self.sessions.len().saturating_sub(BLOCKED_LISTED);
        if more > 0 {
            writeln!(f, "    +{more} more")?;
        }
        let (that, them) = if one {
            ("that session exits", "it")
        } else {
            ("those sessions exit", "them")
        };
        write!(f, "  cs renews it by itself once {that}. To renew now: close {them}, then run `cs refresh`.")?;
        let ids: Vec<_> = self
            .sessions
            .iter()
            .filter_map(|s| s.session_id.as_deref())
            .collect();
        match ids.as_slice() {
            [] => Ok(()),
            [id] if one => write!(f, "\n  To keep working in it, restart it through cs: `cs run -- --resume {id}`."),
            _ => write!(f, "\n  To keep working in one, restart it through cs: `cs run -- --resume <session id>` with its session id above."),
        }
    }
}

impl std::error::Error for Blocked {}

/// The line to print when a renewal attempt before some other action fails.
pub fn unavailable(alias: &str, error: &anyhow::Error) -> String {
    match error.downcast_ref::<Blocked>() {
        Some(blocked) => blocked.to_string(),
        None => format!("account \"{alias}\": credential renewal unavailable: {error:#}"),
    }
}

/// Mark and log a failed rotation. Errors here never include token material: cs composes them,
/// and OAuth HTTP failures carry only the status and error code.
pub fn failed(alias: &str, reason: Reason, error: anyhow::Error) -> anyhow::Error {
    let error = error.context(Failed(reason));
    crate::daemon::record("credentials", &format!("{alias}: {error:#}"));
    error
}

/// Record a successful rotation. Never pass token material here.
pub fn log_renewed(alias: &str, reason: Reason, expires_at_ms: Option<i64>) {
    let expires = expires_at_ms
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M %:z")
                .to_string()
        })
        .unwrap_or_else(|| "unknown".into());
    crate::daemon::record(
        "credentials",
        &format!("{alias}: renewed ({reason}); new token expires {expires}"),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: i64 = 60_000;
    const NOW: i64 = 1_000_000_000;
    const CURRENT_MARGIN: i64 = 30 * MIN;
    const IDLE_MARGIN: i64 = 5 * MIN;

    #[test]
    fn live_sessions_defer_renewal_until_near_expiry() {
        for left in [13 * MIN, 20 * MIN, 29 * MIN, 30 * MIN, 8 * 60 * MIN] {
            assert_eq!(
                decide(NOW, Some(NOW + left), CURRENT_MARGIN, Sessions::Known(7)),
                None,
                "left={left}"
            );
        }
    }

    #[test]
    fn near_expiry_renews_even_with_live_sessions() {
        for left in [NEAR_EXPIRY_MS, 11 * MIN, MIN, 0, -MIN] {
            for margin in [CURRENT_MARGIN, IDLE_MARGIN] {
                assert!(
                    decide(NOW, Some(NOW + left), margin, Sessions::Known(7)).is_some(),
                    "left={left} margin={margin}"
                );
            }
        }
    }

    #[test]
    fn idle_aliases_keep_their_existing_due_time() {
        let idle = Sessions::Known(0);
        assert!(decide(NOW, Some(NOW + 20 * MIN), CURRENT_MARGIN, idle).is_some());
        assert!(decide(NOW, Some(NOW + 31 * MIN), CURRENT_MARGIN, idle).is_none());
        assert!(decide(NOW, Some(NOW + 4 * MIN), IDLE_MARGIN, idle).is_some());
        assert!(decide(NOW, Some(NOW + 6 * MIN), IDLE_MARGIN, idle).is_none());
        assert!(decide(NOW, None, CURRENT_MARGIN, idle).is_none());
    }

    #[test]
    fn unreadable_session_store_is_treated_as_live() {
        assert!(decide(NOW, Some(NOW + 20 * MIN), CURRENT_MARGIN, Sessions::Unknown).is_none());
        assert!(decide(NOW, Some(NOW + 10 * MIN), CURRENT_MARGIN, Sessions::Unknown).is_some());
        assert_eq!(sessions_in(None, "a"), Sessions::Unknown);
        let counts = BTreeMap::from([("a".to_string(), 3)]);
        assert_eq!(sessions_in(Some(&counts), "a"), Sessions::Known(3));
        assert_eq!(sessions_in(Some(&counts), "b"), Sessions::Known(0));
    }

    fn session(pid: i64, id: Option<&str>, name: Option<&str>) -> crate::claude::LiveSession {
        crate::claude::LiveSession {
            pid,
            session_id: id.map(String::from),
            name: name.map(String::from),
            cwd: Some(format!("/work/repo-{pid}")),
        }
    }

    #[test]
    fn blocked_notice_names_the_account_session_and_next_steps() {
        let blocked = Blocked {
            alias: "carraes".into(),
            left_ms: 9 * MIN + 30_000,
            sessions: vec![session(2369, Some("0b6d-root"), Some("ENG-5800"))],
        };
        assert_eq!(
            blocked.to_string(),
            "account \"carraes\": credential renewal is paused (your login has not expired, 9m left).
  A Claude session that cs did not start is using this account's login, and renewing now would log it out:
    pid 2369  \"ENG-5800\"  /work/repo-2369
  cs renews it by itself once that session exits. To renew now: close it, then run `cs refresh`.
  To keep working in it, restart it through cs: `cs run -- --resume 0b6d-root`."
        );
        let anonymous = Blocked {
            sessions: vec![session(2369, None, None)],
            ..blocked
        };
        let text = anonymous.to_string();
        assert!(text.contains("    pid 2369  /work/repo-2369\n"), "{text}");
        assert!(!text.contains("--resume"), "{text}");
    }

    #[test]
    fn blocked_notice_lists_several_sessions_up_to_five() {
        let sessions = (1..=7)
            .map(|pid| session(100 + pid, Some(&format!("root-{pid}")), None))
            .collect();
        let blocked = Blocked {
            alias: "work".into(),
            left_ms: -MIN,
            sessions,
        };
        let text = blocked.to_string();
        assert!(
            text.starts_with(
                "account \"work\": credential renewal is paused (not a problem with your login"
            ),
            "{text}"
        );
        assert!(text.contains("7 Claude sessions that cs did not start are using this account's login, and renewing now would log them out:"), "{text}");
        assert!(
            text.contains("    pid 101  /work/repo-101  session root-1\n"),
            "{text}"
        );
        assert!(
            text.contains("    pid 105  /work/repo-105  session root-5\n    +2 more\n"),
            "{text}"
        );
        assert!(!text.contains("pid 106"), "{text}");
        assert!(text.contains("close them, then run `cs refresh`"), "{text}");
        assert!(
            text.contains("`cs run -- --resume <session id>` with its session id above"),
            "{text}"
        );
        assert_eq!(blocked.key(), "101,102,103,104,105,106,107");
        assert_eq!(
            blocked.summary(),
            "account \"work\": credential renewal paused, token expired, those sessions renew it themselves; \
             in use by Claude sessions cs did not start: \
             pid 101 (/work/repo-101), pid 102 (/work/repo-102), pid 103 (/work/repo-103), \
             pid 104 (/work/repo-104), pid 105 (/work/repo-105), +2 more"
        );
    }

    #[test]
    fn reasons_describe_time_left_and_sessions() {
        let reason = |left_ms, sessions| Reason { left_ms, sessions }.to_string();
        assert_eq!(
            reason(12 * MIN + 30_000, Sessions::Known(7)),
            "near expiry, 12m left, 7 live sessions"
        );
        assert_eq!(
            reason(4 * MIN, Sessions::Known(1)),
            "near expiry, 4m left, 1 live session"
        );
        assert_eq!(reason(-1, Sessions::Known(0)), "idle, no sessions, expired");
        assert_eq!(
            reason(MIN, Sessions::Unknown),
            "near expiry, 1m left, live sessions unknown"
        );
    }
}
