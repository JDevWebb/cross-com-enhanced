//! The field of view the game draws: the launcher's and the overlay's FOV slider.
//!
//! The game has no FOV setting. What it has is a per-view "view params" record the renderer
//! reads each frame: fov first (radians, twice the vertical FOV: 1.5708 = 90° "field" = 45°
//! vertical), then near, far and others. The launcher only writes the `fov_scale` percentage
//! into crosscom.toml; here the client scales what the game puts in that record.
//!
//! The game rewrites the record itself every frame (DX11: the view-settings copy at 0xb38230,
//! called from the view loop at 0xc77f70; DX9: the store at 0x7f67e5 in 0x7f6740), so writing
//! it once is undone at once. Instead a detour runs with that copy: the DX11 hook calls the
//! original through its trampoline and then scales the destination record; the DX9 hook sits
//! just after the fov store and scales the destination in place.
//!
//! Zoomed views are left alone: only a fov of at least 0.6 rad is scaled. That is the game's
//! own threshold (the float 0.6 at 0x00d91710 in DX11) and it keeps the sniper scope's 0.1047
//! (6°) as the game has it.
//!
//! Only the known game builds: the bytes at each site are checked first, so any other exe or
//! build is left untouched and said so in the log.

use std::sync::atomic::AtomicU16;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;

#[cfg(all(windows, target_arch = "x86"))]
use crosscom_client_common::Config;

/// The game's own field of view.
const DEFAULT_PERCENT: u16 = crosscom_client_common::config::MIN_FOV_SCALE;
/// The most the slider gives.
const MAX_PERCENT: u16 = crosscom_client_common::config::MAX_FOV_SCALE;
/// A view whose fov (in the engine's field units) is at least this is the normal view; below it
/// the game is zoomed and stays as it is. The game's own threshold.
const NORMAL_FOV: f32 = 0.6;

/// The percentage chosen (what the overlay's slider shows).
static PERCENT: AtomicU16 = AtomicU16::new(DEFAULT_PERCENT);
/// The same as the multiplier the hooks apply, as f32 bits (1.0 = 0x3f800000).
static SCALE: AtomicU32 = AtomicU32::new(0x3f80_0000);
/// [`NORMAL_FOV`] as the DX9 hook loads it (`fld`).
#[cfg(all(windows, target_arch = "x86"))]
static NORMAL_FOV_F32: f32 = NORMAL_FOV;

/// The field of view chosen, as a percentage of the game's own.
pub(crate) fn percent() -> u16 {
    PERCENT.load(Ordering::Relaxed)
}

/// Chooses the field of view (clamped to 100..=175) and applies it from the next frame.
pub(crate) fn set_percent(percent: u16) {
    let percent = percent.clamp(crosscom_client_common::config::MIN_FOV_SCALE, MAX_PERCENT);
    PERCENT.store(percent, Ordering::Relaxed);
    SCALE.store((f32::from(percent) / 100.0).to_bits(), Ordering::Relaxed);
}

/// The fov to store for a view whose own is `fov`, or `None` to leave it alone: zoomed views
/// (below [`NORMAL_FOV`]) and the game's own 100% are not touched.
fn scaled(fov: f32, scale: f32) -> Option<f32> {
    (scale != 1.0 && fov.is_finite() && fov >= NORMAL_FOV).then_some(fov * scale)
}

/// Starts the field-of-view scaling with the setting in `config`. Called once, as the game
/// loads this library. A build whose code isn't found is left alone.
#[cfg(all(windows, target_arch = "x86"))]
pub(crate) fn install(config: &Config) {
    set_percent(config.fov_scale);
    hook::install();
}

#[cfg(all(windows, target_arch = "x86"))]
mod hook {
    use std::sync::atomic::AtomicUsize;

    use log::info;
    use log::warn;
    use retour::RawDetour;

    use super::*;

