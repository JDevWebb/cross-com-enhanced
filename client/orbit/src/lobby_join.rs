//! Why the game left a lobby (`crosscom_client_common::lobby_join`).
//!
//! Once the game has loaded its AI library, the reason the library keeps for its menus' last
//! change of screen is watched: each new reason is logged with the screens it came between, so a
//! join that ends by the game's own choice says which rule ended it. Nothing in the game is
//! changed.
//!
//! The game unloads the library and loads it again (during its start, and for each menu and level
//! after), so it's looked for again whenever it's gone, and read only through
//! `ReadProcessMemory`, which fails (rather than crash the game) if the library goes away between
//! a check and a read.

use std::time::Duration;
use std::time::Instant;

use crosscom_client_common::lobby_join;
use crosscom_client_common::quick_match::MODULE;
use log::debug;
use log::info;
use log::warn;

use crate::memory::layout;
use crate::memory::read;
use crate::memory::read_u32;
#[cfg(target_arch = "x86")]
use crate::reason_trace::Attempt;
#[cfg(target_arch = "x86")]
use crate::reason_trace_guard::Standing;

/// How long to wait for the library the first time.
const WAIT: Duration = Duration::from_secs(180);
/// How often the menus' reason is looked at: a join that fails is over in a second.
const TICK: Duration = Duration::from_millis(50);

