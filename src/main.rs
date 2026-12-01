mod accounts;
mod borrow;
mod borrow_cache;
mod claude;
mod commands;
mod config;
mod conversation;
mod daemon;
mod launch;
mod login;
mod native;
mod policy;
mod proxy;
mod renewal;
mod routing;
mod session_control;
mod snapshot;
mod state;
mod t3_guide;
#[cfg(test)]
mod testenv;
mod usage;
mod util;

use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "cs",
    version,
    about = "Route Claude sessions across accounts and manage account logins",
    arg_required_else_help = true,
    args_conflicts_with_subcommands = true,
    after_help = "Agent guide: cs --llm
t3 shim guide: cs --t3
Examples: cs run -- --resume pm
          cs switch work --only personal
          cs switch work --session <UUID> --interrupt"
)]
struct Cli {
    /// Print a compact agent guide with command examples and routing rules
    #[arg(long)]
    llm: bool,
    /// Print a short guide to using cs as a t3 shim
    #[arg(long)]
    t3: bool,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Pass Claude arguments through account routing for t3
    T3Claude {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<std::ffi::OsString>,
    },
    /// Name the account automatic routing would select
    Pick {
        #[arg(long)]
        borrow: Option<String>,
    },
    /// Owner side of borrowing: print one access-only grant (renews only that account)
    Lend {
        /// Lend this alias instead of the router's choice
        #[arg(long, conflicts_with = "inventory")]
        alias: Option<String>,
        /// List lendable aliases with expiry and usage; no credentials
        #[arg(long)]
        inventory: bool,
        /// Skip the owner-side lease; the borrower caches the token instead
        #[arg(long, conflicts_with = "inventory")]
        no_lease: bool,
    },
    LendRelease {
        lease_id: String,
    },
    /// Borrow access tokens from another machine for t3 and cs run
    Borrow {
        #[command(subcommand)]
        command: BorrowCommands,
    },
    /// Save an Anthropic API key from masked stdin
    AddKey {
        alias: String,
    },
    /// Save an account under an alias, restoring the previously active login by default
    #[command(
        after_help = "By default, restore the previously selected login and preserve current/previous.
--current also restores the selected login after capturing the already-live account.
Use --switch to activate the saved account. If no other selected account can be
restored, or --force replaces the active alias, the saved account stays active.
Interactive login masks input with *; press Enter after pasting."
    )]
    Add {
        /// Name to save the account as
        alias: String,
        /// Snapshot the live login, then restore the selected account unless --switch is set
        #[arg(long)]
        current: bool,
        /// Overwrite the alias if it already exists
        #[arg(short, long)]
        force: bool,
        /// Make the saved account active instead of restoring the previous login
        #[arg(long)]
        switch: bool,
    },
    /// Change shared login and move all managed conversations, or only selected ones
    #[command(after_help = "Plain:    cs switch DEST [--yes]
Targeted: cs switch DEST --only ALIAS (also --from ALIAS)
          cs switch DEST --session UUID [--interrupt]
Get UUIDs with cs sessions in another terminal; no restart needed.
Without --interrupt, restart when Claude reports idle with no background agents.
Idle sessions switch immediately; cs start is not needed for switching.
Use --interrupt for sessions waiting for a quota reset.
A restart resumes the same conversation.
Only updated cs run launchers support targeted switching. Check cs sessions
for pending moves or failures. Plain switch changes shared login and queues all
supported managed conversations not already on DEST; unsupported ones are reported.
Selectors leave shared login unchanged. Key destinations clear shared OAuth in plain
mode and use API-key authentication for managed restarts. Key-bound conversations
cannot change accounts again; start a new conversation for another account.")]
    Switch {
        /// Destination alias or, for targeted moves, email; plain switch also accepts - and next
        alias: String,
        /// Move live managed conversations from this account to the destination
        #[arg(
            long = "only",
            visible_alias = "from",
            conflicts_with = "session",
            group = "target"
        )]
        from: Option<String>,
        /// Move only this live conversation (UUID from cs sessions)
        #[arg(long, conflicts_with = "from", group = "target")]
        session: Option<String>,
        /// Interrupt selected conversations instead of waiting for Claude to become idle
        #[arg(long, requires = "target")]
        interrupt: bool,
        /// Switch even if Claude Code is running, without prompting
        #[arg(short, long, conflicts_with_all = ["from", "session"])]
        yes: bool,
    },
    /// Delete a saved alias (does not log out)
    Del {
        /// Alias to delete
        alias: String,
    },
    /// List saved aliases
    List,
    /// Show the live signed-in account
    Whoami,
    /// Update a saved alias with the live credentials (after a `/login` outside cs)
    Refresh,
    /// Show subscription quotas; --live fetches now
    Usage {
        /// Poll the API right now instead of reading the router's last observation
        #[arg(long)]
        live: bool,
        /// Print a JSON array instead of the human listing
        #[arg(long)]
        json: bool,
    },
    /// Poll/report account usage and serve existing proxy sessions
    Start,
    /// Launch Claude with an automatically selected native account
    Run {
        /// Pin to an alias or unique email; fail if unavailable, never fall back
        #[arg(long)]
        account: Option<String>,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<std::ffi::OsString>,
    },
    #[command(hide = true)]
    NativeEvent,
    #[command(hide = true)]
    NativeMaintain {
        alias: String,
        email: String,
    },
    /// Show live conversation UUIDs, accounts, and pending switches or failures
    Sessions,
    /// Print the session router log
    Logs {
        /// Keep printing as new lines arrive
        #[arg(short, long)]
        follow: bool,
    },
    /// Manage the background service
    Daemon {
        #[command(subcommand)]
        command: DaemonCommands,
    },
    /// Save the currently-open Claude sessions so they can be reopened after a
    /// reboot (subcommands manage saved snapshots)
    Snapshot {
        #[command(subcommand)]
        command: Option<SnapshotCommands>,
    },
}

