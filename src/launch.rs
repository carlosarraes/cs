use crate::session_control::{Controls, Session, Target};
use crate::{
    routing::{sessions::Process, store::Store},
    state, util,
};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::{ffi::OsString, path::PathBuf};

#[derive(Serialize, Deserialize)]
pub struct Endpoint {
    pub port: u16,
    pub process: Process,
}
pub fn endpoint_path() -> Result<PathBuf> {
    Ok(state::state_path()?.with_file_name("proxy.json"))
}
/// Port of a live session router, if one answers.
fn router_port() -> Option<u16> {
    let bytes = std::fs::read(endpoint_path().ok()?).ok()?;
    let endpoint: Endpoint = serde_json::from_slice(&bytes).ok()?;
    (endpoint.process.alive() && serves_hot_route(endpoint.port)).then_some(endpoint.port)
}

/// Routers from before per-request switching lack `/hot`; sessions must not point at them.
fn serves_hot_route(port: u16) -> bool {
    use std::io::{Read, Write};
    let timeout = std::time::Duration::from_millis(500);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(&addr, timeout) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let mut reply = [0u8; 16];
    stream
        .write_all(b"GET /hot HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n")
        .and_then(|_| stream.read(&mut reply))
        .is_ok_and(|n| {
            reply[..n].starts_with(b"HTTP/1.1 200") || reply[..n].starts_with(b"HTTP/1.0 200")
        })
}

