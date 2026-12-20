//! The Cross-Com server for Ghost Recon: Future Soldier.
//!
//! Three services, each on its own thread:
//! - the online config, over HTTP, which tells the game where to sign in (and the launcher's
//!   API, and players' logs);
//! - the auth server, where the game signs in and gets a ticket for the secure server;
//! - the secure server, where the game's online services are.
//!
//! With `role = "relay"`, only a relay node instead (`relay_node.rs`).
//!
//! ```text
//! crosscom-server [--config crosscom-server.toml]
//! crosscom-server [--config crosscom-server.toml] add-account NAME [PASSWORD | -]
//! crosscom-server [--config crosscom-server.toml] logs [list | show REPORT | stats [--days N] [--top N] [--all]]
//! crosscom-server [--config crosscom-server.toml] connections [DAYS]
//! crosscom-server [--config crosscom-server.toml] imports [list | undo NAME]
//! ```

mod accounts;
mod announce;
mod api;
mod check_host;
mod clans;
mod clients;
mod config;
mod connections;
mod dares;
mod federation;
mod fixed;
mod friends;
mod game_session;
mod geo;
mod here;
mod imports;
mod invitations;
mod leaderboard;
mod link;
mod logs;
mod maps;
mod menu;
mod nat;
mod news;
mod notify;
mod online;
mod online_config;
mod packs;
mod privileges;
mod proxy;
mod rate_limit;
mod reach;
mod relay;
mod relay_link;
mod relay_node;
mod secure;
mod self_update;
mod sessions;
mod signup;
mod social;
mod stats;
mod ticket;
mod tls;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use quazal::prudp::packet::QPacket;
use quazal::prudp::packet::StreamHandlerRegistry;
use quazal::prudp::packet::StreamType;
use quazal::prudp::packet::VPort;
use quazal::prudp::Server;
use quazal::rmc::RVSecHandler;
use quazal::secretbox;
use quazal::Context;
use slog::error;
use slog::info;
use slog::warn;
use slog::Logger;
use sloggers::terminal::Destination;
use sloggers::terminal::TerminalLoggerBuilder;
use sloggers::types::Severity;
use sloggers::Build;

use crate::accounts::Accounts;
use crate::config::Config;

enum Command {
    Serve,
    AddAccount {
        name: String,
        /// None: read from stdin, so it's in neither the process list nor the shell's history.
        password: Option<String>,
    },
    /// The players' logs kept: all of them, newest first.
    ListLogs,
    /// One report's log.
    ShowLog(String),
    /// Crash signatures in the players' logs over the last so many UTC days (`logs stats`).
    LogStats {
        days: u32,
        options: logs::StatsOptions,
    },
    /// The connection records of the last so many days, summed up (`connections`).
    Connections(u64),
    /// The progress players have brought over from other servers (`imports`).
    ListImports,
    /// Puts an account's statistics back as they were before its import (`imports undo NAME`).
    UndoImport(String),
    /// Asks the root updater for a release, or says how the last update went (`update`).
    Update {
        version: Option<String>,
        rollback: bool,
    },
}

const USAGE: &str = "usage: crosscom-server [--config FILE] [add-account NAME [PASSWORD | -] | logs [list | show REPORT | stats [--days N] [--top N] [--all]] | connections [DAYS] | imports [list | undo NAME] | update [VERSION [--rollback]]]";

/// How many days `logs stats` covers without `--days`.
const DEFAULT_STATS_DAYS: u32 = 30;

/// The number of days a `logs stats` window covers: 1 or more.
fn stats_days(days: &str) -> Result<u32, String> {
    match days.parse::<u32>() {
        Ok(days) if days > 0 => Ok(days),
        _ => Err(format!("{days} isn't a number of days (1 or more)")),
    }
}

