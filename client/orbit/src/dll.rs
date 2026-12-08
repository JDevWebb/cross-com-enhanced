//! The library's entry point.

use std::ffi::c_void;

use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::HINSTANCE;
use windows_sys::Win32::Foundation::TRUE;
use windows_sys::Win32::System::LibraryLoader::DisableThreadLibraryCalls;
use windows_sys::Win32::System::SystemServices::DLL_PROCESS_ATTACH;
#[cfg(target_arch = "x86")]
use windows_sys::Win32::System::SystemServices::DLL_PROCESS_DETACH;

#[unsafe(no_mangle)]
extern "system" fn DllMain(module: HINSTANCE, reason: u32, _reserved: *mut c_void) -> BOOL {
    compat81::keep();
    if reason == DLL_PROCESS_ATTACH {
        unsafe { DisableThreadLibraryCalls(module) };
        crate::start();
    }
    #[cfg(target_arch = "x86")]
    if reason == DLL_PROCESS_DETACH {
        // The game is closing (or this library is let go): the counts of its messages, as a last line.
        crate::net_trace::at_exit();
    }
    TRUE
}
