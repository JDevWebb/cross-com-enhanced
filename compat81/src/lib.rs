//! Lets the Windows builds start on Windows 8.1.
//!
//! Rust's standard library asks `bcryptprimitives.dll` for `ProcessPrng`, which only Windows 10
//! has: on Windows 8.1 the program refuses to start ("the procedure entry point ProcessPrng could
//! not be located"). This crate defines the import's address slot itself (`__imp_ProcessPrng`), so
//! the linker uses it and leaves the DLL's function out of the program's import table. What
//! it points to asks the system's random generator (`BCryptGenRandom`, there since Windows Vista)
//! for the bytes, which is what `ProcessPrng` does too.
//!
//! Call [`keep`] once from `main` (or the DLL's start) of every Windows program that uses the
//! standard library: it makes sure the linker takes this crate's definition. On other systems the
//! crate is empty.

#[cfg(all(windows, any(target_arch = "x86_64", target_arch = "x86")))]
mod imp {
    use core::ffi::c_void;

    #[link(name = "bcrypt")]
    extern "system" {
        fn BCryptGenRandom(algorithm: *mut c_void, buffer: *mut u8, len: u32, flags: u32) -> i32;
    }

    /// `BCRYPT_USE_SYSTEM_PREFERRED_RNG`.
    const SYSTEM_PREFERRED_RNG: u32 = 2;

    /// `BOOL ProcessPrng(PBYTE data, SIZE_T len)`: fills `data` with random bytes; always true.
    unsafe extern "system" fn process_prng(data: *mut u8, len: usize) -> i32 {
        let mut done = 0;
        while done < len {
            let step = (len - done).min(u32::MAX as usize) as u32;
            // SAFETY: the caller gives `len` writable bytes at `data`.
            let status = unsafe { BCryptGenRandom(core::ptr::null_mut(), data.add(done), step, SYSTEM_PREFERRED_RNG) };
            if status < 0 {
                // The system's generator failing leaves nothing safe to go on with, as in std.
                std::process::abort();
            }
            done += step as usize;
        }
        1
    }

    // The import address slot std's calls go through, under the name the linker looks for
    // (`__imp_ProcessPrng`, and on 32-bit x86 `__imp__ProcessPrng@8`). Written in assembly rather
    // than as a Rust static so a DLL (the 32-bit client) doesn't export it.
    #[cfg(target_arch = "x86_64")]
    core::arch::global_asm!(
        ".section .rdata,\"dr\"",
        ".globl __imp_ProcessPrng",
        ".p2align 3",
        "__imp_ProcessPrng:",
        ".quad {f}",
        f = sym process_prng,
    );
    #[cfg(target_arch = "x86")]
    core::arch::global_asm!(
        ".section .rdata,\"dr\"",
        ".globl __imp__ProcessPrng@8",
        ".p2align 2",
        "__imp__ProcessPrng@8:",
        ".long {f}",
        f = sym process_prng,
    );

    pub fn keep() {
        // The assembly above is in this crate's code; calling into it keeps the crate linked.
        core::hint::black_box(process_prng as unsafe extern "system" fn(*mut u8, usize) -> i32);
    }
}

/// Makes the linker take this crate's `ProcessPrng`; call it first thing.
pub fn keep() {
    #[cfg(all(windows, any(target_arch = "x86_64", target_arch = "x86")))]
    imp::keep();
}
