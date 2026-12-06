//! Squad matches with fewer than four a side (`quick_match_min_players`: half of it a side).
//!
//! The game's menus are told "Squad room min players" (4 in its data) once, as they start, and
//! their Squad Ready Room won't look for a match with fewer in the party: "Failed to join the
//! requested match. Waiting for players... [N]", with no word to the server. The value comes from
//! a read in the AI library, which the game loads (and unloads, and loads again) during its start;
//! a thread watching for the library can be too late for the menus. So the library's loading is
//! hooked: as `LoadLibrary` returns it, and before the game runs any of its code, its reads of the
//! minimum are changed to the setting (`crosscom_client_common::quick_match::plan_squad`).
//!
//! Only on the known game build: the patterns must each be found as expected, or nothing changes.
//!
//! The same hooks keep PunkBuster from loading when `punkbuster_off` is set: its two libraries
//! (`pbcl.dll`, `pbsv.dll`) fail to load as if they weren't there, which the game takes as
//! PunkBuster being off (it skips it where its load fails). When it isn't off, its libraries
//! loading is said in the log, and a little later how its services and Windows' memory integrity
//! stand (`punkbuster_state`).

use std::ffi::c_void;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;

use crosscom_client_common::quick_match;
use log::error;
use log::info;
use log::warn;
use retour::static_detour;
use windows_sys::Win32::Foundation::SetLastError;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleA;
use windows_sys::Win32::System::LibraryLoader::GetProcAddress;

use crate::memory::layout;
use crate::memory::read;

type LoadA = unsafe extern "system" fn(*const u8) -> *mut c_void;
type LoadW = unsafe extern "system" fn(*const u16) -> *mut c_void;
type LoadExA = unsafe extern "system" fn(*const u8, *mut c_void, u32) -> *mut c_void;
type LoadExW = unsafe extern "system" fn(*const u16, *mut c_void, u32) -> *mut c_void;

static_detour! {
    static LoadLibraryA: unsafe extern "system" fn(*const u8) -> *mut c_void;
    static LoadLibraryW: unsafe extern "system" fn(*const u16) -> *mut c_void;
    static LoadLibraryExA: unsafe extern "system" fn(*const u8, *mut c_void, u32) -> *mut c_void;
    static LoadLibraryExW: unsafe extern "system" fn(*const u16, *mut c_void, u32) -> *mut c_void;
}

/// Players a side, as set (0: the game's own).
static PER_SIDE: AtomicU8 = AtomicU8::new(0);
/// PunkBuster's libraries are refused.
static PUNKBUSTER_OFF: AtomicBool = AtomicBool::new(false);

/// The libraries refused so far, as they were named.
static REFUSED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// The PunkBuster libraries that loaded, as they were named.
static LOADED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// ERROR_MOD_NOT_FOUND: what a load of a library that isn't there says.
const NOT_FOUND: u32 = 126;

/// Whether the load of `name` is refused: a PunkBuster library, with `punkbuster_off` set. The
/// load then says the module wasn't found.
fn refused(name: &str) -> bool {
    if !PUNKBUSTER_OFF.load(Ordering::Relaxed) || !crosscom_client_common::config::is_punkbuster_library(name) {
        return false;
    }
    // Said once for each library: one call may pass through two of the hooks (LoadLibraryA goes
    // on to LoadLibraryExA), and the game asks again.
    let mut said = REFUSED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !said.iter().any(|s| s.eq_ignore_ascii_case(name)) {
        info!("PunkBuster is off: {name} isn't loaded");
        said.push(name.to_owned());
    }
    drop(said);
    unsafe { SetLastError(NOT_FOUND) };
    true
}