    /// Where each hook goes on to: the trampolines.
    static DX11_ON: AtomicUsize = AtomicUsize::new(0);
    static DX9_ON: AtomicUsize = AtomicUsize::new(0);

    /// The DX11 view-settings copy at 0xb38230: the signature is its first 40 bytes in the
    /// retail DX11 exe.
    const DX11_HOOK: usize = 0x00b3_8230;
    const DX11_SIG: &str = "8b 4a 50 53 8b 5c 24 08 8b 43 50 f3 0f 7e 00 66 0f d6 01 f3 0f 7e 40 08 66 0f d6 41 08 8b 40 10 56 89 41 10 8b 73 04 85";

    /// DX9: the `movss` just after the view's fov is stored (0x7f67e7). The signature starts
    /// 0x24 bytes before, at 0x7f67c3; the dword the `movss` loads from is an absolute address
    /// and is wildcarded.
    const DX9_HOOK: usize = 0x007f_67e7;
    const DX9_SIG_FROM: usize = 0x007f_67c3;
    const DX9_SIG: &str = "8b 97 9c 03 00 00 8b 4a 50 8b 45 50 d9 40 04 f3 0f 10 05 ?? ?? ?? ?? d9 59 04 d9 40 08 d9 59 08 d9 00 d9 19 f3 0f 11 44 24 5c";

    /// Whether the bytes at `at` are the ones of `pattern` (a `??` is any byte).
    fn found(at: usize, pattern: &str) -> bool {
        let want: Vec<Option<u8>> = pattern.split(' ').map(|b| u8::from_str_radix(b, 16).ok()).collect();
        crate::memory::read(at, want.len()).is_some_and(|have| want.iter().zip(&have).all(|(w, h)| w.is_none_or(|w| w == *h)))
    }

    /// The DX11 hook: the game's view-settings copy, wrapped. The destination settings object
    /// is edx and the source settings object is the one argument (`[esp+4]` at entry). Calls
    /// the original through the trampoline with the same arguments, then scales the
    /// destination's fov.
    #[unsafe(naked)]
    unsafe extern "C" fn dx11_stub() {
        core::arch::naked_asm!(
            "pushad",
            "pushfd",
            // The original's argument, and its `this` in edx, as the caller gave them.
            "push dword ptr [esp + 40]",
            "mov edx, dword ptr [esp + 28]",
            "call dword ptr [{on}]",
            // The pushad frame's edx (the destination settings object) is at [esp+24].
            "push dword ptr [esp + 24]",
            "call {scale}",
            "add esp, 4",
            "popfd",
            "popad",
            "ret 4",
            on = sym DX11_ON,
            scale = sym scale_dest,
        );
    }

    /// The DX9 hook: on the `movss` right after the game stored the fov into the view's record
    /// (ecx). Scales that record's fov, then lets the trampoline run those 5 original bytes.
    /// Only a normal view (fov at least 0.6) is scaled; a zoomed one is left alone.
    #[unsafe(naked)]
    unsafe extern "C" fn dx9_stub() {
        core::arch::naked_asm!(
            "pushad",
            "pushfd",
            "fld dword ptr [ecx]",
            "fld dword ptr [{normal}]",
            "fcomip st, st(1)",
            "jbe 2f",
            // Zoomed: discard the fov and leave the record as the game wrote it.
            "fstp st(0)",
            "jmp 3f",
            "2:",
            "fmul dword ptr [{scale}]",
            "fstp dword ptr [ecx]",
            "3:",
            "popfd",
            "popad",
            "jmp dword ptr [{on}]",
            normal = sym NORMAL_FOV_F32,
            scale = sym SCALE,
            on = sym DX9_ON,
        );
    }