/// Parses the flags after `logs stats`: `[--days N] [--top N] [--all]`, also taking a
/// positional number of days first for older scripts.
fn parse_logs_stats(args: &[String]) -> Result<Command, String> {
    let mut days = DEFAULT_STATS_DAYS;
    let mut options = logs::StatsOptions::default();
    let mut have_top = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--all" => {
                options.all = true;
                i += 1;
            }
            "--days" => {
                let Some(value) = args.get(i + 1) else {
                    return Err("--days needs a number of days (1 or more)".into());
                };
                days = stats_days(value)?;
                i += 2;
            }
            "--top" => {
                let Some(value) = args.get(i + 1) else {
                    return Err("--top needs a number of signatures (0 for all)".into());
                };
                options.top = value.parse::<usize>().map_err(|_| format!("{value} isn't a number of signatures (0 or more)"))?;
                have_top = true;
                i += 2;
            }
            value if i == 0 && !value.starts_with("--") => {
                days = stats_days(value)?;
                i += 1;
            }
            other => return Err(format!("unknown logs stats option: {other}")),
        }
    }
    if options.all && !have_top {
        options.top = 0;
    }
    Ok(Command::LogStats { days, options })
}

fn parse_args() -> Result<(PathBuf, Command), String> {
    parse(std::env::args().skip(1))
}

/// Reads the command line (without the program's name).
fn parse(mut args: impl Iterator<Item = String>) -> Result<(PathBuf, Command), String> {
    let mut config = PathBuf::from("crosscom-server.toml");
    let mut rest = Vec::new();
    while let Some(arg) = args.next() {
        if arg == "--config" {
            config = args.next().ok_or("--config needs a file")?.into();
        } else {
            rest.push(arg);
        }
    }
    let command = match rest.as_slice() {
        [] => Command::Serve,
        [cmd, name] if cmd == "add-account" => Command::AddAccount {
            name: name.clone(),
            password: None,
        },
        [cmd, name, password] if cmd == "add-account" => Command::AddAccount {
            name: name.clone(),
            password: (password != "-").then(|| password.clone()),
        },
        [cmd] if cmd == "logs" => Command::ListLogs,
        [cmd, sub] if cmd == "logs" && sub == "list" => Command::ListLogs,
        [cmd, sub, id] if cmd == "logs" && sub == "show" => Command::ShowLog(id.clone()),
        [cmd, sub, rest @ ..] if cmd == "logs" && sub == "stats" => parse_logs_stats(rest)?,
        [cmd] if cmd == "connections" => Command::Connections(30),
        [cmd, days] if cmd == "connections" => Command::Connections(days.parse().map_err(|_| format!("{days} isn't a number of days"))?),
        [cmd] if cmd == "imports" => Command::ListImports,
        [cmd, sub] if cmd == "imports" && sub == "list" => Command::ListImports,
        [cmd, sub, name] if cmd == "imports" && sub == "undo" => Command::UndoImport(name.clone()),
        [cmd] if cmd == "update" => Command::Update { version: None, rollback: false },
        [cmd, version] if cmd == "update" => Command::Update {
            version: Some(version.clone()),
            rollback: false,
        },
        [cmd, version, flag] if cmd == "update" && flag == "--rollback" => Command::Update {
            version: Some(version.clone()),
            rollback: true,
        },
        _ => return Err(USAGE.into()),
    };
    Ok((config, command))
}

fn logger(level: &str) -> Logger {
    let severity = level.parse().unwrap_or(Severity::Info);
    TerminalLoggerBuilder::new()
        .level(severity)
        .destination(Destination::Stderr)
        .build()
        .expect("a terminal logger")
}