/// The name a `LoadLibraryA` was given, as far as a path goes.
unsafe fn name_a(name: *const u8) -> String {
    if name.is_null() {
        return String::new();
    }
    let bytes: Vec<u8> = (0..520).map(|i| *name.add(i)).take_while(|&b| b != 0).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The same for `LoadLibraryW`.
unsafe fn name_w(name: *const u16) -> String {
    if name.is_null() {
        return String::new();
    }
    let units: Vec<u16> = (0..520).map(|i| *name.add(i)).take_while(|&u| u != 0).collect();
    String::from_utf16_lossy(&units)
}

/// Hooks kernel32's `LoadLibrary` (all four forms): the AI library is changed as it loads, when
/// `players` (the Quick Match minimum) is set, and PunkBuster's are refused with `punkbuster_off`.
pub(crate) fn install(players: Option<u8>, punkbuster_off: bool) {
    let per_side = players.map_or(0, quick_match::squad_players);
    PER_SIDE.store(per_side, Ordering::Relaxed);
    PUNKBUSTER_OFF.store(punkbuster_off, Ordering::Relaxed);
    let kernel32 = unsafe { GetModuleHandleA(c"kernel32.dll".as_ptr().cast()) };
    if kernel32.is_null() {
        error!("kernel32.dll isn't loaded; squad matches keep the game's minimum");
        return;
    }
    let find = |name: &core::ffi::CStr| unsafe { GetProcAddress(kernel32, name.as_ptr().cast()) };
    let hooked = unsafe {
        let a = find(c"LoadLibraryA").map(|p| std::mem::transmute::<_, LoadA>(p));
        let w = find(c"LoadLibraryW").map(|p| std::mem::transmute::<_, LoadW>(p));
        let ex_a = find(c"LoadLibraryExA").map(|p| std::mem::transmute::<_, LoadExA>(p));
        let ex_w = find(c"LoadLibraryExW").map(|p| std::mem::transmute::<_, LoadExW>(p));
        [
            a.map(|t| {
                LoadLibraryA
                    .initialize(t, |name| {
                        let said = name_a(name);
                        if refused(&said) {
                            std::ptr::null_mut()
                        } else {
                            after(&said, changed(LoadLibraryA.call(name)))
                        }
                    })
                    .and_then(|h| h.enable())
            }),
            w.map(|t| {
                LoadLibraryW
                    .initialize(t, |name| {
                        let said = name_w(name);
                        if refused(&said) {
                            std::ptr::null_mut()
                        } else {
                            after(&said, changed(LoadLibraryW.call(name)))
                        }
                    })
                    .and_then(|h| h.enable())
            }),
            ex_a.map(|t| {
                LoadLibraryExA
                    .initialize(t, |name, file, flags| {
                        let said = name_a(name);
                        if refused(&said) {
                            std::ptr::null_mut()
                        } else {
                            after(&said, changed(LoadLibraryExA.call(name, file, flags)))
                        }
                    })
                    .and_then(|h| h.enable())
            }),
            ex_w.map(|t| {
                LoadLibraryExW
                    .initialize(t, |name, file, flags| {
                        let said = name_w(name);
                        if refused(&said) {
                            std::ptr::null_mut()
                        } else {
                            after(&said, changed(LoadLibraryExW.call(name, file, flags)))
                        }
                    })
                    .and_then(|h| h.enable())
            }),
        ]
    };
    let failed = hooked.iter().filter(|h| !matches!(h, Some(Ok(())))).count();
    if failed == 4 {
        warn!("Couldn't hook LoadLibrary; squad matches keep the game's minimum, and PunkBuster isn't kept out");
        return;
    }
    if per_side > 0 {
        info!("Squad matches start with {per_side} a side or more");
    }
    if punkbuster_off {
        info!("PunkBuster is kept from loading (punkbuster_off)");
    }
    // Already loaded (the client started late): changed now.
    if per_side > 0 {
        if let Some(base) = crate::memory::module(quick_match::MODULE) {
            change(base);
        }
    }
}

/// After a load of `name` that gave `module`: PunkBuster's client library loading is said (once),
/// and its services looked at a little later (`punkbuster_state`).
fn after(name: &str, module: *mut c_void) -> *mut c_void {
    if !module.is_null() && crosscom_client_common::config::is_punkbuster_library(name) {
        let mut said = LOADED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !said.iter().any(|s| s.eq_ignore_ascii_case(name)) {
            info!("PunkBuster loaded: {name}");
            said.push(name.to_owned());
            if name.to_ascii_lowercase().ends_with("pbcl.dll") {
                crate::punkbuster_state::log_soon();
            }
        }
    }
    module
}

/// After a library is loaded: when it's the AI library, its reads of the minimum are changed.
fn changed(module: *mut c_void) -> *mut c_void {
    if PER_SIDE.load(Ordering::Relaxed) > 0 && !module.is_null() && crate::memory::module(quick_match::MODULE) == Some(module as usize) {
        change(module as usize);
    }
    module
}

/// Changes the AI library at `base`. A load changed already no longer has the reads the patterns
/// look for, so it's left as it is.
fn change(base: usize) {
    let per_side = PER_SIDE.load(Ordering::Relaxed);
    let Some((sections, _)) = layout(base) else {
        warn!("The AI library's headers can't be read; squad matches keep the game's minimum");
        return;
    };
    for (start, size) in sections {
        let Some(code) = read(base + start, size) else { continue };
        match quick_match::plan_squad(&code, per_side) {
            Ok(patches) => {
                if !patches.iter().all(|p| crate::memory::patch(base + start + p.offset, &p.bytes)) {
                    warn!("Couldn't change the squad minimum's code");
                }
                return;
            }
            Err(e) if e.contains("not found") => {}
            Err(e) => {
                warn!("Squad matches keep the game's minimum (a game build not known: {e})");
                return;
            }
        }
    }
}