    /// Applies the chosen scale to the destination view's fov, if it's the normal view.
    extern "C" fn scale_dest(dest: *mut u8) {
        let scale = f32::from_bits(SCALE.load(Ordering::Relaxed));
        if scale == 1.0 {
            return;
        }
        let Some(record) = crate::memory::peek_u32(dest as usize + 0x50) else {
            return;
        };
        let mut bytes = [0u8; 4];
        if !crate::memory::read_into(record as usize, &mut bytes) {
            return;
        }
        let Some(fov) = scaled(f32::from_le_bytes(bytes), scale) else {
            return;
        };
        crate::memory::write(record as usize, &fov.to_le_bytes());
    }

    /// Hooks whichever of the two exes this is (the signatures say which; both are checked).
    pub(super) fn install() {
        let Some(delta) = crate::memory::exe_base_delta() else {
            warn!("Field of view: the game's base address couldn't be read; the FOV slider does nothing");
            return;
        };
        let mut hooked = false;
        let dx11 = DX11_HOOK.wrapping_add(delta);
        if found(dx11, DX11_SIG) {
            // SAFETY: the bytes are the known DX11 view-settings copy's.
            match unsafe { RawDetour::new(dx11 as *const (), dx11_stub as *const ()) } {
                Ok(hook) => {
                    DX11_ON.store(std::ptr::from_ref(hook.trampoline()) as usize, Ordering::Release);
                    match unsafe { hook.enable() } {
                        Ok(()) => {
                            std::mem::forget(hook);
                            hooked = true;
                        }
                        Err(e) => warn!("Field of view: the DirectX 11 view-settings copy couldn't be hooked: {e}"),
                    }
                }
                Err(e) => warn!("Field of view: the DirectX 11 view-settings copy couldn't be hooked: {e}"),
            }
        }
        let dx9 = DX9_HOOK.wrapping_add(delta);
        if found(DX9_SIG_FROM.wrapping_add(delta), DX9_SIG) {
            // SAFETY: the bytes are the known DX9 view-settings code's, at the instruction just
            // after the fov store.
            match unsafe { RawDetour::new(dx9 as *const (), dx9_stub as *const ()) } {
                Ok(hook) => {
                    DX9_ON.store(std::ptr::from_ref(hook.trampoline()) as usize, Ordering::Release);
                    match unsafe { hook.enable() } {
                        Ok(()) => {
                            std::mem::forget(hook);
                            hooked = true;
                        }
                        Err(e) => warn!("Field of view: the DirectX 9 view-settings store couldn't be hooked: {e}"),
                    }
                }
                Err(e) => warn!("Field of view: the DirectX 9 view-settings store couldn't be hooked: {e}"),
            }
        }
        if hooked {
            info!("Field of view: the game's own view is drawn at {}% (the FOV slider)", percent());
        } else {
            warn!("Field of view: this game build isn't one with a view-settings hook; the FOV slider does nothing");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_only_the_normal_view() {
        assert_eq!(scaled(1.0, 1.75), Some(1.75), "the normal view");
        assert_eq!(scaled(1.0, 1.0), None, "100% leaves the game's value alone");
        assert_eq!(scaled(0.1047198, 1.75), None, "the sniper scope stays as the game has it");
        assert_eq!(scaled(0.599, 1.75), None, "just under the threshold");
        let at_threshold = scaled(0.6, 1.75).expect("the threshold itself is the normal view");
        assert!((at_threshold - 1.05).abs() < 1e-6, "{at_threshold}");
        assert_eq!(scaled(f32::NAN, 1.75), None);
    }

    #[test]
    fn the_percent_is_clamped_to_the_slider() {
        set_percent(50);
        assert_eq!(percent(), 100);
        set_percent(500);
        assert_eq!(percent(), 175);
        set_percent(150);
        assert_eq!(percent(), 150);
        assert_eq!(f32::from_bits(SCALE.load(Ordering::Relaxed)), 1.5);
        set_percent(DEFAULT_PERCENT);
        assert_eq!(percent(), 100);
        assert_eq!(f32::from_bits(SCALE.load(Ordering::Relaxed)), 1.0);
    }
}
