//! Windows Firewall rules that let the game be reached by the players in its matches.
//!
//! The game hosts matches itself, so the first time it plays online Windows asks whether to allow
//! it; that prompt takes the focus from the fullscreen game, which can stay minimised and not draw
//! again. So setup adds inbound rules allowing the game's two exes UDP (all the game takes in:
//! its peer-to-peer traffic and the server's answers), asking Windows for permission (one UAC
//! prompt) only when they aren't there yet. A rule an earlier launcher added for every protocol
//! counts as not there, so it's replaced. A player who once dismissed Windows' prompt got rules
//! blocking the game, which win over any allowing; those, for exactly the game's exes, are taken
//! out too.
//!
//! The launcher gets a rule too, for UDP only: its connection test has the server send a packet
//! to a port the router forwards, which Windows would otherwise drop before the launcher saw it.
//! It's for the launcher where it is now, under one name, so a launcher that moved replaces it;
//! the test asks for it again then (`ensure_launcher`). Nothing else is changed.
//!
//! The rules are added by a PowerShell script run as administrator, with the paths written into
//! it in single quotes. PowerShell takes the typographic single quotes (U+2018 to U+201B) as
//! quotes too, so a path with one of those, a backtick or a control character is refused before
//! Windows is asked (see [`script`]), and every kind of single quote is doubled anyway.
//! PowerShell and `netsh` are started from Windows' system folder, never by their bare names.
//!
//! Windows Firewall may be off: turned off for every network, or its service stopped (another
//! firewall in its place). Rules can't be added then, and none are needed: nothing is asked or
//! added, and the launcher says it's off (see [`state`]). Another firewall is the player's to
//! set up.

use std::path::Path;
use std::path::PathBuf;

use crate::game::EXE_DX11;
use crate::game::EXE_DX9;

/// The rules' name, one per exe: `<RULE> (<exe>)`.
pub const RULE: &str = "Ghost Recon Future Soldier (Cross-Com)";
/// The launcher's rule, wherever it is.
pub const LAUNCHER_RULE: &str = "Cross-Com launcher (connection test)";

/// A rule to add: its name, the program it lets in to, and what it lets in (`UDP`, or `TCP`
/// for a hosted server's web side).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub name: String,
    pub program: PathBuf,
    pub protocol: &'static str,
}

/// The hosted server's rules' name: `<SERVER_RULE> (<protocol>)`.
pub const SERVER_RULE: &str = "Cross-Com server (hosted from the launcher)";

/// The rules for a server the launcher hosts, run from `program`: its web side (TCP: the online
/// config, HTTPS) and the game's sign-in and services (UDP).
#[must_use]
pub fn server_rules(program: &Path) -> Vec<Rule> {
    ["TCP", "UDP"]
        .into_iter()
        .map(|protocol| Rule {
            name: format!("{SERVER_RULE} ({protocol})"),
            program: program.to_path_buf(),
            protocol,
        })
        .collect()
}

/// The rules for the game's exes in `dir`.
#[must_use]
pub fn game_rules(dir: &Path) -> Vec<Rule> {
    programs(dir)
        .into_iter()
        .map(|program| Rule {
            name: rule_name(&program),
            program,
            protocol: "UDP",
        })
        .collect()
}

/// The launcher's rule, for the launcher where it is now.
#[must_use]
pub fn launcher_rule() -> Option<Rule> {
    let program = std::env::current_exe().ok()?;
    Some(Rule {
        name: LAUNCHER_RULE.into(),
        program,
        protocol: "UDP",
    })
}

/// The game's exes in `dir` that need a rule.
#[must_use]
pub fn programs(dir: &Path) -> Vec<PathBuf> {
    [EXE_DX11, EXE_DX9].iter().map(|exe| dir.join(exe)).filter(|p| p.is_file()).collect()
}

fn rule_name(program: &Path) -> String {
    let path = program.to_string_lossy();
    let exe = path.rsplit(['\\', '/']).next().unwrap_or_default();
    format!("{RULE} ({exe})")
}