/// Starts `cs start` in the background when no router is running, so sessions
/// can switch accounts per request. `None` falls back to restart-based switching.
fn ensure_router() -> Option<u16> {
    if std::env::var_os("CS_NO_ROUTER").is_some() {
        return None;
    }
    if let Some(port) = router_port() {
        return Some(port);
    }
    let running = std::fs::read(endpoint_path().ok()?)
        .ok()
        .and_then(|b| serde_json::from_slice::<Endpoint>(&b).ok())
        .is_some_and(|e| e.process.alive());
    if running {
        eprintln!("cs: the running session router predates instant switching; restart `cs start` to enable it");
        return None;
    }
    use std::os::unix::process::CommandExt;
    eprintln!("cs: starting the session router in the background");
    std::process::Command::new(std::env::current_exe().ok()?)
        .arg("start")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while std::time::Instant::now() < deadline {
        if let Some(port) = router_port() {
            return Some(port);
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    eprintln!(
        "cs: session router did not start; account switches will restart Claude (see cs logs)"
    );
    None
}

fn hot_base_url(port: u16, token: &str) -> String {
    format!("http://127.0.0.1:{port}/s/{token}")
}

pub fn write_endpoint(port: u16) -> Result<()> {
    util::atomic_write(
        &endpoint_path()?,
        &serde_json::to_vec(&Endpoint {
            port,
            process: Process::current()?,
        })?,
    )
}
pub fn run(mut args: Vec<OsString>, requested: Option<&str>) -> Result<()> {
    if args.first().is_some_and(|arg| arg == "claude") {
        args.remove(0);
    }
    if let Some(name) = requested {
        resolve_account(&state::State::load()?, name).map(|_| ())?;
    }
    if utility_command(&args) {
        return run_utility(args, requested);
    }
    let source = crate::native::source_config()?;
    let root = crate::conversation::resolve(&mut args, &source, &std::env::current_dir()?)?;
    crate::conversation::ensure_not_running(&root, &source)?;
    crate::native::maintain()?;
    let mut accounts = state::State::load()?;
    let forced = requested
        .map(|name| resolve_account(&accounts, name).map(|(alias, _)| alias.to_string()))
        .transpose()?
        .or_else(|| {
            accounts
                .claude()
                .current
                .as_ref()
                .filter(|alias| {
                    accounts
                        .claude()
                        .accounts
                        .get(*alias)
                        .is_some_and(state::Account::is_key)
                })
                .cloned()
        });
    if forced.is_none()
        && accounts
            .claude()
            .accounts
            .values()
            .all(state::Account::is_key)
    {
        bail!("no subscription accounts for automatic routing; use cs run --account <key-alias>");
    }
    if let Some(alias) = forced
        .as_ref()
        .filter(|alias| accounts.claude().accounts[*alias].is_key())
    {
        let known = Store::default_path()?
            .update(|s| Ok(s.key_sessions.get(&root).is_some_and(|a| a == alias)))?;
        if !known && crate::conversation::has_log(&root, &source)? {
            bail!("conversation has no attribution to this key; start a new conversation with cs run --account {alias}");
        }
    }
    let cfg = crate::config::load()?.routing;
    let mut observation = crate::usage::Observation::load()?.unwrap_or_default();
    if let Some(alias) = forced
        .as_ref()
        .filter(|alias| !accounts.claude().accounts[*alias].is_key())
    {
        let account = &accounts.claude().accounts[alias];
        if !crate::routing::store::token_valid(account, crate::usage::now()) {
            bail!("{alias}: token expired or unavailable; refresh this account; no fallback");
        }
        let cached = observation
            .accounts
            .get(alias)
            .and_then(|entry| fresh_pinned_usage(entry, crate::usage::now()));
        let usage = match cached {
            Some(usage) => usage,
            None => crate::usage::fetch(
                account.data["claudeAiOauth"]["accessToken"]
                    .as_str()
                    .unwrap(),
            )
            .with_context(|| format!("{alias}: cannot verify quota; no fallback"))?,
        };
        validate_pin(alias, account, &usage, crate::usage::now())?;
        observation.accounts.insert(
            alias.clone(),
            crate::usage::Entry::new(crate::usage::Reading::Known(usage), crate::usage::now()),
        );
    } else if forced.is_none()
        && crate::routing::policy::select(
            &observation
                .accounts
                .iter()
                .filter(|(alias, _)| {
                    accounts
                        .claude()
                        .accounts
                        .get(*alias)
                        .is_some_and(|account| {
                            crate::routing::store::token_valid(account, crate::usage::now())
                        })
                })
                .map(|(alias, entry)| (alias.clone(), entry.clone()))
                .collect(),
            &Default::default(),
            crate::usage::now(),
            cfg.five_hour_ceiling,
            cfg.weekly_ceiling,
            cfg.max_usage_age_secs as i64,
        )
        .is_none()
    {
        crate::accounts::poll()?;
        accounts = state::State::load()?;
        observation = crate::usage::Observation::load()?.unwrap_or_default();
    }
    let store = Store::default_path()?;
    let token = store.register()?;
    let result = (|| -> Result<()> {
        let (account, alias) = store.reserve_native(
            &token,
            &root,
            forced.as_deref(),
            &accounts,
            &observation.accounts,
            &cfg,
        )?;
        let profile = crate::native::prepare(&alias, &account, &source)?;
        let mut command = if account.is_key() {
            crate::native::verify_key(&profile, &alias)?;
            crate::native::key_command(&profile, args.clone(), &alias)?
        } else {
            crate::native::verify(&profile, &alias, &account.email)?;
            crate::native::command(&profile, args.clone())?
        };
        command.env("CS_NATIVE_LEASE", &token);
        let hot = if account.is_key() {
            None
        } else {
            ensure_router()
        };
        if let Some(port) = hot {
            command.env("ANTHROPIC_BASE_URL", hot_base_url(port, &token));
            store.mark_hot(&token)?;
        }
        use std::io::IsTerminal;
        let unsupported = if account.is_key() {
            Some("API key conversations cannot change accounts; start a new conversation".into())
        } else if !std::io::stdin().is_terminal() {
            Some("headless sessions cannot be switched while running".into())
        } else {
            crate::session_control::resume_args(&args, &root)
                .err()
                .map(|e| e.to_string())
        };
        Controls::default_path()?.update(|sessions| {
            sessions.insert(
                token.clone(),
                Session {
                    generation: String::new(),
                    owner: Process::current()?,
                    child: None,
                    root: root.clone(),
                    alias: alias.clone(),
                    email: account.email.clone(),
                    busy: true,
                    last_prompt_at_ms: 0,
                    agents: Default::default(),
                    unsupported,
                    request: None,
                    switching: false,
                    starting: None,
                    error: None,
                    cwd: std::env::current_dir()?,
                },
            );
            Ok(())
        })?;
        if account.is_key() {
            eprintln!(
                "cs: {root} -> {alias} [key] {}",
                account.key_hint().unwrap_or("sk-ant-…????")
            );
        } else {
            eprintln!(
                "cs: {root} -> {alias} ({}) — native claude.ai login",
                account.email
            );
        }
        let status = supervise(
            command,
            &store,
            &token,
            &alias,
            &account.email,
            &args,
            &source,
            !account.is_key(),
        )?;
        if !status.success() {
            let actual_alias = Controls::default_path()?
                .update(|s| Ok(s.get(&token).map(|c| c.alias.clone()).unwrap_or(alias)))?;
            bail!("{actual_alias}: Claude exited with {status}; no account fallback");
        }
        Ok(())
    })();
    let cleanup = store.unregister(&token);
    let controls_cleanup = Controls::default_path()?.update(|sessions| {
        sessions.remove(&token);
        Ok(())
    });
    result.and(cleanup).and(controls_cleanup)
}

fn utility_command(args: &[OsString]) -> bool {
    match args.first().and_then(|a| a.to_str()) {
        Some("mcp" | "doctor") => true,
        Some("auth") => args.get(1).is_some_and(|a| a == "status"),
        Some("--version" | "-v" | "--help" | "-h") => args.len() == 1,
        _ => false,
    }
}

fn run_utility(args: Vec<OsString>, requested: Option<&str>) -> Result<()> {
    let saved = state::State::load()?;
    let name = requested
        .or(saved.claude().current.as_deref())
        .context("no selected account; use cs run --account <alias> -- <command>")?;
    let (alias, account) = resolve_account(&saved, name)?;
    if account.is_key() {
        let source = crate::native::source_config()?;
        let profile = crate::native::prepare(alias, account, &source)?;
        let status = crate::native::key_command(&profile, Vec::new(), alias)?
            .args(args)
            .env_remove("CS_NATIVE_LEASE")
            .env_remove("CS_NATIVE_GENERATION")
            .status()
            .context("launching Claude utility command")?;
        if !status.success() {
            bail!("{alias}: Claude exited with {status}; no fallback");
        }
        return Ok(());
    }
    crate::commands::renew_native_account(alias, &account.email)
        .with_context(|| format!("account \"{alias}\": credentials unavailable; no fallback"))?;
    let updated = state::State::load()?;
    let current = updated
        .claude()
        .accounts
        .get(alias)
        .context("account was removed")?;
    if current.email != account.email {
        bail!("{alias}: account identity changed; no fallback");
    }
    if !crate::routing::store::token_valid(current, crate::usage::now()) {
        bail!("{alias}: token expired or unavailable; refresh this account; no fallback");
    }
    let source = crate::native::source_config()?;
    let profile = crate::native::prepare(alias, current, &source)?;
    crate::native::verify(&profile, alias, &current.email)?;
    // Claude requires global options before utility subcommands such as mcp list.
    let mut command = crate::native::command(&profile, Vec::new())?;
    command
        .args(args)
        .env_remove("CS_NATIVE_LEASE")
        .env_remove("CS_NATIVE_GENERATION");
    eprintln!(
        "cs: {alias} ({}) — utility command; no model quota required",
        current.email
    );
    let status = command
        .status()
        .context("launching Claude utility command")?;
    if !status.success() {
        bail!("{alias}: Claude exited with {status}; no account fallback");
    }
    Ok(())
}

struct RunningChild(std::process::Child);
impl Drop for RunningChild {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

struct MovePreparation {
    target: Target,
    root: String,
    old_alias: String,
    old_email: String,
    next: Option<crate::native::NativeCommand>,
    rollback: Option<crate::native::NativeCommand>,
    stage: MoveStage,
    since: std::time::Instant,
}
#[derive(PartialEq)]
enum MoveStage {
    Stopping,
    Starting,
    Restoring,
}

fn spawn_managed(
    command: &mut std::process::Command,
    store: &Store,
    controls: &Controls,
    token: &str,
) -> Result<RunningChild> {
    controls.update(|sessions| {
        let session = sessions.get_mut(token).context("missing session control")?;
        session.generation = uuid::Uuid::new_v4().to_string();
        command.env("CS_NATIVE_GENERATION", &session.generation);
        // Hooks acquire this lock too, so they cannot observe an unregistered child.
        let mut child = RunningChild(command.spawn().context("launching Claude")?);
        let Some(process) = Process::read(child.0.id()) else {
            if child.0.try_wait()?.is_some() {
                return Ok(child);
            }
            bail!("could not register the running Claude process");
        };
        session.child = Some(process.clone());
        store.update(|s| {
            s.leases
                .get_mut(token)
                .context("missing launch lease")?
                .process = if session.switching {
                session.owner.clone()
            } else {
                process
            };
            Ok(())
        })?;
        Ok(child)
    })
}

fn checked_destination(name: &str) -> Result<(String, state::Account)> {
    let saved = state::State::load()?;
    let (alias, account) = resolve_account(&saved, name)?;
    if account.is_key() {
        crate::accounts::read_key(alias)?;
        return Ok((alias.into(), account.clone()));
    }
    if let Err(error) = crate::commands::renew_native_account(alias, &account.email) {
        eprintln!("cs: {}", crate::renewal::unavailable(alias, &error));
    }
    let saved = state::State::load()?;
    let (alias, account) = resolve_account(&saved, name)?;
    if !crate::routing::store::token_valid(account, crate::usage::now()) {
        bail!(
            "{alias}: destination credentials are expired or unavailable; sessions were not moved"
        );
    }
    let observation = crate::usage::Observation::load()?.unwrap_or_default();
    let usage = match observation
        .accounts
        .get(alias)
        .and_then(|e| fresh_pinned_usage(e, crate::usage::now()))
    {
        Some(usage) => usage,
        None => crate::usage::fetch(
            account.data["claudeAiOauth"]["accessToken"]
                .as_str()
                .unwrap(),
        )
        .with_context(|| format!("{alias}: cannot verify destination quota"))?,
    };
    validate_pin(alias, account, &usage, crate::usage::now())?;
    Ok((alias.into(), account.clone()))
}

fn prepare_move(
    session: &Session,
    args: &[OsString],
    source: &std::path::Path,
    token: &str,
) -> Result<MovePreparation> {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        bail!("headless sessions cannot be switched while running");
    }
    if let Some(reason) = &session.unsupported {
        bail!("{reason}");
    }
    let target = session.request.clone().context("missing switch request")?;
    let (alias, account) = checked_destination(&target.alias)?;
    if alias != target.alias || account.email != target.email {
        bail!("destination account identity changed; switch canceled");
    }
    if !std::fs::metadata(&session.cwd)
        .context("original project directory is unavailable; session was not stopped")?
        .is_dir()
    {
        bail!("original project directory is not a directory; session was not stopped");
    }
    let resumed = crate::session_control::resume_args(args, &session.root)?;
    let profile = crate::native::prepare(&alias, &account, source)?;
    let mut next = if account.is_key() {
        crate::native::verify_key(&profile, &alias)?;
        crate::native::key_command(&profile, resumed.clone(), &alias)?
    } else {
        crate::native::verify(&profile, &alias, &account.email)?;
        crate::native::command(&profile, resumed.clone())?
    };
    next.env("CS_NATIVE_LEASE", token).current_dir(&session.cwd);
    let original_profile = crate::native::profile_path(&session.alias)?;
    crate::native::verify(&original_profile, &session.alias, &session.email)?;
    let mut rollback = crate::native::command(&original_profile, resumed)?;
    rollback
        .env("CS_NATIVE_LEASE", token)
        .current_dir(&session.cwd);
    let hot = Store::default_path()?.read(|s| Ok(s.leases.get(token).is_some_and(|l| l.hot)))?;
    if let Some(port) = router_port().filter(|_| hot) {
        rollback.env("ANTHROPIC_BASE_URL", hot_base_url(port, token));
        if !account.is_key() {
            next.env("ANTHROPIC_BASE_URL", hot_base_url(port, token));
        }
    }
    Ok(MovePreparation {
        target,
        root: session.root.clone(),
        old_alias: session.alias.clone(),
        old_email: session.email.clone(),
        next: Some(next),
        rollback: Some(rollback),
        stage: MoveStage::Stopping,
        since: std::time::Instant::now(),
    })
}

#[allow(clippy::too_many_arguments)]
fn supervise(
    mut command: crate::native::NativeCommand,
    store: &Store,
    token: &str,
    alias: &str,
    email: &str,
    args: &[OsString],
    source: &std::path::Path,
    mut renew_credentials: bool,
) -> Result<std::process::ExitStatus> {
    use std::{
        io::IsTerminal,
        time::{Duration, Instant},
    };
    use tokio::signal::unix::{signal, SignalKind};
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let mut hangup = signal(SignalKind::hangup())?;
        let controls = Controls::default_path()?;
        let mut child = spawn_managed(&mut command, store, &controls, token)?;
        let mut active_alias = alias.to_string();
        let mut active_email = email.to_string();
        let mut last_sync = Instant::now();
        let mut renewal: Option<std::process::Child> = None;
        let mut renewal_notice: Option<String> = None;
        let mut stopping: Option<Instant> = None;
        let mut terminating = false;
        let mut moving: Option<MovePreparation> = None;
        loop {
            if let Some(status) = child.0.try_wait()? {
                if terminating { return Ok(status); }
                let Some(move_) = moving.as_mut() else { return Ok(status); };
                let confirmed = controls.update(|s| Ok(s.get(token).is_some_and(|c| !c.switching && c.starting.is_none())))?;
                if move_.stage != MoveStage::Stopping && confirmed { return Ok(status); }
                let destination = if move_.stage == MoveStage::Stopping {
                    move_.stage = MoveStage::Starting;
                    command = move_.next.take().context("missing destination command")?;
                    move_.target.clone()
                } else if move_.stage == MoveStage::Starting {
                    eprintln!("cs: {}: destination failed to resume; restoring {}", move_.root, move_.old_alias);
                    move_.stage = MoveStage::Restoring;
                    command = move_.rollback.take().context("missing recovery command")?;
                    Target { interrupt: false, id: move_.target.id.clone(), alias: move_.old_alias.clone(), email: move_.old_email.clone() }
                } else {
                    bail!("conversation {} could not resume on either account; reopen it with cs run --account {} -- --resume {}", move_.root, move_.old_alias, move_.root);
                };
                controls.update(|sessions| {
                    let session = sessions.get_mut(token).context("missing switching session")?;
                    session.starting = Some(destination.clone());
                    session.switching = true;
                    session.busy = true;
                    if move_.stage == MoveStage::Restoring { session.error = Some("destination failed; restoring original account".into()); }
                    Ok(())
                })?;
                active_alias = destination.alias;
                active_email = destination.email;
                match spawn_managed(&mut command, store, &controls, token) {
                    Ok(replacement) => child = replacement,
                    Err(error) => {
                        eprintln!("cs: {}: could not start {}: {error}", move_.root, active_alias);
                        // Keep the reaped child so the next iteration enters recovery.
                        continue;
                    }
                }
                move_.since = Instant::now();
                stopping = None;
                last_sync = Instant::now();
                continue;
            }
            if let Some(move_) = moving.as_mut() {
                if move_.stage != MoveStage::Stopping {
                    let confirmed = controls.update(|s| Ok(s.get(token).is_some_and(|c| !c.switching && c.starting.is_none())))?;
                    if confirmed {
                        if move_.stage == MoveStage::Starting {
                            eprintln!("cs: {} moved: {} -> {} (same conversation resumed)", move_.root, move_.old_alias, move_.target.alias);
                        } else {
                            controls.update(|s| {
                                if let Some(c) = s.get_mut(token) { c.error = Some("destination failed; original account restored".into()); }
                                Ok(())
                            })?;
                            eprintln!("cs: {}: switch failed; conversation restored on {}", move_.root, move_.old_alias);
                        }
                        renew_credentials = state::State::load()?.claude().accounts.get(&active_alias).is_some_and(|a| !a.is_key());
                        moving = None;
                    } else if move_.since.elapsed() > Duration::from_secs(60) {
                        let _ = child.0.kill();
                    }
                }
            }
            if stopping.is_some_and(|time| time.elapsed() >= Duration::from_secs(5)) { let _ = child.0.kill(); }
            if moving.is_none() && !terminating {
                if let Some(session) = controls.claim(token)? {
                    match prepare_move(&session, args, source, token) {
                        Ok(prepared) => {
                            let still_idle = controls.update(|s| {
                                if !s.get(token).is_some_and(|c| c.root == session.root && c.alias == session.alias && (prepared.target.interrupt || c.can_switch()) && c.child.as_ref() == session.child.as_ref()) { return Ok(false); }
                                store.update(|s| {
                                    s.leases.get_mut(token).context("missing launch lease")?.process = Process::current()?;
                                    Ok(())
                                })?;
                                unsafe { libc::kill(child.0.id() as i32, libc::SIGTERM); }
                                Ok(true)
                            })?;
                            if still_idle {
                                eprintln!("cs: {}: resuming on {}", prepared.root, prepared.target.alias);
                                stopping = Some(Instant::now());
                                moving = Some(prepared);
                            } else {
                                controls.cancel(token, "session changed during switch preparation; retry".into())?;
                            }
                        }
                        Err(error) => {
                            eprintln!("cs: targeted switch failed; session kept on {active_alias}: {error}");
                            controls.cancel(token, error.to_string())?;
                        }
                    }
                }
            }
            if let Some(task) = renewal.as_mut() {
                if task.try_wait()?.is_some() {
                    use std::io::Read;
                    let mut out = String::new();
                    if let Some(mut stdout) = task.stdout.take() { let _ = stdout.read_to_string(&mut out); }
                    renewal_notice = crate::native::notice_shown(&out);
                    renewal = None;
                }
            }
            if renew_credentials && last_sync.elapsed() >= Duration::from_secs(30) && renewal.is_none() && stopping.is_none() && moving.is_none() {
                use std::os::unix::process::CommandExt;
                // Finish persisting a rotating grant even if the conversation exits meanwhile.
                renewal = Some(std::process::Command::new(std::env::current_exe()?)
                    .args(["native-maintain", &active_alias, &active_email])
                    .env(crate::native::NOTICE_SEEN_ENV, renewal_notice.as_deref().unwrap_or(""))
                    .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped())
                    .process_group(0).spawn()?);
                last_sync = Instant::now();
            }
            tokio::select! {
                _ = interrupt.recv() => {
                    // Terminal SIGINT already reaches Claude's process group.
                    if !std::io::stdin().is_terminal() { unsafe { libc::kill(child.0.id() as i32, libc::SIGINT); } }
                }
                _ = terminate.recv() => { unsafe { libc::kill(child.0.id() as i32, libc::SIGTERM); } stopping = Some(Instant::now()); terminating = true; }
                _ = hangup.recv() => { unsafe { libc::kill(child.0.id() as i32, libc::SIGHUP); } stopping = Some(Instant::now()); terminating = true; }
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
        }
    })
}