fn main() -> ExitCode {
    compat81::keep();
    // Before the settings are read: the updater's installer asks which release this is.
    if std::env::args().nth(1).is_some_and(|a| a == "--version") {
        println!("crosscom-server {}", clients::RELEASE);
        return ExitCode::SUCCESS;
    }
    let (config_path, command) = match parse_args() {
        Ok(args) => args,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let config = match Config::load(&config_path).and_then(|c| c.with_env(|name| std::env::var(name).ok())) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    if cfg!(windows) && config.auto_update && matches!(command, Command::Serve) && self_update::update_on_start(&logger(&config.log_level)) {
        return ExitCode::SUCCESS;
    }
    // The server an update started leaves the old program (`.old`) alone: the old one is still
    // running, watching whether this one stays up, and is deleted at the next ordinary start.
    if cfg!(windows) && std::env::var_os(self_update::JUST_UPDATED).is_none() {
        std::thread::spawn(crosscom_release::clean_up);
    }
    match &command {
        Command::ListLogs => {
            print!("{}", logs::listing(&logs::list(&config.logs_dir)));
            return ExitCode::SUCCESS;
        }
        Command::LogStats { days, options } => {
            let reports = logs::list(&config.logs_dir);
            print!("{}", logs::stats(&reports, &config.logs_dir, *days, &logs::today(), *options));
            return ExitCode::SUCCESS;
        }
        Command::ShowLog(id) => {
            let Some(path) = logs::find(&config.logs_dir, id) else {
                eprintln!("no report {id} in {}", config.logs_dir.display());
                return ExitCode::FAILURE;
            };
            if let Some(report) = logs::report(&config.logs_dir, id) {
                print!("{}", logs::detail(&report));
                println!();
            }
            return match std::fs::read(&path) {
                Ok(log) => {
                    use std::io::Write;
                    let _ = std::io::stdout().write_all(&log);
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("couldn't read {}: {e}", path.display());
                    ExitCode::FAILURE
                }
            };
        }
        Command::Update { version, rollback } => {
            let (said, worked) = self_update::command(config.auto_update, &config.update_dir, &config.update_status, version.as_deref(), *rollback);
            print!("{said}");
            return if worked { ExitCode::SUCCESS } else { ExitCode::FAILURE };
        }
        Command::Serve | Command::AddAccount { .. } | Command::Connections(_) | Command::ListImports | Command::UndoImport(_) => {}
    }
    // A relay node opens no database at all.
    if config.role == config::Role::Relay {
        if matches!(command, Command::Serve) {
            return relay_node::serve(&config);
        }
        eprintln!("this server is a relay node (role = \"relay\"): it keeps no accounts or records");
        return ExitCode::FAILURE;
    }
    let accounts = match Accounts::open(&config.database) {
        Ok(accounts) => Arc::new(accounts),
        Err(e) => {
            eprintln!("couldn't open {}: {e}", config.database.display());
            return ExitCode::FAILURE;
        }
    };

    match command {
        Command::AddAccount { name, password } => {
            let password = match password.map_or_else(|| read_password(&name), Ok) {
                Ok(password) => password,
                Err(e) => {
                    eprintln!("{e}");
                    return ExitCode::FAILURE;
                }
            };
            add_account(&accounts, &name, &password)
        }
        Command::Serve => serve(&config, accounts),
        Command::Connections(days) => {
            let records = connections::Connections::open(&config.database).and_then(|c| {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                c.since(now.saturating_sub(days * 24 * 3600))
            });
            match records {
                Ok(records) => {
                    let name = |pid: u32| accounts.name(pid).ok().flatten().unwrap_or_else(|| format!("{pid:#x}"));
                    print!("{}", connections::summary(&records, days, name));
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("couldn't read the connection records in {}: {e}", config.database.display());
                    ExitCode::FAILURE
                }
            }
        }
        Command::ListImports | Command::UndoImport(_) => imports(&config, &accounts, &command),
        Command::ListLogs | Command::LogStats { .. } | Command::ShowLog(_) | Command::Update { .. } => ExitCode::SUCCESS,
    }
}

/// `imports` and `imports undo NAME`.
fn imports(config: &Config, accounts: &Accounts, command: &Command) -> ExitCode {
    let stats = match stats::Store::open(&config.database) {
        Ok(stats) => stats,
        Err(e) => {
            eprintln!("couldn't open {}: {e}", config.database.display());
            return ExitCode::FAILURE;
        }
    };
    let name = |pid: u32| accounts.name(pid).ok().flatten().unwrap_or_else(|| format!("{pid:#x}"));
    match command {
        Command::UndoImport(who) => {
            let Ok(Some(pid)) = accounts.pid(who) else {
                eprintln!("no account {who}");
                return ExitCode::FAILURE;
            };
            match stats.undo_import(pid) {
                Ok(true) => {
                    println!("{}'s statistics are back as they were before their import; they may import again", name(pid));
                    ExitCode::SUCCESS
                }
                Ok(false) => {
                    eprintln!("{} hasn't brought progress over", name(pid));
                    ExitCode::FAILURE
                }
                Err(e) => {
                    eprintln!("couldn't undo it: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        _ => match stats.imports() {
            Ok(imports) => {
                if imports.is_empty() {
                    println!("No one has brought progress over.");
                }
                for i in imports {
                    let played = if i.played { "played here since" } else { "not played here yet (off the leaderboard)" };
                    println!("{}  {}  {} rows, {played}", i.time, name(i.pid), i.rows);
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("couldn't read the imports: {e}");
                ExitCode::FAILURE
            }
        },
    }
}

fn add_account(accounts: &Accounts, name: &str, password: &str) -> ExitCode {
    match accounts.add(name, password) {
        Ok(pid) => {
            println!("Created {name} (PID {pid:#x})");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("couldn't create {name}: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `add-account NAME` (or `NAME -`): the password from stdin, asked for when it's a terminal.
/// It's echoed there as typed; piped in (`... add-account Kozak < file`), it stays out of sight.
fn read_password(name: &str) -> Result<String, String> {
    use std::io::IsTerminal;
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        eprint!("Password for {name}: ");
    }
    password_from(stdin.lock())
}

/// The first line of `input`, without its line ending; refused when empty.
fn password_from(mut input: impl std::io::BufRead) -> Result<String, String> {
    let mut line = String::new();
    input.read_line(&mut line).map_err(|e| format!("couldn't read the password: {e}"))?;
    let password = line.strip_suffix('\n').unwrap_or(&line);
    let password = password.strip_suffix('\r').unwrap_or(password);
    if password.is_empty() {
        return Err("no password given (on stdin, one line)".into());
    }
    Ok(password.to_owned())
}

fn serve(config: &Config, accounts: Arc<Accounts>) -> ExitCode {
    let logger = logger(&config.log_level);
    let public_ip = match config.public_ip() {
        Ok(ip) => ip,
        Err(e) => {
            error!(logger, "{e}");
            return ExitCode::FAILURE;
        }
    };
    info!(logger, "Cross-Com server {}; players connect to {public_ip}", env!("CROSSCOM_RELEASE"));
    here::set_public(public_ip);
    here::set_as_reached(config.answer_as_reached);

    // Both servers share the key that seals tickets: the auth server issues them, the secure
    // server opens them.
    let ticket_key = secretbox::gen_key();
    let context = |port: u16| Context {
        listen: SocketAddr::new(config.listen_ip, port),
        secure_server_addr: Some(SocketAddr::new(public_ip, config.secure_port)),
        ticket_key: ticket_key.clone(),
        ..Context::ghost_recon_future_soldier()
    };
    let auth = context(config.auth_port);
    let secure = context(config.secure_port);
    let http_listen = SocketAddr::new(config.listen_ip, config.http_port);
    // Failed sign-ins count together, from the game and from the launcher.
    // The addresses each account signed in from are kept in the database (see `rate_limit`).
    let failed_sign_ins = Arc::new(rate_limit::FailedSignIns::open(&config.database).unwrap_or_else(|e| {
        error!(
            logger,
            "couldn't keep sign-in addresses in {}: {e}; they're forgotten on restart",
            config.database.display()
        );
        rate_limit::FailedSignIns::default()
    }));
    let online = Arc::new(online::Online::default());
    let stats = match stats::Store::open(&config.database) {
        Ok(store) => Arc::new(store),
        Err(e) => {
            error!(logger, "couldn't open the statistics in {}: {e}", config.database.display());
            return ExitCode::FAILURE;
        }
    };
    // The game sessions (secure server); the auth server takes out a restarted host's lobbies.
    let sessions = Arc::new(sessions::Sessions::default());
    // Checked as the settings were read.
    relay::configure(config.relay);
    game_session::configure(&config.session);
    relay::start(
        &logger,
        config.listen_ip,
        &config.relay_ports().unwrap_or_default(),
        public_ip,
        Arc::clone(&sessions),
        config.relay_all,
    );
    // Relay nodes, when this server is their matchmaking server (`[relay_nodes]`; checked as the
    // settings were read). Without the link, the server's own relay carries everyone.
    let node_link = match (relay_link::settings(config), relay::plan::get()) {
        (Ok(Some(settings)), Some(plan)) => match relay_link::start(&logger, plan, settings) {
            Ok(running) => Some(Arc::clone(&running.core)),
            Err(e) => {
                error!(logger, "{e}: no relay node is used");
                None
            }
        },
        _ => None,
    };
    if let Err(e) = announce::start(&logger, Arc::clone(&sessions)) {
        error!(logger, "couldn't start checking players' announced addresses: {e}");
    }
    match connections::Connections::open(&config.database) {
        Ok(records) => connections::start(&logger, records, Arc::clone(&sessions)),
        Err(e) => error!(logger, "couldn't open the connection records in {}: {e}; joins aren't recorded", config.database.display()),
    }
    // HTTPS of its own, when it has no proxy for it: requests go on to the HTTP side here.
    let front = match config.https_port {
        None => None,
        Some(port) => {
            let (cert, key) = config.tls_files();
            let to_http = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, config.http_port));
            match tls::certificate(&cert, &key).and_then(|identity| tls::Front::new(to_http, identity)) {
                Ok(front) => {
                    if port == config.http_port {
                        info!(logger, "HTTPS on the HTTP port {port} too, certificate {}", front.fingerprint);
                    }
                    Some(Arc::new(front))
                }
                Err(e) => {
                    error!(logger, "{e}");
                    return ExitCode::FAILURE;
                }
            }
        }
    };
    let http = online_config::Http {
        check_host: check_host::CheckHost::default(),
        tls: front.clone().filter(|_| config.https_port == Some(config.http_port)),
        content: online_config::Content {
            public_ip,
            auth_port: config.auth_port,
        },
        reach: reach::Reach::new(Arc::clone(&sessions), Arc::clone(&accounts)),
        signup: config.signup.then(|| signup::SignUp::new(Arc::clone(&accounts), config.signup_code.clone())),
        api: api::Api::new(Arc::clone(&accounts), Arc::clone(&failed_sign_ins), config.news.clone(), Arc::clone(&online))
            .with_stats(Arc::clone(&stats))
            .with_sessions(Arc::clone(&sessions))
            .with_udp_ports(vec![config.auth_port, config.secure_port])
            .with_reason_trace(config.reason_trace)
            .with_updates(config.auto_update.then(|| config.update_status.clone())),
        // Checked as the settings were read.
        proxies: config.trusted_proxies().unwrap_or_default(),
        logs: logs::Logs::new(config.logs(), Arc::clone(&accounts), Arc::clone(&online)),
    };
    if config.accept_logs {
        info!(logger, "Players' logs kept in {}", config.logs_dir.display());
    }
    if !config.trusted_proxies.is_empty() {
        info!(logger, "HTTP behind a proxy at {}", config.trusted_proxies.join(", "));
    }
    // Checked as the settings were read.
    clients::set_minimum(config.min_client().unwrap_or_default());
    match clients::minimum() {
        Some(minimum) => info!(logger, "Launchers and game clients older than Cross-Com {minimum} are refused (min_client_version)"),
        None => info!(logger, "Launchers and game clients of any version may sign in (min_client_version = \"off\")"),
    }
    if config.signup && config.signup_code.is_none() {
        info!(logger, "Sign-up is open to anyone who can reach this server (no signup_code)");
    }
    let friends = match friends::Friends::open(&config.database) {
        Ok(store) => Arc::new(store),
        Err(e) => {
            error!(logger, "couldn't open the friends in {}: {e}", config.database.display());
            return ExitCode::FAILURE;
        }
    };
    let clans = match clans::Store::open(&config.database) {
        Ok(store) => Arc::new(store),
        Err(e) => {
            error!(logger, "couldn't open the squads in {}: {e}", config.database.display());
            return ExitCode::FAILURE;
        }
    };
    let dares = match dares::Store::open(&config.database) {
        Ok(store) => Arc::new(store),
        Err(e) => {
            error!(logger, "couldn't open the challenges in {}: {e}", config.database.display());
            return ExitCode::FAILURE;
        }
    };
    // Choosing relay nodes: a player's friends and squadmates are kept on one node with it, and
    // players forced onto a node for tests are known by their account names.
    if let Some(plan) = relay::plan::get() {
        let (friends, clans) = (Arc::clone(&friends), Arc::clone(&clans));
        plan.set_related(move |pid| {
            let mut related = friends.list(pid, friends::FRIEND, false).unwrap_or_default();
            if let Some(clan) = clans.clan_of(pid).ok().filter(|&c| c != 0) {
                related.extend(clans.members(clan).unwrap_or_default().into_iter().map(|m| m.pid));
            }
            related
        });
        let accounts = Arc::clone(&accounts);
        plan.set_names(move |pid| accounts.name(pid).ok().flatten());
    }
    let news = config.news.clone();
    // The DLC packs players say they have (at sign-in, on the auth server) and their lobbies use
    // (on the secure server): searches go by them.
    let packs = Arc::new(packs::Packs::default());

    // HTTPS on a port of its own (on the HTTP port, the HTTP side hands it what's TLS).
    if let Some((port, front)) = config.https_port.zip(front.clone()).filter(|(port, _)| *port != config.http_port) {
        let listen = SocketAddr::new(config.listen_ip, port);
        spawn("https", logger.clone(), move |logger| tls::serve(&logger, listen, front).map_err(std::io::Error::other));
    }
    // A member of a network: reports to its coordinator, which says when to update (Linux).
    match federation::settings(config) {
        Ok(Some(_)) if cfg!(windows) => warn!(
            logger,
            "A Windows server isn't a member of a network (it updates itself as it starts): coordinator is ignored"
        ),
        Ok(Some(settings)) => {
            let (online, logger) = (Arc::clone(&online), logger.clone());
            // With relay nodes, it's their matchmaking server, and says how it sees them.
            let load = move || federation::Load {
                role: node_link.is_some().then_some("mm"),
                players: u32::try_from(online.count()).unwrap_or(u32::MAX),
                relay_ports_in_use: 0,
                protocol: node_link.is_some().then_some(link::PROTOCOL),
                relay_nodes: node_link.as_ref().map(|core| core.health(std::time::Instant::now())).unwrap_or_default(),
            };
            std::thread::spawn(move || federation::run(&logger, settings, load));
        }
        Ok(None) => {}
        Err(e) => error!(logger, "{e}"),
    }
    let threads = [
        spawn("online config", logger.clone(), move |logger| online_config::serve(&logger, http_listen, http)),
        spawn("auth", logger.clone(), {
            let accounts = Arc::clone(&accounts);
            let packs = Arc::clone(&packs);
            let sessions = Arc::clone(&sessions);
            move |logger| {
                run_server(&logger, &auth, None, |handler| {
                    handler.register_protocol(ticket::new_protocol(accounts, failed_sign_ins, packs, sessions));
                })
            }
        }),
        spawn("secure", logger.clone(), move |logger| {
            let online_for_clans = Arc::clone(&online);
            // The squads' rooms: kept by the squads, read by NAT traversal.
            let rooms = Arc::new(clans::Rooms::default());
            run_server(&logger, &secure, Some(online), |handler| {
                handler.register_protocol(secure::new_protocol(Arc::clone(&sessions)));
                handler.register_protocol(nat::new_protocol(Arc::clone(&sessions), Arc::clone(&clans), Arc::clone(&rooms)));
                handler.register_protocol(game_session::new_protocol(
                    Arc::clone(&sessions),
                    Arc::clone(&accounts),
                    Arc::clone(&friends),
                    Arc::clone(&packs),
                ));
                handler.register_protocol(Box::new(maps::MapList::new(Arc::clone(&packs))));
                handler.register_protocol(privileges::new_protocol(Arc::clone(&packs)));
                let social = social::protocols(Arc::clone(&friends), Arc::clone(&accounts));
                for protocol in menu::protocols().into_iter().chain(fixed::protocols()).chain(social) {
                    handler.register_protocol(protocol);
                }
                handler.register_protocol(Box::new(stats::PlayerStatistics::new(Arc::clone(&stats))));
                handler.register_protocol(Box::new(dares::GameEvents::new(Arc::clone(&dares), Arc::clone(&friends))));
                handler.register_protocol(Box::new(dares::OverlordDare::new(Arc::clone(&dares))));
                handler.register_protocol(Box::new(news::OverlordNews::new(news.clone())));
                handler.register_protocol(Box::new(clans::Clans::new(Arc::clone(&clans), Arc::clone(&accounts), online_for_clans, Arc::clone(&rooms))));
            })
        }),
    ];
    for thread in threads {
        let _ = thread.join();
    }
    ExitCode::FAILURE
}

fn spawn<F>(name: &'static str, logger: Logger, f: F) -> std::thread::JoinHandle<()>
where
    F: FnOnce(Logger) -> std::io::Result<()> + Send + 'static,
{
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let logger = logger.new(slog::o!("service" => name));
            if let Err(e) = f(logger.clone()) {
                error!(logger, "stopped: {e}");
            }
        })
        .expect("starting a thread")
}

/// Runs a PRUDP server with the protocols `register` adds, keeping `online` up to date with who
/// is signed in to it.
fn run_server(logger: &Logger, ctx: &Context, online: Option<Arc<online::Online>>, register: impl FnOnce(&mut RVSecHandler<()>)) -> std::io::Result<()> {
    let mut handler = RVSecHandler::<()>::new(logger.clone());
    register(&mut handler);
    let mut registry = StreamHandlerRegistry::new(logger.clone());
    registry.register(
        VPort {
            stream_type: StreamType::RVSec,
            port: ctx.vport,
        },
        Box::new(handler),
    );
    // A player's last connection closing (or timing out) signs them out. When they sign in
    // from a new address, their old connections close first and the new sign-in counts after.
    // On the secure server, where the sessions are, its joins end too (`connections`).
    let gone = {
        let online = online.clone();
        let logger = logger.clone();
        move |ci: quazal::ClientInfo| {
            if let (Some(online), Some(pid)) = (&online, ci.user_id) {
                online.gone(pid);
                connections::gone(&logger, pid);
                relay::gone(pid);
            }
        }
    };
    let mut server = Server::new(logger.clone(), ctx, registry);
    server.expired_client_handler = Some(gone.clone());
    server.disconnect_handler = Some(gone);
    if let Some(online) = online {
        server.login_handler = Some(Box::new(move |pid, client: SocketAddr| online.signed_in(pid, client.ip())));
    }
    server.user_handler = Some(address_echo);
    // Clients' hello packets before the game's address echo (see `relay::hello_packet`).
    server.raw_handler = Some(relay::hello_packet);
    // Every game also signs in to the shared telemetry account (on a connection of its own): one
    // game's sign-in mustn't close everyone else's. Starting two together left both signed out.
    server.newest_sign_in_wins = |pid| pid != ticket::TRACKING_PID;
    // Its password is built into the game, so signing in as it proves nothing: its connections
    // stay within the limits on connections that haven't signed in (32 an address), or anyone
    // could hold as many as an address may have in all (256), and for as long as a player's.
    // A game holds one beside its own, so a household stays well within them.
    server.shared_account = |pid| pid == ticket::TRACKING_PID;
    server.bind(ctx.listen)?;
    server.serve();
    Ok(())
}

/// The address echo: the game asks (a PRUDP user packet, on virtual port 1) where the server
/// sees it, to tell other players, and keeps asking until it's answered. The answer is its own
/// payload followed by `udp:/address=IP;port=PORT` and a NUL. `quazal` limits how often and how
/// much it answers, since the source of a UDP packet can be forged.
fn address_echo(logger: &Logger, packet: QPacket, client: SocketAddr, socket: &std::net::UdpSocket) {
    if packet.source.port != 1 || packet.destination.port != 1 {
        slog::debug!(logger, "user packet for ports {} -> {} ignored", packet.source.port, packet.destination.port);
        return;
    }
    let mut reply = packet.payload;
    // Where players elsewhere see it (on the server's own network: at its public address), or
    // its relay URL's address when the relay carries its games (see `relay`).
    let seen = relay::echo(client).unwrap_or_else(|| here::echoed(client));
    reply.extend_from_slice(format!("udp:/address={};port={}\0", seen.ip(), seen.port()).as_bytes());
    if let Err(e) = socket.send_to(&reply, client) {
        slog::warn!(logger, "address echo to {client} failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(args: &[&str]) -> Result<Command, String> {
        parse(args.iter().map(|a| (*a).to_owned())).map(|(_, command)| command)
    }

    #[test]
    fn add_account_takes_the_password_from_stdin_when_its_left_out() {
        let password = |args: &[&str]| match parsed(args) {
            Ok(Command::AddAccount { password, .. }) => password,
            _ => panic!("not add-account: {args:?}"),
        };
        assert_eq!(password(&["add-account", "Kozak", "hunter2"]), Some("hunter2".into()), "as before");
        assert_eq!(password(&["add-account", "Kozak"]), None);
        assert_eq!(password(&["--config", "x.toml", "add-account", "Kozak", "-"]), None);
        assert!(parsed(&["add-account"]).is_err());
        assert!(parsed(&["add-account", "Kozak", "a", "b"]).is_err());

        assert_eq!(password_from(&b"hunter2\n"[..]), Ok("hunter2".into()));
        assert_eq!(password_from(&b"hunter2\r\nmore\n"[..]), Ok("hunter2".into()));
        assert_eq!(password_from(&b"with spaces "[..]), Ok("with spaces ".into()), "as typed");
        assert!(password_from(&b"\n"[..]).is_err());
        assert!(password_from(&b""[..]).is_err());
    }

    fn logs_stats(args: &[&str]) -> Option<(u32, logs::StatsOptions)> {
        match parsed(args) {
            Ok(Command::LogStats { days, options }) => Some((days, options)),
            _ => None,
        }
    }

    #[test]
    fn logs_stats_takes_a_positive_number_of_days() {
        let defaults = logs::StatsOptions::default();
        assert_eq!(logs_stats(&["logs", "stats"]), Some((30, defaults)));
        assert_eq!(logs_stats(&["logs", "stats", "--days", "7"]), Some((7, defaults)));
        assert_eq!(logs_stats(&["--config", "x.toml", "logs", "stats", "--days", "1"]), Some((1, defaults)));
        assert_eq!(logs_stats(&["logs", "stats", "14"]), Some((14, defaults)));
        assert_eq!(logs_stats(&["logs", "stats", "--all"]), Some((30, logs::StatsOptions { all: true, top: 0 })));
        assert_eq!(logs_stats(&["logs", "stats", "--top", "5"]), Some((30, logs::StatsOptions { all: false, top: 5 })));
        assert_eq!(logs_stats(&["logs", "stats", "--all", "--top", "5"]), Some((30, logs::StatsOptions { all: true, top: 5 })));
        assert_eq!(
            logs_stats(&["--config", "x.toml", "logs", "stats", "--days", "7", "--top", "50", "--all"]),
            Some((7, logs::StatsOptions { all: true, top: 50 }))
        );
        assert!(parsed(&["logs", "stats", "--days"]).is_err());
        assert!(parsed(&["logs", "stats", "--days", "0"]).is_err());
        assert!(parsed(&["logs", "stats", "--days", "x"]).is_err());
        assert!(parsed(&["logs", "stats", "--days", "-1"]).is_err());
        assert!(parsed(&["logs", "stats", "0"]).is_err());
        assert!(parsed(&["logs", "stats", "tomorrow"]).is_err());
        assert!(parsed(&["logs", "stats", "--top"]).is_err());
        assert!(parsed(&["logs", "stats", "--top", "x"]).is_err());
        assert!(parsed(&["logs", "stats", "--top", "-1"]).is_err());
        assert!(parsed(&["logs", "stats", "--bogus"]).is_err());
    }
}