/// `path` as Windows Firewall takes a program's path: backslashes only, no doubled ones, and no
/// `\\?\` prefix. Ubisoft Connect records its install folders with forward slashes and a
/// trailing one (`E:/Games/Tom Clancy's Ghost Recon Future Soldier/`); a rule for a path like
/// that is refused ("The application contains invalid characters"), by `netsh` too.
#[must_use]
pub fn windows_path(path: &str) -> String {
    let path = path.replace('/', "\\");
    // `\\?\C:\x` is `C:\x`; `\\?\UNC\server\share` is `\\server\share`.
    let path = match path.strip_prefix(r"\\?\") {
        Some(rest) => match rest.strip_prefix(r"UNC\") {
            Some(unc) => format!(r"\\{unc}"),
            None => rest.to_owned(),
        },
        None => path,
    };
    // A network path keeps the two it starts with; no other doubles stay.
    let (start, rest) = match path.strip_prefix(r"\\") {
        Some(rest) => (r"\\", rest),
        None => ("", path.as_str()),
    };
    let mut out = String::from(start);
    for part in rest.split('\\').filter(|part| !part.is_empty()) {
        if !out.is_empty() && !out.ends_with('\\') {
            out.push('\\');
        }
        out.push_str(part);
    }
    if out.ends_with(':') {
        // A drive on its own: `C:` is the folder the process is in on that drive; `C:\` is its root.
        out.push('\\');
    }
    out
}

/// The characters PowerShell takes as a single quote: `'` and the typographic ones.
const SINGLE_QUOTES: [char; 5] = ['\'', '\u{2018}', '\u{2019}', '\u{201A}', '\u{201B}'];

/// Whether `text` can go in the script in single quotes: not with a typographic single quote, a
/// backtick or a control character (the plain `'`, as in the game's own folder name, is fine:
/// it's doubled).
fn quotable(text: &str) -> Result<(), String> {
    match text.chars().find(|c| SINGLE_QUOTES[1..].contains(c) || *c == '`' || c.is_control()) {
        Some(c) => Err(format!(
            "the firewall rules can't be added for {text:?}: it has a character ({c:?}) that isn't safe to hand Windows; put it in a folder without one"
        )),
        None => Ok(()),
    }
}