pub fn native_event() -> Result<()> {
    use std::io::Read;
    let Ok(token) = std::env::var("CS_NATIVE_LEASE") else {
        return Ok(());
    };
    let mut input = String::new();
    std::io::stdin()
        .take(16 * 1024 * 1024)
        .read_to_string(&mut input)?;
    let event: serde_json::Value = serde_json::from_str(&input)?;
    let root = event["session_id"]
        .as_str()
        .context("native event has no conversation ID")?;
    let kind = event["hook_event_name"]
        .as_str()
        .context("native event has no event name")?;
    if let Err(error) = Controls::default_path()?.event(
        &token,
        root,
        kind,
        &event,
        std::env::var("CS_NATIVE_GENERATION").ok().as_deref(),
    ) {
        if kind == "UserPromptSubmit" {
            println!(
                "{}",
                serde_json::json!({"decision":"block","reason":error.to_string()})
            );
            return Ok(());
        }
        println!(
            "{}",
            serde_json::json!({"continue":false,"stopReason":error.to_string()})
        );
        return Ok(());
    }
    if kind == "Stop" {
        crate::native::sync_all()?;
    }
    Ok(())
}

pub fn switch_targeted(
    destination: &str,
    from: Option<&str>,
    session: Option<&str>,
    interrupt: bool,
) -> Result<()> {
    let accounts = state::State::load()?;
    let source = from
        .map(|name| resolve_account(&accounts, name).map(|(alias, _)| alias.to_string()))
        .transpose()?;
    if let Some(root) = session {
        uuid::Uuid::parse_str(root)
            .context("--session requires a conversation UUID from cs sessions")?;
    }
    let (destination_alias, destination_account) = resolve_account(&accounts, destination)?;
    let hot_capable = !destination_account.is_key();
    let mut selected = Store::default_path()?.update(|s| {
        Ok(s.leases
            .iter()
            .filter_map(|(token, lease)| {
                let root = lease.root.as_ref()?;
                let binding = s.bindings.get(root)?;
                let matches = (source.is_none() && session.is_none())
                    || source
                        .as_deref()
                        .is_some_and(|alias| alias == binding.alias)
                    || session.is_some_and(|id| id == root);
                (matches && binding.alias != destination_alias).then(|| {
                    (
                        token.clone(),
                        root.clone(),
                        binding.alias.clone(),
                        lease.process.clone(),
                        lease.hot,
                    )
                })
            })
            .collect::<Vec<_>>())
    })?;
    if source.is_none() && session.is_none() {
        let controls = Controls::default_path()?.update(|sessions| Ok(sessions.clone()))?;
        selected.retain(|(token, root, _, _, hot)| {
            if *hot && hot_capable {
                return true;
            }
            let reason = match controls.get(token) {
                Some(control) => control.unsupported.as_deref(),
                None => Some("launcher does not support targeted switching; reopen it with the updated cs run"),
            };
            if let Some(reason) = reason {
                eprintln!("Skipped {root}: {reason}");
                false
            } else {
                true
            }
        });
    }
    if selected.is_empty() {
        if source.is_none() && session.is_none() {
            return Ok(());
        }
        bail!("no matching live conversations need moving to {destination_alias}; use cs sessions to see current assignments");
    }
    let (alias, account) = checked_destination(destination)?;
    let target = Target {
        interrupt,
        id: uuid::Uuid::new_v4().to_string(),
        alias,
        email: account.email,
    };
    let controls = Controls::default_path()?;
    let (hot, selected): (Vec<_>, Vec<_>) = selected
        .into_iter()
        .partition(|(_, _, _, _, hot)| *hot && hot_capable);
    if !hot.is_empty() {
        let roots: Vec<String> = hot.iter().map(|(_, root, ..)| root.clone()).collect();
        // The process keeps its launch profile; only the account its requests use changes.
        Store::default_path()?.rebind(&roots, &target.alias, &target.email)?;
        for (_, root, old, ..) in &hot {
            println!(
                "Switched {root}: {old} -> {} (next request uses it; no restart)",
                target.alias
            );
        }
    }
    if selected.is_empty() {
        return Ok(());
    }
    let selected: Vec<_> = selected
        .into_iter()
        .map(|(token, root, old, process, _)| (token, root, old, process))
        .collect();
    let idle = controls.update(|sessions| {
        Ok(selected
            .iter()
            .map(|(token, _, _, _)| sessions.get(token).is_some_and(Session::can_switch))
            .collect::<Vec<_>>())
    })?;
    controls.queue(&selected, &target)?;
    for ((_, root, old, _), idle) in selected.into_iter().zip(idle) {
        println!(
            "Queued {root}: {old} -> {}: {}",
            target.alias,
            if interrupt {
                "interrupting selected session"
            } else if idle {
                "switching now (Claude is idle)"
            } else {
                "waiting for Claude to become idle"
            }
        );
    }
    Ok(())
}

