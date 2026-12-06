//! Says in the log how PunkBuster stands on this PC once the game has loaded it.
//!
//! PunkBuster, the game's anti-cheat, is a pair of libraries and two Windows services (`PnkBstrA`
//! and `PnkBstrB`, which it installs while a game runs). Where its services are missing or stop
//! answering, or Windows' memory integrity blocks its old driver, it can end a player's match
//! without the game saying why. This line is for reading that off a log: no log of PunkBuster's
//! own is needed for it.

use std::ptr::null;
use std::ptr::null_mut;
use std::time::Duration;

use log::info;
use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::System::Registry::RegGetValueW;
use windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE;
use windows_sys::Win32::System::Registry::RRF_RT_REG_DWORD;
use windows_sys::Win32::System::Services::CloseServiceHandle;
use windows_sys::Win32::System::Services::OpenSCManagerW;
use windows_sys::Win32::System::Services::OpenServiceW;
use windows_sys::Win32::System::Services::QueryServiceStatus;
use windows_sys::Win32::System::Services::SERVICE_QUERY_STATUS;
use windows_sys::Win32::System::Services::SERVICE_RUNNING;
use windows_sys::Win32::System::Services::SERVICE_STATUS;

/// ERROR_SERVICE_DOES_NOT_EXIST.
const NO_SUCH_SERVICE: u32 = 1060;
/// SC_MANAGER_CONNECT.
const MANAGER_CONNECT: u32 = 1;
/// How long after PunkBuster loaded to look: it installs its services as it starts.
const WAIT: Duration = Duration::from_secs(20);

/// After PunkBuster's client library loaded: its services and Windows' memory integrity, in one
/// line, once the services have had time to start.
pub(crate) fn log_soon() {
    let _ = std::thread::Builder::new().name("punkbuster-state".into()).spawn(|| {
        std::thread::sleep(WAIT);
        info!(
            "PunkBuster's services: PnkBstrA {}, PnkBstrB {}; Windows memory integrity {}",
            service("PnkBstrA"),
            service("PnkBstrB"),
            memory_integrity()
        );
    });
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// `name`'s service: running, stopped, not installed, or unknown.
fn service(name: &str) -> &'static str {
    unsafe {
        let manager = OpenSCManagerW(null(), null(), MANAGER_CONNECT);
        if manager.is_null() {
            return "unknown";
        }
        let service = OpenServiceW(manager, wide(name).as_ptr(), SERVICE_QUERY_STATUS);
        let said = if service.is_null() {
            if GetLastError() == NO_SUCH_SERVICE {
                "not installed"
            } else {
                "unknown"
            }
        } else {
            let mut status: SERVICE_STATUS = std::mem::zeroed();
            let said = if QueryServiceStatus(service, &mut status) == 0 {
                "unknown"
            } else if status.dwCurrentState == SERVICE_RUNNING {
                "running"
            } else {
                "stopped"
            };
            CloseServiceHandle(service);
            said
        };
        CloseServiceHandle(manager);
        said
    }
}

/// Whether Windows' memory integrity (hypervisor-enforced code integrity) is on, as its setting
/// says: on, off, or not set.
fn memory_integrity() -> &'static str {
    let mut data = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            wide(r"SYSTEM\CurrentControlSet\Control\DeviceGuard\Scenarios\HypervisorEnforcedCodeIntegrity").as_ptr(),
            wide("Enabled").as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&raw mut data).cast(),
            &mut size,
        )
    };
    match (status, data) {
        (0, 0) => "off",
        (0, _) => "on",
        _ => "not set",
    }
}
