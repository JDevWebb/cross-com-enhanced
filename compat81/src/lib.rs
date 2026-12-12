//! Lets the Windows builds start on Windows 8.1 and Windows 7.
//!
//! Rust's standard library, and a few crates, call Windows functions older systems don't have;
//! linked in the usual way, the program is then refused at start ("the procedure entry point ...
//! could not be located"):
//!
//! | function | needs | what we do without it |
//! |---|---|---|
//! | `ProcessPrng` (std) | Windows 10 | `BCryptGenRandom`, there since Vista |
//! | `WaitOnAddress`, `WakeByAddressSingle`, `WakeByAddressAll` (std's locks) | Windows 8 | one lock and condition variable for all addresses |
//! | `GetSystemTimePreciseAsFileTime` (std) | Windows 8 | `GetSystemTimeAsFileTime` |
//! | `CoTaskMemFree`, `CoCreateFreeThreadedMarshaler` (from `combase.dll`) | Windows 8 | the same functions in `ole32.dll` |
//! | `RoOriginateErrorW` (the `windows` crate's error reporting) | Windows 8 | nothing: it only adds detail to an error |
//!
//! Each is defined here as the import's address slot (`__imp_NAME`), so the linker uses it and
//! leaves the DLL's function out of the program's import table. On a system that has the real
//! function each of these calls it (looked up when first used); only without it does the
//! fallback run, so one build serves every Windows from 7 up. The `force-fallback` feature
//! makes every one of them use its fallback, to test them on a newer system.
//!
//! Call [`keep`] once from `main` (or a DLL's start) of every Windows program that uses the
//! standard library: it makes sure the linker takes this crate's definitions. On other systems
//! the crate is empty.