fn resolve_account<'a>(
    accounts: &'a state::State,
    name: &str,
) -> Result<(&'a str, &'a state::Account)> {
    let saved = &accounts.claude().accounts;
    if let Some((alias, account)) = saved.get_key_value(name) {
        return Ok((alias, account));
    }
    let mut matches = saved
        .iter()
        .filter(|(_, account)| account.email.eq_ignore_ascii_case(name));
    let Some((alias, account)) = matches.next() else {
        bail!("{name}: unknown account; use cs list to see saved aliases and emails");
    };
    if matches.next().is_some() {
        bail!("{name}: ambiguous email; choose an explicit account alias from cs list");
    }
    Ok((alias, account))
}

fn validate_pin(
    alias: &str,
    account: &state::Account,
    usage: &crate::usage::Usage,
    time: i64,
) -> Result<()> {
    if !crate::routing::store::token_valid(account, time) {
        bail!("{alias}: token expired or unavailable; sign in and refresh this saved account; no fallback");
    }
    for (label, window) in [
        ("five-hour", usage.five_hour.as_ref()),
        ("weekly", usage.seven_day.as_ref()),
    ] {
        if let Some(window) = window {
            if !window.utilization.is_finite() || window.utilization < 0. {
                bail!("{alias}: invalid {label} usage; refusing to launch");
            }
            if window.utilization >= 100. {
                bail!("{alias}: {label} quota exhausted; no fallback");
            }
        }
    }
    Ok(())
}