/// Where the library at `base` keeps the address of its menus.
fn menus(base: usize) -> Result<usize, String> {
    let (sections, image_size) = layout(base).ok_or("its headers can't be read")?;
    let mut last = String::from("no code section");
    for (start, size) in sections {
        let code = read(base + start, size).ok_or("its code can't be read")?;
        match lobby_join::menus(&code) {
            Ok(at) => {
                return Some(at as usize)
                    .filter(|&a| a >= base && a + 4 <= base + image_size)
                    .ok_or_else(|| "outside the library".into());
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Where the library's code that sets the reason starts, to trace its calls (offsets from the
/// library's base), if this is a build it's known on.
#[cfg(target_arch = "x86")]
fn trace_points(base: usize) -> Result<(usize, usize), String> {
    let (sections, _) = layout(base).ok_or("its headers can't be read")?;
    for (start, size) in sections {
        let code = read(base + start, size).ok_or("its code can't be read")?;
        if let Ok((setter, handler)) = lobby_join::trace_points(&code) {
            return Ok((start + setter, start + handler));
        }
    }
    Err("reason code not found".into())
}

/// The library's name, size and SHA-256 (first 16 hex digits), for a log to say which build of it
/// the reasons' offsets are in. Of its file, not of what's loaded: the loaded image changes with
/// where it's loaded (relocations), so its hash differs from one run to the next.
fn library_build(base: usize) -> Option<String> {
    use sha2::Digest;
    let file = std::fs::read(crate::memory::module_file(base)?).ok()?;
    let hash = sha2::Sha256::digest(&file);
    Some(format!(
        "{MODULE}: {} bytes on disk, SHA-256 of its file {}",
        file.len(),
        hash.iter().take(8).map(|b| format!("{b:02x}")).collect::<String>()
    ))
}

/// The calls of the library's reason code, traced while it's loaded.
///
/// `Err(())` when the library's image changed between finding the places and hooking them: the
/// caller looks at the library again. `Ok(None)` when this load is left untraced.
#[cfg(target_arch = "x86")]
fn trace(base: usize) -> Result<Option<crate::reason_trace::Trace>, ()> {
    match trace_points(base) {
        Ok((setter, handler)) => match crate::reason_trace::Trace::install(base, setter, handler) {
            Attempt::Hooks(hooks) => {
                info!(
                    "Tracing the game's reasons for leaving a lobby to the code that sets them (library +{setter:#x}, +{handler:#x}; {})",
                    library_build(base).unwrap_or_default()
                );
                Ok(Some(hooks))
            }
            Attempt::Changed => Err(()),
            Attempt::Failed => Ok(None),
        },
        Err(e) => {
            warn!("The game's reasons for leaving a lobby aren't traced to their code (a game build not known: {e})");
            Ok(None)
        }
    }
}

/// The menus' screen and the reason for their last change, if the menus are there.
fn state(menus: usize) -> Option<(u32, u32)> {
    let object = read_u32(menus).filter(|&at| at != 0)? as usize + lobby_join::STATE_OBJECT;
    Some((read_u32(object + lobby_join::SCREEN)?, read_u32(object + lobby_join::REASON)?))
}

/// The line for a new reason.
fn line(from: u32, to: u32, reason: u32) -> String {
    let meaning = lobby_join::reason(reason).map(|m| format!(": {m}")).unwrap_or_default();
    format!("The game's menus went from screen {from} to {to} for its reason {reason}{meaning}")
}

/// Waits for the AI library on a thread of its own, and again whenever it's loaded again; while
/// it's loaded, logs each new reason its menus change screen for.
pub(crate) fn install() {
    std::thread::spawn(move || {
        let started = Instant::now();
        let mut first = true;
        // The exe's peer-address and connection-close code, watched once the reason trace is on.
        #[cfg(target_arch = "x86")]
        let mut exe_traced = false;
        loop {
            let Some(base) = crate::memory::module(MODULE) else {
                if first && started.elapsed() > WAIT {
                    warn!("{MODULE} never loaded; the game's reasons for leaving a lobby aren't logged");
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
                continue;
            };
            let menus = match menus(base) {
                Ok(menus) => menus,
                Err(e) => {
                    if crate::memory::module(MODULE) != Some(base) {
                        continue; // unloaded while it was being read
                    }
                    warn!("The game's reasons for leaving a lobby aren't logged (a game build not known: {e})");
                    return;
                }
            };
            if first {
                debug!("Watching the game's reasons for leaving a lobby");
            }
            #[cfg(target_arch = "x86")]
            let first_load = first;
            first = false;
            // Each load starts its menus afresh.
            let mut last: Option<(u32, u32)> = None;
            #[cfg(target_arch = "x86")]
            let mut retry = false;
            #[cfg(target_arch = "x86")]
            let mut traced = match crate::CONFIG.get() {
                Some(config) if !config.traces_reasons() => {
                    if first_load {
                        info!(
                            "The game's reason code isn't traced ({})",
                            if config.reason_trace {
                                "the server turned it off"
                            } else {
                                "reason_trace = false in crosscom.toml"
                            }
                        );
                    }
                    None
                }
                _ => {
                    if !exe_traced {
                        exe_traced = true;
                        if let Some(delta) = crate::memory::exe_base_delta() {
                            if crate::reason_trace::install_exe(delta) {
                                info!("Tracing the game's peer-address list and connection-close code (exe)");
                            }
                        }
                    }
                    match trace(base) {
                        Ok(hooks) => hooks,
                        Err(()) => {
                            // The library changed while its code was being read: scan the
                            // image it has now.
                            retry = true;
                            None
                        }
                    }
                }
            };
            // Also left when the hooks are gone though the library is still there at the same base:
            // it was unloaded and loaded again between two looks, a fresh image with none.
            #[cfg(target_arch = "x86")]
            let mut reloaded = false;
            while crate::memory::module(MODULE) == Some(base) {
                #[cfg(target_arch = "x86")]
                if retry {
                    std::thread::sleep(TICK);
                    break;
                }
                #[cfg(target_arch = "x86")]
                if let Some(t) = traced.as_ref() {
                    match t.standing() {
                        Standing::Reloaded => {
                            reloaded = true;
                            break;
                        }
                        Standing::Hooked | Standing::Unknown => {}
                    }
                }
                if let Some(now) = state(menus) {
                    match last {
                        Some((screen, reason)) if reason != now.1 => {
                            #[cfg(target_arch = "x86")]
                            let said = traced.as_mut().map(|t| t.since(6)).unwrap_or_default();
                            #[cfg(not(target_arch = "x86"))]
                            let said = String::new();
                            info!("{}{said}", line(screen, now.0, now.1));
                        }
                        Some((screen, _)) if screen != now.0 => debug!("The game's menus went from screen {screen} to {}", now.0),
                        _ => {}
                    }
                    last = Some(now);
                }
                // Calls of the reason code that changed nothing are told of too, a moment after.
                #[cfg(target_arch = "x86")]
                if let Some(t) = traced.as_mut().filter(|t| t.pending()) {
                    std::thread::sleep(TICK * 4);
                    let said = t.since(6);
                    if !said.is_empty() {
                        info!("The game's reason code ran{said}");
                    }
                }
                std::thread::sleep(TICK);
            }
            // Its code is gone with it: the hooks are retired, not disabled or dropped.
            #[cfg(target_arch = "x86")]
            if let Some(traced) = traced {
                info!(
                    "The game's library was {} after {} call(s) of its reason code",
                    if reloaded { "loaded again at the same place" } else { "unloaded" },
                    traced.calls()
                );
                traced.forget();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_names_a_reason_it_knows() {
        assert_eq!(
            line(3, 0, 0xb),
            "The game's menus went from screen 3 to 0 for its reason 11: the host has DLC content this game doesn't have"
        );
        assert_eq!(line(6, 0, 9), "The game's menus went from screen 6 to 0 for its reason 9");
    }
}