/// `text` as a single-quoted PowerShell string: every kind of single quote doubled.
fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('\'');
    for c in text.chars() {
        if SINGLE_QUOTES.contains(&c) {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
    out
}

/// The PowerShell that adds `rules` (replacing ours by the same name, and Windows' blocking rules
/// for exactly these programs), each allowing UDP in. Refused when a path or name holds a
/// character that isn't safe in it (a typographic single quote, a backtick or a control
/// character).
///
/// The script runs elevated and hidden, so its output can't be read: its exit code is all the
/// launcher gets, and `1` says nothing. So it tells why in the file `report`: when the firewall
/// cmdlets fail (Windows' WMI broken or stripped, a rule Group Policy owns, a restricted
/// PowerShell), it adds the rules with `netsh` (at `netsh`) instead, which needs none of them;
/// only when that fails too does it write both reasons to `report` and end with 1. `netsh` can't
/// pick out Windows' blocking rules by their action, so that fallback leaves those be.
pub fn script(rules: &[Rule], netsh: &Path, report: &Path) -> Result<String, String> {
    let (netsh, report) = (netsh.to_string_lossy(), report.to_string_lossy());
    quotable(&netsh)?;
    quotable(&report)?;
    let mut lines = vec![
        "$ErrorActionPreference = 'Stop'".to_owned(),
        format!("$netsh = {}", quote(&netsh)),
        format!("$report = {}", quote(&report)),
        "try {".to_owned(),
    ];
    let mut fallback = Vec::new();
    for rule in rules {
        let program = windows_path(&rule.program.to_string_lossy());
        quotable(&program)?;
        quotable(&rule.name)?;
        let (path, name) = (quote(&program), quote(&rule.name));
        lines.push(format!("Get-NetFirewallRule -DisplayName {name} -ErrorAction SilentlyContinue | Remove-NetFirewallRule"));
        lines.push(format!(
            "Get-NetFirewallApplicationFilter -Program {path} -ErrorAction SilentlyContinue | Get-NetFirewallRule | Where-Object {{ $_.Direction -eq 'Inbound' -and $_.Action -eq 'Block' }} | Remove-NetFirewallRule"
        ));
        lines.push(format!(
            "New-NetFirewallRule -DisplayName {name} -Direction Inbound -Program {path} -Protocol {} -Action Allow -Profile Any | Out-Null",
            rule.protocol
        ));
        // `netsh` ends with 1 when there's no rule to delete: only the add counts.
        fallback.push(format!("& $netsh advfirewall firewall delete rule ('name=' + {name}) | Out-Null"));
        fallback.push(format!(
            "& $netsh advfirewall firewall add rule ('name=' + {name}) dir=in action=allow ('program=' + {path}) protocol={} profile=any | Out-Null",
            rule.protocol
        ));
        fallback.push("if ($LASTEXITCODE -ne 0) { throw ('netsh ended with ' + $LASTEXITCODE) }".to_owned());
    }
    lines.push("} catch {".to_owned());
    lines.push("$why = $_.Exception.Message".to_owned());
    lines.push("try {".to_owned());
    lines.extend(fallback);
    lines.push("} catch {".to_owned());
    lines.push("[IO.File]::WriteAllText($report, $why + ' | netsh: ' + $_.Exception.Message)".to_owned());
    lines.push("exit 1".to_owned());
    lines.push("}".to_owned());
    lines.push("}".to_owned());
    Ok(lines.join("\n"))
}

/// What the script wrote to its report, on one line and no longer than a message can be.
#[cfg_attr(not(windows), allow(dead_code))]
fn condense(report: &str) -> String {
    const MAX: usize = 300;
    let one_line = report.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() > MAX {
        let mut cut: String = one_line.chars().take(MAX).collect();
        cut.push('…');
        cut
    } else {
        one_line
    }
}

/// A new, empty file in the temp folder for the script to report in (it's elevated, and can't
/// hand its output back). `None` when none can be made: the script's reasons are then lost, as
/// they were.
#[cfg(windows)]
fn report_file() -> Option<PathBuf> {
    use std::time::SystemTime;
    use std::time::UNIX_EPOCH;
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let path = std::env::temp_dir().join(format!("crosscom-firewall-{}-{nanos}.txt", std::process::id()));
    std::fs::OpenOptions::new().write(true).create_new(true).open(&path).ok().map(|_| path)
}

/// Whether `netsh`'s verbose listing of a rule (`shown`) is a rule for `program`, for
/// `protocol` (an earlier launcher's, for every protocol, isn't). The field names are in
/// Windows' language; the values (the path, `UDP`) aren't.
#[cfg_attr(not(windows), allow(dead_code))]
fn shows_rule(shown: &str, program: &Path, protocol: &str) -> bool {
    let shown = shown.to_lowercase();
    let protocol = protocol.to_lowercase();
    shown.contains(&windows_path(&program.to_string_lossy()).to_lowercase()) && shown.lines().any(|line| line.split_whitespace().last().is_some_and(|value| value == protocol))
}

/// The script as PowerShell's `-EncodedCommand` takes it: UTF-16LE, base64.
#[cfg(any(windows, test))]
fn encoded(script: &str) -> String {
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64(&bytes)
}

#[cfg(any(windows, test))]
fn base64(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8) | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ABC[(n >> (18 - 6 * i)) as usize & 63]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// What became of the rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Already there for this folder.
    Present,
    Added,
    /// Windows Firewall is off (see [`state`]): there's nothing to add.
    Off(&'static str),
    /// The player said no to Windows' permission prompt.
    Declined,
    Failed(String),
}

/// Whether Windows Firewall filters this PC's connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wall {
    On,
    /// Off, and why, as the launcher says it.
    Off(&'static str),
}

/// What Windows Firewall does, from whether its service runs (`None`: not known) and whether
/// each of its profiles (domain, private, public) is on. Off when its service doesn't run (its
/// rules aren't applied, and can't be added), or when every profile is off. With one profile off
/// and another on, it may still filter the network the PC is on: taken for on.
#[must_use]
pub fn decide(service_running: Option<bool>, profiles_on: [bool; 3]) -> Wall {
    if service_running == Some(false) {
        Wall::Off("its service isn't running, so another firewall may be in its place")
    } else if profiles_on.iter().all(|on| !on) {
        Wall::Off("it's turned off for every network")
    } else {
        Wall::On
    }
}

/// What Windows Firewall does on this PC: its service, from Windows' service manager, and its
/// profiles, from the registry (Group Policy's settings over the local ones, as Windows takes
/// them; one set nowhere is on). Neither depends on Windows' language.
#[cfg(windows)]
#[must_use]
pub fn state() -> Wall {
    use winreg::enums::HKEY_LOCAL_MACHINE;
    use winreg::RegKey;
    const LOCAL: &str = r"SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy";
    const POLICY: &str = r"SOFTWARE\Policies\Microsoft\WindowsFirewall";
    // The profiles as the local settings and Group Policy name them.
    const PROFILES: [(&str, &str); 3] = [
        ("DomainProfile", "DomainProfile"),
        ("StandardProfile", "PrivateProfile"),
        ("PublicProfile", "PublicProfile"),
    ];
    let machine = RegKey::predef(HKEY_LOCAL_MACHINE);
    let enabled = |path: String| -> Option<bool> { machine.open_subkey(path).ok()?.get_value::<u32, _>("EnableFirewall").ok().map(|v| v != 0) };
    let profiles_on = PROFILES.map(|(local, policy)| enabled(format!("{POLICY}\\{policy}")).or_else(|| enabled(format!("{LOCAL}\\{local}"))).unwrap_or(true));
    decide(service_running(), profiles_on)
}

#[cfg(not(windows))]
#[must_use]
pub fn state() -> Wall {
    Wall::Off("there's no Windows Firewall")
}

/// Whether Windows Firewall's service (`mpssvc`) is running, if Windows says.
#[cfg(windows)]
fn service_running() -> Option<bool> {
    use windows_sys::Win32::System::Services::CloseServiceHandle;
    use windows_sys::Win32::System::Services::OpenSCManagerW;
    use windows_sys::Win32::System::Services::OpenServiceW;
    use windows_sys::Win32::System::Services::QueryServiceStatus;
    use windows_sys::Win32::System::Services::SC_MANAGER_CONNECT;
    use windows_sys::Win32::System::Services::SERVICE_QUERY_STATUS;
    use windows_sys::Win32::System::Services::SERVICE_RUNNING;
    use windows_sys::Win32::System::Services::SERVICE_STATUS;
    let name: Vec<u16> = "mpssvc".encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: handles opened here are closed here; `name` is NUL-terminated.
    unsafe {
        let manager = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if manager.is_null() {
            return None;
        }
        let service = OpenServiceW(manager, name.as_ptr(), SERVICE_QUERY_STATUS);
        let running = if service.is_null() {
            // No such service: no Windows Firewall to filter anything.
            Some(false)
        } else {
            let mut status: SERVICE_STATUS = std::mem::zeroed();
            let asked = QueryServiceStatus(service, &raw mut status);
            CloseServiceHandle(service);
            (asked != 0).then_some(status.dwCurrentState == SERVICE_RUNNING)
        };
        CloseServiceHandle(manager);
        running
    }
}

/// Whether each rule is there, for that very program (`netsh` needs no permission).
#[cfg(windows)]
fn present(rules: &[Rule]) -> bool {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let Ok(netsh) = crate::windows_dirs::system_program("netsh.exe") else {
        return false;
    };
    rules.iter().all(|rule| {
        let shown = std::process::Command::new(&netsh)
            .args(["advfirewall", "firewall", "show", "rule"])
            .arg(format!("name={}", rule.name))
            .arg("verbose")
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        let Ok(shown) = shown else { return false };
        shown.status.success() && shows_rule(&String::from_utf8_lossy(&shown.stdout), &rule.program, rule.protocol)
    })
}

/// Adds those of `rules` that aren't there, asking Windows for permission (one prompt) if any.
#[cfg(windows)]
fn ensure_rules(rules: &[Rule]) -> Outcome {
    if let Wall::Off(why) = state() {
        return Outcome::Off(why);
    }
    let missing: Vec<Rule> = rules.iter().filter(|r| !present(std::slice::from_ref(r))).cloned().collect();
    if missing.is_empty() {
        return Outcome::Present;
    }
    let netsh = match crate::windows_dirs::system_program("netsh.exe") {
        Ok(path) => path,
        Err(e) => return Outcome::Failed(e),
    };
    let report = report_file();
    // Refused before Windows is asked: a path that isn't safe in the script.
    let script = match script(&missing, &netsh, &report.clone().unwrap_or_else(|| std::env::temp_dir().join("crosscom-firewall.txt"))) {
        Ok(script) => script,
        Err(e) => {
            report.iter().for_each(|r| drop(std::fs::remove_file(r)));
            return Outcome::Failed(e);
        }
    };
    let powershell = match crate::windows_dirs::system_program(r"WindowsPowerShell\v1.0\powershell.exe") {
        Ok(path) => path,
        Err(e) => {
            report.iter().for_each(|r| drop(std::fs::remove_file(r)));
            return Outcome::Failed(e);
        }
    };
    let args = format!("-NoProfile -NonInteractive -WindowStyle Hidden -EncodedCommand {}", encoded(&script));
    let ran = elevated(&powershell, &args);
    let why = report
        .as_deref()
        .and_then(|r| std::fs::read_to_string(r).ok())
        .map(|text| condense(&text))
        .unwrap_or_default();
    report.iter().for_each(|r| drop(std::fs::remove_file(r)));
    match ran {
        Ok(0) if present(&missing) => Outcome::Added,
        Ok(0) => Outcome::Failed("PowerShell finished, but Windows doesn't list the rule".into()),
        Ok(code) if why.is_empty() => Outcome::Failed(format!("PowerShell ended with {code}, and left no reason")),
        Ok(code) => Outcome::Failed(format!("PowerShell ended with {code}: {why}")),
        Err(e) if e == "declined" => Outcome::Declined,
        Err(e) => Outcome::Failed(e),
    }
}

/// Makes sure the game's exes in `dir`, and this launcher, are allowed, asking Windows for
/// permission if they aren't.
#[cfg(windows)]
#[must_use]
pub fn ensure(dir: &Path) -> Outcome {
    let mut rules = game_rules(dir);
    if rules.is_empty() {
        return Outcome::Present;
    }
    rules.extend(launcher_rule());
    ensure_rules(&rules)
}

/// Whether [`ensure`] would ask Windows for permission: a rule for the game's exes in `dir`, or
/// for this launcher, isn't there. The launcher explains the prompt before it comes.
#[cfg(windows)]
#[must_use]
pub fn ensure_would_ask(dir: &Path) -> bool {
    if state() != Wall::On {
        return false;
    }
    let mut rules = game_rules(dir);
    if rules.is_empty() {
        return false;
    }
    rules.extend(launcher_rule());
    !present(&rules)
}

/// Whether Windows Firewall lets the game's exes in `dir` in (this launcher's own rule, for the
/// connection test, aside: it goes with where the launcher is).
#[cfg(windows)]
#[must_use]
pub fn game_allowed(dir: &Path) -> bool {
    present(&game_rules(dir))
}

/// Whether [`ensure_launcher`] would ask Windows for permission.
#[cfg(windows)]
#[must_use]
pub fn ensure_launcher_would_ask() -> bool {
    state() == Wall::On && !present(&launcher_rule().into_iter().collect::<Vec<_>>())
}

/// Makes sure this launcher is allowed (for the connection test), asking Windows if it isn't.
#[cfg(windows)]
#[must_use]
pub fn ensure_launcher() -> Outcome {
    ensure_rules(&launcher_rule().into_iter().collect::<Vec<_>>())
}

/// Makes sure the server the launcher hosts, at `program`, is let in, asking Windows if it isn't.
#[cfg(windows)]
#[must_use]
pub fn ensure_server(program: &Path) -> Outcome {
    ensure_rules(&server_rules(program))
}

/// Whether [`ensure_server`] would ask Windows for permission.
#[cfg(windows)]
#[must_use]
pub fn server_would_ask(program: &Path) -> bool {
    state() == Wall::On && !present(&server_rules(program))
}

#[cfg(not(windows))]
#[must_use]
pub fn ensure(_dir: &Path) -> Outcome {
    Outcome::Present
}

#[cfg(not(windows))]
#[must_use]
pub fn ensure_launcher() -> Outcome {
    Outcome::Present
}

#[cfg(not(windows))]
#[must_use]
pub fn ensure_server(_program: &Path) -> Outcome {
    Outcome::Present
}

#[cfg(not(windows))]
#[must_use]
pub fn server_would_ask(_program: &Path) -> bool {
    false
}

#[cfg(not(windows))]
#[must_use]
pub fn ensure_would_ask(_dir: &Path) -> bool {
    false
}

#[cfg(not(windows))]
#[must_use]
pub fn game_allowed(_dir: &Path) -> bool {
    true
}

#[cfg(not(windows))]
#[must_use]
pub fn ensure_launcher_would_ask() -> bool {
    false
}

/// Runs `file` with `args` as administrator (Windows' permission prompt), hidden, and waits for it.
#[cfg(windows)]
pub(crate) fn elevated(file: &Path, args: &str) -> Result<u32, String> {
    use std::os::windows::ffi::OsStrExt;

    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Foundation::ERROR_CANCELLED;
    use windows_sys::Win32::System::Threading::GetExitCodeProcess;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;
    use windows_sys::Win32::System::Threading::INFINITE;
    use windows_sys::Win32::UI::Shell::ShellExecuteExW;
    use windows_sys::Win32::UI::Shell::SEE_MASK_NOCLOSEPROCESS;
    use windows_sys::Win32::UI::Shell::SHELLEXECUTEINFOW;

    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let file: Vec<u16> = file.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let (verb, args) = (wide("runas"), wide(args));
    // SAFETY: a zeroed SHELLEXECUTEINFOW is valid (no handles, null strings).
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = u32::try_from(std::mem::size_of::<SHELLEXECUTEINFOW>()).unwrap_or(0);
    info.fMask = SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = args.as_ptr();
    info.nShow = 0; // SW_HIDE
                    // SAFETY: the strings outlive the call; the process handle is closed below.
    if unsafe { ShellExecuteExW(&raw mut info) } == 0 {
        let error = unsafe { GetLastError() };
        return Err(if error == ERROR_CANCELLED {
            "declined".into()
        } else {
            format!("couldn't ask Windows (error {error})")
        });
    }
    if info.hProcess.is_null() {
        return Err("Windows gave no process to wait for".into());
    }
    let mut code = 0u32;
    unsafe {
        WaitForSingleObject(info.hProcess, INFINITE);
        GetExitCodeProcess(info.hProcess, &raw mut code);
        CloseHandle(info.hProcess);
    }
    Ok(code)
}

#[cfg(test)]
mod tests {
    #[test]
    fn windows_firewall_is_off_when_its_service_stops_or_every_profile_is_off() {
        assert_eq!(decide(Some(true), [true, true, true]), Wall::On);
        assert_eq!(decide(None, [true, false, true]), Wall::On, "the service not known: by the profiles");
        assert_eq!(decide(Some(true), [false, true, false]), Wall::On, "one network still filtered");
        assert!(matches!(decide(Some(true), [false, false, false]), Wall::Off(_)));
        assert!(matches!(decide(None, [false, false, false]), Wall::Off(_)));
        assert!(matches!(decide(Some(false), [true, true, true]), Wall::Off(why) if why.contains("service")));
    }

    use super::*;

    const NETSH: &str = r"C:\Windows\System32\netsh.exe";
    const REPORT: &str = r"C:\Users\Kozak\AppData\Local\Temp\crosscom-firewall-1.txt";

    #[test]
    fn a_path_ubisoft_connect_recorded_is_given_to_windows_with_backslashes() {
        for (recorded, said) in [
            ("E:/Games/Tom Clancy's Ghost Recon Future Soldier/", r"E:\Games\Tom Clancy's Ghost Recon Future Soldier"),
            ("E:/Games//Future Soldier\\sub/", r"E:\Games\Future Soldier\sub"),
            (r"\\?\E:\Games\Future Soldier", r"E:\Games\Future Soldier"),
            (r"\\?\UNC\nas\games\Future Soldier", r"\\nas\games\Future Soldier"),
            (r"\\nas\games\Future Soldier", r"\\nas\games\Future Soldier"),
            (r"C:\Games\Future Soldier", r"C:\Games\Future Soldier"),
            ("D:/", r"D:\"),
        ] {
            assert_eq!(windows_path(recorded), said, "{recorded}");
            assert_eq!(windows_path(said), said, "already right: {said}");
        }
    }

    #[test]
    fn the_rule_for_a_game_in_a_folder_ubisoft_connect_recorded_names_the_exe_with_backslashes() {
        let program = PathBuf::from("E:/Games/Tom Clancy's Ghost Recon Future Soldier/").join("Future Soldier DX11.exe");
        let rule = Rule {
            name: rule_name(&program),
            program,
            protocol: "UDP",
        };
        let script = script(std::slice::from_ref(&rule), Path::new(NETSH), Path::new(REPORT)).unwrap();
        assert!(
            script.contains(r"-Program 'E:\Games\Tom Clancy''s Ghost Recon Future Soldier\Future Soldier DX11.exe'"),
            "{script}"
        );
        assert!(
            script.contains(r"('program=' + 'E:\Games\Tom Clancy''s Ghost Recon Future Soldier\Future Soldier DX11.exe')"),
            "{script}"
        );
        assert!(!script.contains("E:/"), "{script}");
        // The listing netsh gives back has backslashes, and counts as this rule's.
        let shown = "Rule Name: x\nProgram: E:\\Games\\Tom Clancy's Ghost Recon Future Soldier\\Future Soldier DX11.exe\nProtocol: UDP";
        assert!(shows_rule(shown, &rule.program, "UDP"));
    }

    #[test]
    fn when_the_cmdlets_fail_netsh_adds_the_rules_and_only_then_the_script_says_why() {
        let program = PathBuf::from(r"C:\Games\Tom Clancy's Ghost Recon Future Soldier\Future Soldier DX11.exe");
        let rule = Rule {
            name: rule_name(&program),
            program,
            protocol: "UDP",
        };
        let script = script(std::slice::from_ref(&rule), Path::new(NETSH), Path::new(REPORT)).unwrap();
        let (cmdlets, rest) = script.split_once("} catch {").expect("a catch");
        assert!(cmdlets.contains("try {") && cmdlets.contains("New-NetFirewallRule"));
        assert!(!rest.contains("New-NetFirewallRule"), "the fallback doesn't use the cmdlets");
        assert!(script.contains(r"$netsh = 'C:\Windows\System32\netsh.exe'"), "{script}");
        assert!(
            script.contains("delete rule ('name=' + 'Ghost Recon Future Soldier (Cross-Com) (Future Soldier DX11.exe)')"),
            "{script}"
        );
        assert!(
            script.contains(r"add rule ('name=' + 'Ghost Recon Future Soldier (Cross-Com) (Future Soldier DX11.exe)') dir=in action=allow ('program=' + 'C:\Games\Tom Clancy''s Ghost Recon Future Soldier\Future Soldier DX11.exe') protocol=UDP profile=any"),
            "{script}"
        );
        // Both failing: why, in the report, and the exit code 1 the launcher sees.
        assert!(script.contains("WriteAllText($report, $why + ' | netsh: ' + $_.Exception.Message)"), "{script}");
        assert!(script.trim_end().ends_with("exit 1\n}\n}"), "{script}");
        assert!(script.contains(r"$report = 'C:\Users\Kozak\AppData\Local\Temp\crosscom-firewall-1.txt'"));
        // Braces balance, so the script parses.
        assert_eq!(script.matches('{').count(), script.matches('}').count(), "{script}");
    }

    #[test]
    fn the_scripts_report_goes_in_the_message_on_one_line_and_short() {
        assert_eq!(
            condense("Invalid namespace \r\n  ROOT/StandardCimv2 | netsh: netsh ended with 1\r\n"),
            "Invalid namespace ROOT/StandardCimv2 | netsh: netsh ended with 1"
        );
        assert_eq!(condense(""), "");
        let long = "é".repeat(500);
        let short = condense(&long);
        assert_eq!(short.chars().count(), 301);
        assert!(short.ends_with('…'));
    }

    #[test]
    fn a_report_or_netsh_path_that_isnt_safe_is_refused_too() {
        let rule = Rule {
            name: RULE.into(),
            program: PathBuf::from(r"C:\Games\a.exe"),
            protocol: "UDP",
        };
        assert!(script(std::slice::from_ref(&rule), Path::new(NETSH), Path::new("C:\\Temp\\x\u{2019}.txt")).is_err());
        assert!(script(std::slice::from_ref(&rule), Path::new("C:\\Win`dows\\netsh.exe"), Path::new(REPORT)).is_err());
    }

    #[test]
    fn the_script_quotes_the_games_folder() {
        let program = PathBuf::from(r"C:\Games\Tom Clancy's Ghost Recon Future Soldier\Future Soldier DX11.exe");
        let rule = Rule {
            name: rule_name(&program),
            program,
            protocol: "UDP",
        };
        let script = script(std::slice::from_ref(&rule), Path::new(NETSH), Path::new(REPORT)).unwrap();
        assert!(script.contains(r"-Program 'C:\Games\Tom Clancy''s Ghost Recon Future Soldier\Future Soldier DX11.exe'"));
        assert!(script.contains("-DisplayName 'Ghost Recon Future Soldier (Cross-Com) (Future Soldier DX11.exe)'"));
        assert!(script.contains("-Direction Inbound"));
        // Only blocking rules for exactly this program are taken out.
        assert!(script.contains("$_.Action -eq 'Block'"));
        assert!(script.contains("-Protocol UDP -Action Allow"), "the game: UDP only");
    }

    #[test]
    fn paths_powershell_could_read_as_code_are_refused_before_asking() {
        let rule = |path: &str| Rule {
            name: RULE.into(),
            program: PathBuf::from(path),
            protocol: "UDP",
        };
        // U+2018 to U+201B end a single-quoted string in PowerShell as ' does.
        for bad in [
            "C:\\Games\\x\u{2018}; calc; \u{2018}\\a.exe",
            "C:\\Games\\x\u{2019}; calc\\a.exe",
            "C:\\Games\\x\u{201A}\\a.exe",
            "C:\\Games\\x\u{201B}\\a.exe",
            "C:\\Games\\x`n\\a.exe",
            "C:\\Games\\x\n; calc\\a.exe",
            "C:\\Games\\x\r\\a.exe",
            "C:\\Games\\x\u{0}\\a.exe",
            "C:\\Games\\x\u{85}\\a.exe",
        ] {
            let e = script(&[rule(bad)], Path::new(NETSH), Path::new(REPORT)).expect_err(bad);
            assert!(e.contains("can't be added"), "{e}");
        }
        // The plain ' is fine (the game's own folder has one): doubled.
        assert!(script(&[rule(r"C:\Games\Tom Clancy's\a.exe")], Path::new(NETSH), Path::new(REPORT))
            .unwrap()
            .contains(r"'C:\Games\Tom Clancy''s\a.exe'"));
        // Should a typographic one ever get through, it's doubled as well.
        assert_eq!(
            quote("a\u{2018}b\u{2019}c'd\u{201A}e\u{201B}"),
            "'a\u{2018}\u{2018}b\u{2019}\u{2019}c''d\u{201A}\u{201A}e\u{201B}\u{201B}'"
        );
    }

    #[test]
    fn only_a_udp_rule_for_that_program_is_there() {
        let program = PathBuf::from(r"C:\Games\GRFS\Future Soldier DX11.exe");
        let shown = |protocol: &str| {
            format!("Rule Name:                            x\r\nEnabled:                              Yes\r\nProtocol:                             {protocol}\r\nProgram:                              C:\\Games\\GRFS\\Future Soldier DX11.exe\r\n")
        };
        assert!(shows_rule(&shown("UDP"), &program, "UDP"));
        assert!(!shows_rule(&shown("Any"), &program, "UDP"), "an earlier launcher's rule: replaced");
        assert!(!shows_rule(&shown("UDP"), Path::new(r"C:\Other\Future Soldier DX11.exe"), "UDP"), "another folder's");
        // Windows in another language names the fields its own way.
        assert!(shows_rule("Protokoll:   UDP\nProgramm:  c:\\games\\grfs\\future soldier dx11.exe\n", &program, "UDP"));
    }

    #[test]
    fn the_launchers_rule_is_for_udp_under_one_name() {
        let rule = Rule {
            name: LAUNCHER_RULE.into(),
            program: PathBuf::from(r"C:\Users\Kozak\Downloads\crosscom-launcher.exe"),
            protocol: "UDP",
        };
        let script = script(std::slice::from_ref(&rule), Path::new(NETSH), Path::new(REPORT)).unwrap();
        assert!(
            script.contains("Get-NetFirewallRule -DisplayName 'Cross-Com launcher (connection test)' -ErrorAction SilentlyContinue | Remove-NetFirewallRule"),
            "{script}"
        );
        assert!(
            script.contains(r"-Program 'C:\Users\Kozak\Downloads\crosscom-launcher.exe' -Protocol UDP -Action Allow"),
            "{script}"
        );
    }

    #[test]
    fn the_hosted_server_gets_tcp_and_udp() {
        let program = Path::new(r"C:\Users\Kozak\AppData\Roaming\Cross-Com\Server\crosscom-server.exe");
        let rules = server_rules(program);
        assert_eq!(rules.iter().map(|r| r.protocol).collect::<Vec<_>>(), ["TCP", "UDP"]);
        let script = script(&rules, Path::new(NETSH), Path::new(REPORT)).unwrap();
        assert!(script.contains("crosscom-server.exe' -Protocol TCP -Action Allow"), "{script}");
        assert!(script.contains("crosscom-server.exe' -Protocol UDP -Action Allow"), "{script}");
        assert!(shows_rule(
            "Protocol: TCP\nProgram: c:\\users\\kozak\\appdata\\roaming\\cross-com\\server\\crosscom-server.exe",
            program,
            "TCP"
        ));
        assert!(!shows_rule(
            "Protocol: UDP\nProgram: c:\\users\\kozak\\appdata\\roaming\\cross-com\\server\\crosscom-server.exe",
            program,
            "TCP"
        ));
    }

    #[test]
    fn base64_as_powershell_reads_it() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        // "a" in UTF-16LE.
        assert_eq!(encoded("a"), "YQA=");
    }

    #[test]
    fn only_the_exes_that_are_there() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(EXE_DX11), b"").unwrap();
        assert_eq!(programs(dir.path()), vec![dir.path().join(EXE_DX11)]);
    }
}