fn fresh_pinned_usage(entry: &crate::usage::Entry, time: i64) -> Option<crate::usage::Usage> {
    let age = time.checked_sub(entry.fetched_at?)?;
    if !(0..300).contains(&age) {
        return None;
    }
    let usage = entry.reading.known()?;
    for window in usage.five_hour.iter().chain(usage.seven_day.iter()) {
        if let Some(reset) = &window.resets_at {
            if crate::usage::parse_rfc3339(reset)? <= time {
                return None;
            }
        }
    }
    Some(usage.clone())
}

pub fn sessions() -> Result<()> {
    let controls = Controls::default_path()?.update(|sessions| Ok(sessions.clone()))?;
    Store::default_path()?.update(|s| {
        if s.leases.is_empty() {
            println!("No managed Claude sessions running.");
        }
        for (token, lease) in &s.leases {
            let root = lease.root.as_deref().unwrap_or("waiting for first request");
            let account = s
                .bindings
                .get(root)
                .map(|b| b.alias.as_str())
                .unwrap_or("unassigned");
            let status = controls
                .get(token)
                .and_then(|c| {
                    c.request
                        .as_ref()
                        .map(|target| {
                            let reason = if c.switching || target.interrupt {
                                None
                            } else {
                                c.waiting_reason()
                            };
                            format!(
                                "  -> {} (queued{})",
                                target.alias,
                                reason.map(|r| format!("; {r}")).unwrap_or_default()
                            )
                        })
                        .or_else(|| c.error.as_ref().map(|error| format!("  switch: {error}")))
                })
                .unwrap_or_default();
            let mode = if lease.hot { "  [instant switch]" } else { "" };
            println!("{root}  {account}  pid {}{mode}{status}", lease.process.pid);
        }
        Ok(())
    })
}

