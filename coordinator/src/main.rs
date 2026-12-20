//! `crosscom-coordinator`: the service (`serve`) and the admin's commands, which work on the same
//! database file, so they need no other channel to the service (it picks them up at its next tick).

use std::net::IpAddr;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use crosscom_coordinator::api;
use crosscom_coordinator::github;
use crosscom_coordinator::now;
use crosscom_coordinator::proxy::Trusted;
use crosscom_coordinator::rollout;
use crosscom_coordinator::rollout::Role;
use crosscom_coordinator::store::Setting;
use crosscom_coordinator::store::Store;

const USAGE: &str = "usage: crosscom-coordinator [--db FILE] COMMAND
  serve [--listen ADDRESS] [--no-github] [--trusted-proxies LIST]
                                           run the service (default 127.0.0.1:8710; put HTTPS in front). LIST: the
                                           reverse proxies (addresses or networks, such as 127.0.0.1,::1) whose
                                           X-Forwarded-For names the caller; none by default
  status [--json]                          the rollout, and each server: up or down, role, region, release,
                                           players, relay ports in use, link protocol, how matchmaking sees it;
                                           --json is the same for scripts (all counters, zero flaps included)
  join-token [--new]                       make the join token (shown once), replacing any
  release VERSION                          roll a release out (the same as one GitHub shows; for when it's pinned or GitHub lags)
  pause | resume                           tell no server anything / go on (resume also lifts a halt)
  pin | unpin                              new releases don't (do) start a rollout on their own
  halt [WHY]                               stop where it is
  rollback                                 every server back to the release before, at once
  retry [ID]                               tell a server (or all) whose updater failed to move again (its updater still waits out its own hour)
  set-role ID none|mm|relay|game           what a server is for (only the admin says; a server's own word isn't taken)
  set-region ID CODE|none                  its region: lower-case letters, digits, hyphens (eu, asia-ne)
  pin-ip ID IP|none                        take its joins and heartbeats only from this address (127.0.0.1 for a server
                                           on this machine that calls without the proxy)
  set-ports ID FIRST-LAST|none             the relay ports it may hand out (21032-21047)
  enable ID | disable ID                   whether matchmaking may use it (off when it joins)
  reset-server ID                          forget a server's secret: it stops working, and the next join with the token takes the id (once)
  remove-server ID                         a server leaves";

/// How often the rollout is moved along.
const TICK: Duration = Duration::from_secs(30);

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut db = PathBuf::from("coordinator.db");
    if args.first().is_some_and(|a| a == "--db") {
        if args.len() < 2 {
            eprintln!("{USAGE}");
            return ExitCode::FAILURE;
        }
        db = args[1].clone().into();
        args.drain(..2);
    }
    let store = match Store::open(&db) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match run(store, &args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn run(store: Store, args: &[&str]) -> Result<(), String> {
    let t = now();
    match args {
        ["serve", rest @ ..] => {
            let mut listen = "127.0.0.1:8710".to_owned();
            let mut github = true;
            let mut trusted = Trusted::default();
            let mut it = rest.iter();
            while let Some(a) = it.next() {
                match *a {
                    "--listen" => listen = it.next().ok_or("--listen needs an address")?.to_string(),
                    "--no-github" => github = false,
                    "--trusted-proxies" => trusted = Trusted::parse(it.next().ok_or("--trusted-proxies needs a list of addresses")?)?,
                    _ => return Err(USAGE.into()),
                }
            }
            serve(store, &listen, github, trusted)
        }
        ["status"] => {
            print!("{}", status(&store, t)?);
            Ok(())
        }
        ["status", "--json"] => {
            print!("{}", status_json(&store, t)?);
            Ok(())
        }
        ["join-token", rest @ ..] if rest.is_empty() || rest == ["--new"] => {
            println!("{}", store.new_join_token()?);
            eprintln!("This is the join token: shown once, the old one no longer works. A server joins with it (`server_id` of 1-64 letters, digits and hyphens).");
            Ok(())
        }
        // Not recorded as a signed release: nobody checked it here. The server's updater will.
        ["release", version] => store.with_rollout(|r| rollout::set_target(r, version, t))?,
        ["pause"] => store.with_rollout(|r| r.paused = true),
        ["resume"] => store.with_rollout(|r| rollout::resume(r, t)),
        ["pin"] => store.with_rollout(|r| r.pinned = true),
        ["unpin"] => store.with_rollout(|r| r.pinned = false),
        ["halt"] => store.with_rollout(|r| rollout::halt(r, "stopped by an admin")),
        ["halt", why] => store.with_rollout(|r| rollout::halt(r, why)),
        ["rollback"] => store.with_rollout(|r| rollout::roll_back(r, t))?,
        ["retry"] | ["retry", _] => {
            let n = store.retry(args.get(1).copied())?;
            println!("{n} server(s) had a failed update set aside.");
            Ok(())
        }
        ["set-role", id, role] => {
            let role = Role::parse(role).ok_or("a role is none, mm, relay or game")?;
            set(&store, id, &Setting::Role(role))
        }
        ["set-region", id, region] => set(&store, id, &Setting::Region(none_or(region).map(str::to_owned))),
        ["pin-ip", id, ip] => {
            let ip = none_or(ip).map(|ip| ip.parse::<IpAddr>().map_err(|_| format!("{ip:?} isn't an IP address"))).transpose()?;
            set(&store, id, &Setting::PinnedIp(ip))
        }
        ["set-ports", id, ports] => set(&store, id, &Setting::Ports(none_or(ports).map(str::to_owned))),
        ["enable", id] => set(&store, id, &Setting::Enabled(true)),
        ["disable", id] => set(&store, id, &Setting::Enabled(false)),
        ["reset-server", id] => {
            if store.reset_server(id)? {
                eprintln!("{id}'s secret no longer works. It joins again with the join token (coordinator_token in its settings), once.");
                Ok(())
            } else {
                Err(format!("no server {id}"))
            }
        }
        ["remove-server", id] => {
            if store.remove_server(id)? {
                Ok(())
            } else {
                Err(format!("no server {id}"))
            }
        }
        _ => Err(USAGE.into()),
    }
    .map(|()| {
        if !matches!(args, ["serve", ..] | ["status"] | ["status", "--json"] | ["join-token", ..]) {
            println!("Done. The service picks it up at its next tick.");
        }
    })
}

/// `none` takes a setting off.
fn none_or(value: &str) -> Option<&str> {
    (value != "none").then_some(value)
}

fn set(store: &Store, id: &str, setting: &Setting) -> Result<(), String> {
    if store.set(id, setting)? {
        Ok(())
    } else {
        Err(format!("no server {id}"))
    }
}

/// The rollout and the members, for the admin.
fn status(store: &Store, now: i64) -> Result<String, String> {
    Ok(crosscom_coordinator::status::render(&store.rollout()?, &store.members()?, &store.releases()?, now))
}

/// The same status as JSON for scripts.
fn status_json(store: &Store, now: i64) -> Result<String, String> {
    Ok(crosscom_coordinator::status::render_json(&store.rollout()?, &store.members()?, &store.releases()?, now))
}

fn serve(store: Store, listen: &str, github: bool, trusted: Trusted) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().map_err(|e| e.to_string())?;
    runtime.block_on(async move {
        let behind = if trusted.is_empty() {
            String::new()
        } else {
            format!(", believing X-Forwarded-For from {trusted}")
        };
        let app = api::App::new(store, trusted);
        let listener = tokio::net::TcpListener::bind(listen).await.map_err(|e| format!("couldn't listen on {listen}: {e}"))?;
        eprintln!("Cross-Com coordinator listening on {listen}{behind}");
        let ticker = app.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(TICK);
            loop {
                every.tick().await;
                let t = now();
                // The members are read first: the rollout's own transaction holds the file.
                match ticker.store.members() {
                    Ok(members) => {
                        if let Err(e) = ticker.store.with_rollout(|r| rollout::tick(r, &members, t)) {
                            eprintln!("couldn't move the rollout along: {e}");
                        }
                    }
                    Err(e) => eprintln!("couldn't read the servers: {e}"),
                }
            }
        });
        if github {
            let watcher = app.clone();
            tokio::spawn(async move {
                let mut every = tokio::time::interval(github::CHECK_EVERY);
                loop {
                    every.tick().await;
                    let app = watcher.clone();
                    // The release lookup is blocking (ureq).
                    let found = tokio::task::spawn_blocking(move || github::look_now(&app.store, now())).await;
                    match found {
                        Ok(Ok(github::Found::Started(v))) => eprintln!("Release {v} is out and signed: rolling it out"),
                        Ok(Ok(github::Found::Nothing(_))) => {}
                        Ok(Err(e)) => eprintln!("Looking for a release: {e}"),
                        Err(e) => eprintln!("Looking for a release stopped: {e}"),
                    }
                }
            });
        }
        axum::serve(listener, api::router(app).into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(async {
                let _ = tokio::signal::ctrl_c().await;
            })
            .await
            .map_err(|e| e.to_string())
    })
}