#[derive(Subcommand)]
enum BorrowCommands {
    /// Fetch access tokens for every owner account that is missing or near expiry
    Refresh {
        /// Owner host (defaults to CS_BORROW)
        #[arg(long)]
        from: Option<String>,
        /// Jump host to reach the owner through (defaults to CS_BORROW_JUMP)
        #[arg(long)]
        via: Option<String>,
    },
}

#[derive(Subcommand)]
enum SnapshotCommands {
    /// List snapshots, or the sessions inside one
    List {
        /// Snapshot id to show in detail
        id: Option<String>,
    },
    /// Recreate a snapshot's sessions in tmux (newest snapshot by default)
    Restore {
        /// Snapshot id (defaults to the newest)
        id: Option<String>,
    },
    /// Delete a snapshot
    Del {
        /// Snapshot id
        id: String,
    },
}

#[derive(Subcommand)]
enum DaemonCommands {
    /// Write a systemd user unit (Linux) / launchd agent (macOS) that runs `cs start` at login
    Install,
}

fn main() -> Result<()> {
    let mut argv: Vec<_> = std::env::args_os().collect();
    if std::path::Path::new(&argv[0])
        .file_name()
        .is_some_and(|name| name == "cs-t3-claude")
    {
        argv.insert(1, "t3-claude".into());
    }
    let cli = Cli::try_parse_from(argv).unwrap_or_else(|error| {
        if std::env::args_os()
            .skip(1)
            .any(|arg| arg.to_string_lossy().contains("sk-ant-"))
        {
            eprintln!(
                "error: enter API keys only at the masked add-key prompt, never as arguments"
            );
            std::process::exit(2);
        }
        error.exit()
    });
    if cli.llm {
        print!("{}", include_str!("llm.md"));
        return Ok(());
    }
    if cli.t3 {
        t3_guide::print();
        return Ok(());
    }
    let Some(command) = cli.command else {
        unreachable!("clap requires a command, --llm, or --t3");
    };
    match command {
        Commands::T3Claude { args } => borrow::dispatch(args, None, false, false),
        Commands::Pick { borrow } => borrow::dispatch(
            borrow
                .map(|h| vec!["--borrow".into(), h.into()])
                .unwrap_or_default(),
            None,
            true,
            false,
        ),
        Commands::Lend {
            alias,
            inventory,
            no_lease,
        } => borrow::lend(alias.as_deref(), inventory, no_lease),
        Commands::Borrow {
            command: BorrowCommands::Refresh { from, via },
        } => borrow_cache::refresh_command(from.as_deref(), via.as_deref()),
        Commands::LendRelease { lease_id } => borrow::release(&lease_id),
        Commands::AddKey { alias } => commands::add_key(&alias),
        Commands::Add {
            alias,
            current,
            force,
            switch,
        } => commands::add(&alias, current, force, switch),
        Commands::Switch {
            alias,
            from,
            session,
            interrupt,
            yes,
        } => {
            if from.is_some() || session.is_some() {
                launch::switch_targeted(&alias, from.as_deref(), session.as_deref(), interrupt)
            } else {
                commands::switch(&alias, yes)
            }
        }
        Commands::Del { alias } => commands::del(&alias),
        Commands::List => commands::list(),
        Commands::Whoami => commands::whoami(),
        Commands::Refresh => commands::refresh(),
        Commands::Usage { live, json } => commands::usage(live, json),
        Commands::Start => proxy::run(),
        Commands::Run { account, args } => borrow::dispatch(args, account.as_deref(), false, true),
        Commands::Sessions => launch::sessions(),
        Commands::NativeEvent => launch::native_event(),
        Commands::NativeMaintain { alias, email } => native::maintain_account(&alias, &email),
        Commands::Logs { follow } => daemon::logs(follow),
        Commands::Daemon {
            command: DaemonCommands::Install,
        } => daemon::install(),
        Commands::Snapshot { command } => match command {
            None => snapshot::take(),
            Some(SnapshotCommands::List { id }) => snapshot::list(id.as_deref()),
            Some(SnapshotCommands::Restore { id }) => snapshot::restore(id.as_deref()),
            Some(SnapshotCommands::Del { id }) => snapshot::del(&id),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_guide_is_standalone_and_preserves_claude_flag_passthrough() {
        let cli = Cli::try_parse_from(["cs", "--llm"]).unwrap();
        assert!(cli.llm && cli.command.is_none());
        assert!(Cli::try_parse_from(["cs"]).is_err());
        assert!(Cli::try_parse_from(["cs", "--llm", "switch", "work"]).is_err());
        assert!(Cli::try_parse_from(["cs", "switch", "work", "--llm"]).is_err());
        let cli = Cli::try_parse_from(["cs", "run", "--", "--llm"]).unwrap();
        let Some(Commands::Run { args, .. }) = cli.command else {
            panic!("expected run");
        };
        assert_eq!(args, [std::ffi::OsString::from("--llm")]);
    }

    #[test]
    fn t3_guide_is_standalone_and_does_not_steal_passthrough() {
        let cli = Cli::try_parse_from(["cs", "--t3"]).unwrap();
        assert!(cli.t3 && cli.command.is_none());
        assert!(Cli::try_parse_from(["cs", "--t3", "list"]).is_err());
        let cli = Cli::try_parse_from(["cs", "run", "--", "--t3"]).unwrap();
        let Some(Commands::Run { args, .. }) = cli.command else {
            panic!("expected run");
        };
        assert!(!cli.t3);
        assert_eq!(args, [std::ffi::OsString::from("--t3")]);
    }

    #[test]
    fn targeted_switch_selectors_do_not_change_plain_switch_parsing() {
        let cli = Cli::try_parse_from(["cs", "switch", "b", "--from", "a"]).unwrap();
        let Some(Commands::Switch {
            alias,
            from,
            session,
            interrupt,
            yes,
        }) = cli.command
        else {
            panic!("expected switch")
        };
        assert_eq!(alias, "b");
        assert_eq!(from.as_deref(), Some("a"));
        assert!(session.is_none() && !yes && !interrupt);
        assert!(Cli::try_parse_from(["cs", "switch", "b", "--interrupt"]).is_err());
        let cli = Cli::try_parse_from(["cs", "switch", "b", "--yes"]).unwrap();
        let Some(Commands::Switch {
            from, session, yes, ..
        }) = cli.command
        else {
            panic!("expected switch")
        };
        assert!(from.is_none() && session.is_none() && yes);
        assert!(
            Cli::try_parse_from(["cs", "switch", "b", "--from", "a", "--session", "root"]).is_err()
        );
    }

    #[test]
    fn only_and_from_select_the_same_alias_and_conflict_with_session() {
        for flag in ["--only", "--from"] {
            let cli = Cli::try_parse_from(["cs", "switch", "carraes", flag, "carlos2"]).unwrap();
            let Some(Commands::Switch { from, session, .. }) = cli.command else {
                panic!("expected switch")
            };
            assert_eq!(from.as_deref(), Some("carlos2"));
            assert!(session.is_none());
            assert!(Cli::try_parse_from([
                "cs",
                "switch",
                "carraes",
                flag,
                "carlos2",
                "--session",
                "root"
            ])
            .is_err());
        }
    }

    #[test]
    fn run_parses_account_before_claude_arguments() {
        let cli = Cli::try_parse_from([
            "cs",
            "run",
            "--account",
            "carlos@mondrio.io",
            "--",
            "claude",
            "-p",
            "say hi",
        ])
        .unwrap();
        let Some(Commands::Run { account, args }) = cli.command else {
            panic!("expected run")
        };
        assert_eq!(account.as_deref(), Some("carlos@mondrio.io"));
        assert_eq!(
            args,
            ["claude", "-p", "say hi"].map(std::ffi::OsString::from)
        );
        let cli = Cli::try_parse_from(["cs", "run", "--", "--chrome"]).unwrap();
        let Some(Commands::Run { account, args }) = cli.command else {
            panic!("expected run")
        };
        assert!(account.is_none());
        assert_eq!(args, [std::ffi::OsString::from("--chrome")]);
    }
}