pub fn t3_claude(args: Vec<OsString>, pick: bool, requested: Option<&str>) -> Result<()> {
    let accounts = state::State::load()?;
    if let Some(name) = requested {
        let (alias, account) = resolve_account(&accounts, name)?;
        if !account.is_key() && !crate::routing::store::token_valid(account, crate::usage::now()) {
            bail!("{alias}: token expired or unavailable; no fallback");
        }
        let pinned = alias.to_string();
        if pick {
            println!("{pinned} ({})", account.email);
            return Ok(());
        }
        return t3_exec(args, accounts, Some(pinned));
    }
    if accounts
        .claude()
        .accounts
        .values()
        .all(state::Account::is_key)
    {
        eprintln!("cs: no saved subscription accounts; routing fallback to current login");
        if pick {
            println!("current");
            return Ok(());
        }
        use std::os::unix::process::CommandExt;
        return Err(std::process::Command::new("claude")
            .args(args)
            .exec()
            .into());
    }
    if pick {
        return t3_pick(accounts);
    }
    t3_exec(args, accounts, None)
}

fn t3_pick(mut accounts: state::State) -> Result<()> {
    let root = uuid::Uuid::new_v4().to_string();
    let cfg = crate::config::load()?.routing;
    let mut observation = crate::usage::Observation::load()?.unwrap_or_default();
    if !has_routable_account(&accounts, &observation, &cfg) {
        crate::accounts::poll()?;
        accounts = state::State::load()?;
        observation = crate::usage::Observation::load()?.unwrap_or_default();
    }
    let store = Store::default_path()?;
    let token = store.register()?;
    let result = store
        .reserve_native(&token, &root, None, &accounts, &observation.accounts, &cfg)
        .map(|(account, alias)| println!("{alias} ({})", account.email));
    result.and(store.unregister(&token))
}