#[cfg(all(windows, any(target_arch = "x86_64", target_arch = "x86")))]
mod imp {
    use core::cell::UnsafeCell;
    use core::ffi::c_void;
    use core::sync::atomic::AtomicUsize;
    use core::sync::atomic::Ordering;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleA(name: *const u8) -> usize;
        fn LoadLibraryA(name: *const u8) -> usize;
        fn GetProcAddress(module: usize, name: *const u8) -> usize;
        fn GetLastError() -> u32;
        fn SetLastError(code: u32);
        fn GetTickCount64() -> u64;
        fn GetSystemTimeAsFileTime(out: *mut u64);
        fn AcquireSRWLockExclusive(lock: *mut usize);
        fn ReleaseSRWLockExclusive(lock: *mut usize);
        fn SleepConditionVariableSRW(cv: *mut usize, lock: *mut usize, ms: u32, flags: u32) -> i32;
        fn WakeAllConditionVariable(cv: *mut usize);
    }
    #[link(name = "bcrypt")]
    extern "system" {
        fn BCryptGenRandom(algorithm: *mut c_void, buffer: *mut u8, len: u32, flags: u32) -> i32;
    }

    const INFINITE: u32 = u32::MAX;
    const ERROR_TIMEOUT: u32 = 1460;
    /// `BCRYPT_USE_SYSTEM_PREFERRED_RNG`.
    const SYSTEM_PREFERRED_RNG: u32 = 2;

    /// A function looked up once in a DLL: 0 not looked for yet, 1 not there, else its address.
    struct Lookup(AtomicUsize);

    impl Lookup {
        const fn new() -> Self {
            Self(AtomicUsize::new(0))
        }

        /// The function `name` (a NUL-ended byte string) in the first of `dlls` (NUL-ended too)
        /// that has it, or `None`; always `None` with `force-fallback`.
        fn get(&self, dlls: &[&[u8]], name: &[u8]) -> Option<usize> {
            if cfg!(feature = "force-fallback") {
                return None;
            }
            let mut found = self.0.load(Ordering::Relaxed);
            if found == 0 {
                found = 1;
                for dll in dlls {
                    // SAFETY: both are NUL-ended byte strings. Already loaded is the usual case,
                    // and then nothing is loaded (this can run inside a DLL's start).
                    let module = unsafe { GetModuleHandleA(dll.as_ptr()) };
                    let module = if module != 0 { module } else { unsafe { LoadLibraryA(dll.as_ptr()) } };
                    if module != 0 {
                        let f = unsafe { GetProcAddress(module, name.as_ptr()) };
                        if f != 0 {
                            found = f;
                            break;
                        }
                    }
                }
                self.0.store(found, Ordering::Relaxed);
            }
            (found != 1).then_some(found)
        }
    }

    /// A Windows lock or condition variable: a pointer-sized value, zero to start.
    struct Cell(UnsafeCell<usize>);
    // SAFETY: only handed to the Windows functions that make them safe to share.
    unsafe impl Sync for Cell {}

    // ProcessPrng ----------------------------------------------------------------------------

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

    // WaitOnAddress and the wake functions -----------------------------------------------------

    static WAIT: Lookup = Lookup::new();
    static WAKE_ONE: Lookup = Lookup::new();
    static WAKE_ALL: Lookup = Lookup::new();
    const SYNCH: &[&[u8]] = &[b"api-ms-win-core-synch-l1-2-0.dll\0", b"kernelbase.dll\0"];
    static LOCK: Cell = Cell(UnsafeCell::new(0));
    static CONDITION: Cell = Cell(UnsafeCell::new(0));

    /// Whether the `size` bytes at `a` and `b` are the same.
    unsafe fn same(a: *const u8, b: *const u8, size: usize) -> bool {
        // SAFETY: the caller gives `size` readable bytes at both.
        unsafe { core::slice::from_raw_parts(a, size) == core::slice::from_raw_parts(b, size) }
    }

    /// `BOOL WaitOnAddress(volatile VOID *address, PVOID compare, SIZE_T size, DWORD ms)`.
    /// The fallback: every waiter sleeps on one condition variable, and every wake wakes all of
    /// them to look again (callers look again anyway: a wait may always end early). A wake takes
    /// the lock after the caller changed the value, and a waiter looks at the value with the
    /// lock held until it sleeps, so a wake is never lost.
    unsafe extern "system" fn wait_on_address(address: *const u8, compare: *const u8, size: usize, ms: u32) -> i32 {
        if let Some(real) = WAIT.get(SYNCH, b"WaitOnAddress\0") {
            // SAFETY: that is WaitOnAddress, which takes these arguments.
            let real: unsafe extern "system" fn(*const u8, *const u8, usize, u32) -> i32 = unsafe { core::mem::transmute(real) };
            return unsafe { real(address, compare, size, ms) };
        }
        let lock = LOCK.0.get();
        let condition = CONDITION.0.get();
        let start = unsafe { GetTickCount64() };
        unsafe { AcquireSRWLockExclusive(lock) };
        let mut result = 1;
        while unsafe { same(address, compare, size) } {
            let wait = if ms == INFINITE {
                INFINITE
            } else {
                let spent = unsafe { GetTickCount64() }.saturating_sub(start);
                if spent >= u64::from(ms) {
                    unsafe { SetLastError(ERROR_TIMEOUT) };
                    result = 0;
                    break;
                }
                (u64::from(ms) - spent) as u32
            };
            if unsafe { SleepConditionVariableSRW(condition, lock, wait, 0) } == 0 && unsafe { GetLastError() } != ERROR_TIMEOUT {
                break; // Some other failure: let the caller look again.
            }
        }
        unsafe { ReleaseSRWLockExclusive(lock) };
        result
    }

    /// `void WakeByAddressSingle(PVOID address)` and `WakeByAddressAll`.
    unsafe fn wake(real: &Lookup, name: &[u8], address: *const u8) {
        if let Some(real) = real.get(SYNCH, name) {
            // SAFETY: that is the function `name`, which takes the address.
            let real: unsafe extern "system" fn(*const u8) = unsafe { core::mem::transmute(real) };
            return unsafe { real(address) };
        }
        unsafe {
            AcquireSRWLockExclusive(LOCK.0.get());
            WakeAllConditionVariable(CONDITION.0.get());
            ReleaseSRWLockExclusive(LOCK.0.get());
        }
    }

    unsafe extern "system" fn wake_by_address_single(address: *const u8) {
        unsafe { wake(&WAKE_ONE, b"WakeByAddressSingle\0", address) }
    }

    unsafe extern "system" fn wake_by_address_all(address: *const u8) {
        unsafe { wake(&WAKE_ALL, b"WakeByAddressAll\0", address) }
    }

    // GetSystemTimePreciseAsFileTime -----------------------------------------------------------

    static PRECISE: Lookup = Lookup::new();

    unsafe extern "system" fn get_system_time_precise_as_file_time(out: *mut u64) {
        if let Some(real) = PRECISE.get(&[b"kernel32.dll\0"], b"GetSystemTimePreciseAsFileTime\0") {
            // SAFETY: that is GetSystemTimePreciseAsFileTime, which takes the pointer.
            let real: unsafe extern "system" fn(*mut u64) = unsafe { core::mem::transmute(real) };
            return unsafe { real(out) };
        }
        unsafe { GetSystemTimeAsFileTime(out) };
    }

    // CoTaskMemFree, CoCreateFreeThreadedMarshaler, RoOriginateErrorW -----------------------------

    static TASK_MEM_FREE: Lookup = Lookup::new();
    static MARSHALER: Lookup = Lookup::new();
    static ORIGINATE: Lookup = Lookup::new();
    const COM: &[&[u8]] = &[b"combase.dll\0", b"ole32.dll\0"];

    unsafe extern "system" fn co_task_mem_free(memory: *mut c_void) {
        if let Some(real) = TASK_MEM_FREE.get(COM, b"CoTaskMemFree\0") {
            // SAFETY: that is CoTaskMemFree, which takes the pointer.
            let real: unsafe extern "system" fn(*mut c_void) = unsafe { core::mem::transmute(real) };
            unsafe { real(memory) };
        }
    }

    unsafe extern "system" fn co_create_free_threaded_marshaler(outer: *mut c_void, marshaler: *mut *mut c_void) -> i32 {
        match MARSHALER.get(COM, b"CoCreateFreeThreadedMarshaler\0") {
            Some(real) => {
                // SAFETY: that is CoCreateFreeThreadedMarshaler, which takes these.
                let real: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 = unsafe { core::mem::transmute(real) };
                unsafe { real(outer, marshaler) }
            }
            None => 0x8000_4001_u32 as i32, // E_NOTIMPL
        }
    }

    unsafe extern "system" fn ro_originate_error_w(error: i32, max: u32, message: *const u16) -> i32 {
        match ORIGINATE.get(&[b"combase.dll\0"], b"RoOriginateErrorW\0") {
            Some(real) => {
                // SAFETY: that is RoOriginateErrorW, which takes these.
                let real: unsafe extern "system" fn(i32, u32, *const u16) -> i32 = unsafe { core::mem::transmute(real) };
                unsafe { real(error, max, message) }
            }
            None => 0, // No error info kept: the caller's error itself still goes on.
        }
    }

    // The import address slots -----------------------------------------------------------------
    //
    // Written in assembly rather than as Rust statics so a DLL (the 32-bit client) doesn't export
    // them. The name the linker looks for is `__imp_NAME` on x86-64 and `__imp__NAME@BYTES` (the
    // bytes of the arguments) on 32-bit x86.

    #[cfg(target_arch = "x86_64")]
    macro_rules! slot {
        ($name:literal, $bytes:expr, $f:ident) => {
            core::arch::global_asm!(
                ".section .rdata,\"dr\"",
                concat!(".globl __imp_", $name),
                ".p2align 3",
                concat!("__imp_", $name, ":"),
                ".quad {f}",
                f = sym $f,
            );
        };
    }
    #[cfg(target_arch = "x86")]
    macro_rules! slot {
        ($name:literal, $bytes:expr, $f:ident) => {
            core::arch::global_asm!(
                ".section .rdata,\"dr\"",
                concat!(".globl __imp__", $name, "@", $bytes),
                ".p2align 2",
                concat!("__imp__", $name, "@", $bytes, ":"),
                ".long {f}",
                f = sym $f,
            );
        };
    }

    #[cfg(target_arch = "x86_64")]
    macro_rules! bytes {
        ($x64:literal, $x86:literal) => {
            $x64
        };
    }
    #[cfg(target_arch = "x86")]
    macro_rules! bytes {
        ($x64:literal, $x86:literal) => {
            $x86
        };
    }

    slot!("ProcessPrng", bytes!("", "8"), process_prng);
    slot!("WaitOnAddress", bytes!("", "16"), wait_on_address);
    slot!("WakeByAddressSingle", bytes!("", "4"), wake_by_address_single);
    slot!("WakeByAddressAll", bytes!("", "4"), wake_by_address_all);
    slot!("GetSystemTimePreciseAsFileTime", bytes!("", "4"), get_system_time_precise_as_file_time);
    slot!("CoTaskMemFree", bytes!("", "4"), co_task_mem_free);
    slot!("CoCreateFreeThreadedMarshaler", bytes!("", "8"), co_create_free_threaded_marshaler);
    slot!("RoOriginateErrorW", bytes!("", "12"), ro_originate_error_w);

    pub fn keep() {
        // The assembly above is in this crate's code; calling into it keeps the crate linked.
        core::hint::black_box(process_prng as unsafe extern "system" fn(*mut u8, usize) -> i32);
    }
}

/// Makes the linker take this crate's definitions; call it first thing.
pub fn keep() {
    #[cfg(all(windows, any(target_arch = "x86_64", target_arch = "x86")))]
    imp::keep();
}