fn has_routable_account(
    accounts: &state::State,
    observation: &crate::usage::Observation,
    cfg: &crate::config::Routing,
) -> bool {
    crate::routing::policy::select(
        &observation
            .accounts
            .iter()
            .filter(|(alias, _)| {
                accounts
                    .claude()
                    .accounts
                    .get(*alias)
                    .is_some_and(|account| {
                        crate::routing::store::token_valid(account, crate::usage::now())
                    })
            })
            .map(|(alias, entry)| (alias.clone(), entry.clone()))
            .collect(),
        &Default::default(),
        crate::usage::now(),
        cfg.five_hour_ceiling,
        cfg.weekly_ceiling,
        cfg.max_usage_age_secs as i64,
    )
    .is_some()
}

/// When every valid subscription token lacks fresh usage, pick one locally instead of
/// failing the t3 probe. Fresh readings that are over ceiling still fail inside reserve.
fn t3_stale_usage_fallback(
    accounts: &state::State,
    observation: &crate::usage::Observation,
    cfg: &crate::config::Routing,
) -> Option<String> {
    if has_routable_account(accounts, observation, cfg) {
        return None;
    }
    let now = crate::usage::now();
    let max_age = cfg.max_usage_age_secs as i64;
    let mut valid: Vec<&String> = accounts
        .claude()
        .accounts
        .iter()
        .filter(|(_, account)| crate::routing::store::token_valid(account, now))
        .map(|(alias, _)| alias)
        .collect();
    if valid.is_empty() {
        return None;
    }
    let fresh = |alias: &str| {
        observation
            .accounts
            .get(alias)
            .and_then(|entry| entry.fetched_at)
            .is_some_and(|fetched| {
                now.checked_sub(fetched)
                    .is_some_and(|age| (0..=max_age).contains(&age))
            })
    };
    if valid.iter().any(|alias| fresh(alias)) {
        return None;
    }
    valid.retain(|alias| {
        !observation
            .accounts
            .get(*alias)
            .and_then(|entry| entry.reading.known())
            .is_some_and(|usage| {
                usage
                    .five_hour
                    .as_ref()
                    .is_some_and(|window| window.utilization >= 100.)
                    || usage
                        .seven_day
                        .as_ref()
                        .is_some_and(|window| window.utilization >= 100.)
            })
    });
    valid.sort();
    valid.into_iter().next().cloned()
}

/// t3 tracks and kills the pid it spawned and expects it to be Claude itself, so this path
/// picks an account from local state only and replaces this process with Claude. No
/// supervisor, credential renewal, or network access may live here.
fn t3_exec(args: Vec<OsString>, accounts: state::State, pin: Option<String>) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let source = crate::native::source_config()?;
    let root = uuid::Uuid::new_v4().to_string();
    let cfg = crate::config::load()?.routing;
    let observation = crate::usage::Observation::load()?.unwrap_or_default();
    let store = Store::default_path()?;
    let token = store.register()?;
    let launch = (|| -> Result<(crate::native::NativeCommand, String, String)> {
        let forced = pin.or_else(|| t3_stale_usage_fallback(&accounts, &observation, &cfg));
        let (account, alias) = store.reserve_native(
            &token,
            &root,
            forced.as_deref(),
            &accounts,
            &observation.accounts,
            &cfg,
        )?;
        let profile = crate::native::prepare_exec(&alias, &account, &source)?;
        let mut command = crate::native::exec_command(&profile, args)?;
        command.env("CS_NATIVE_LEASE", &token);
        Ok((command, alias, account.email))
    })();
    let (mut command, alias, email) = match launch {
        Ok(launch) => launch,
        Err(error) => {
            let _ = store.unregister(&token);
            return Err(error);
        }
    };
    eprintln!("cs: t3-claude -> {alias} ({email})");
    let error = command.exec();
    let _ = store.unregister(&token);
    Err(anyhow::Error::from(error).context("launching Claude"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::{Usage, Window};

    fn accounts() -> state::State {
        let mut state = state::State::default();
        state.claude_mut().accounts.insert("work".into(), state::Account {
            kind: None, email: "carlos@mondrio.io".into(),
            data: serde_json::json!({"claudeAiOauth":{"accessToken":"secret-test-token","expiresAt":2000000}}),
        });
        state
    }

    #[test]
    fn pinned_cache_requires_recent_successful_reading_before_reset() {
        let mut entry = crate::usage::Entry::new(
            crate::usage::Reading::Known(Usage {
                five_hour: Some(Window {
                    utilization: 10.,
                    resets_at: None,
                }),
                seven_day: None,
            }),
            1000,
        );
        assert!(fresh_pinned_usage(&entry, 1299).is_some());
        assert!(fresh_pinned_usage(&entry, 1300).is_none());
        assert!(fresh_pinned_usage(&entry, 999).is_none());
        if let crate::usage::Reading::Known(usage) = &mut entry.reading {
            usage.five_hour.as_mut().unwrap().resets_at = Some("1970-01-01T00:18:20Z".into());
        }
        assert!(fresh_pinned_usage(&entry, 1100).is_none());
        entry.reading = crate::usage::Reading::Unknown {
            reason: "token rejected".into(),
        };
        assert!(fresh_pinned_usage(&entry, 1001).is_none());
    }

    #[test]
    fn unlimited_five_hour_pin_uses_fresh_weekly_quota() {
        let account = accounts().claude().accounts["work"].clone();
        let mut usage = Usage {
            five_hour: None,
            seven_day: Some(Window {
                utilization: 10.,
                resets_at: None,
            }),
        };
        assert!(validate_pin("work", &account, &usage, 1000).is_ok());
        let entry = crate::usage::Entry::new(crate::usage::Reading::Known(usage.clone()), 1000);
        assert!(fresh_pinned_usage(&entry, 1001).is_some());
        usage.seven_day.as_mut().unwrap().utilization = 100.;
        assert!(validate_pin("work", &account, &usage, 1000).is_err());
    }

    #[test]
    fn pin_resolves_alias_or_email_and_rejects_ambiguous_email() {
        let mut state = accounts();
        assert_eq!(resolve_account(&state, "work").unwrap().0, "work");
        assert_eq!(
            resolve_account(&state, "CARLOS@MONDRIO.IO").unwrap().0,
            "work"
        );
        let error = resolve_account(&state, "bogus").unwrap_err().to_string();
        assert!(error.contains("bogus") && error.contains("unknown"));
        let duplicate = state.claude().accounts["work"].clone();
        state
            .claude_mut()
            .accounts
            .insert("duplicate".into(), duplicate);
        assert!(resolve_account(&state, "carlos@mondrio.io")
            .unwrap_err()
            .to_string()
            .contains("ambiguous"));
    }

    #[test]
    fn pin_rejects_unusable_tokens_and_exhausted_quota_without_secrets() {
        let mut account = accounts().claude().accounts["work"].clone();
        let mut usage = Usage {
            five_hour: Some(Window {
                utilization: 0.,
                resets_at: None,
            }),
            seven_day: Some(Window {
                utilization: 98.,
                resets_at: None,
            }),
        };
        assert!(validate_pin("work", &account, &usage, 1000).is_ok());
        usage.seven_day.as_mut().unwrap().utilization = 100.;
        assert!(validate_pin("work", &account, &usage, 1000)
            .unwrap_err()
            .to_string()
            .contains("work: weekly quota exhausted"));
        usage.seven_day = None;
        usage.five_hour.as_mut().unwrap().utilization = 100.;
        assert!(validate_pin("work", &account, &usage, 1000).is_err());
        account.data["claudeAiOauth"]["expiresAt"] = 0.into();
        let error = validate_pin("work", &account, &usage, 1000)
            .unwrap_err()
            .to_string();
        assert!(error.contains("work") && error.contains("expired"));
        assert!(!error.contains("secret-test-token"));
    }
}
