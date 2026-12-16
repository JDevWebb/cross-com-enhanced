//! Progress from another server: the player's statistics as the game holds them while it plays
//! there, found in the game's memory, to bring into their account on a Cross-Com server.
//!
//! The game reads its statistics as its menus load (its PlayerStatistics protocol, 108), and
//! its statistics service keeps what it read in tables of its own for as long as it runs: per
//! player, a vector of rows, each with its board, a vector of keys and a vector of values (a
//! column and a typed value). Each of those vectors carries its name inline,
//! `Vector(VT_Statistic)`, so they're found by it: a vector of rows is one whose every element
//! has its two vectors' names where a row has them, and reads as one.
//!
//! The game reads other players' numbers too (friends', for challenges): the player's own are the
//! ones with the career boards (1 to 3), which the game reads for its own player only.

use std::collections::BTreeMap;

pub use crosscom_identity::import::Row;

/// The career boards: the header, the characters, their loadouts.
const CAREER: [u8; 3] = [1, 2, 3];
/// The challenges' numbers: about friends, not brought over.
const CHALLENGES: u8 = 18;
/// Limits on what's read as a table: far above a real one, low enough that noise doesn't pass.
const MAX_ROWS: u32 = 8192;
const MAX_KEYS: u32 = 16;
const MAX_COLUMNS: u32 = 64;
const MAX_TEXT: usize = 1024;

/// One table's rows: (player, row).
pub type Table = Vec<(u32, Row)>;

/// A value's place: (player, type, board, keys, column).
type Key = (u32, u8, u8, Vec<u32>, u8);

/// What's been found so far, newest values kept: (player, type, board, keys, column) → value.
#[derive(Debug, Default, Clone)]
pub struct Collected {
    values: BTreeMap<Key, Vec<u8>>,
    /// Tables read, over every look.
    pub tables: usize,
}

/// A Career character, as the player sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Character {
    pub slot: u32,
    pub class: i32,
    pub level: i32,
    pub experience: i32,
}

impl Collected {
    pub fn add(&mut self, tables: Vec<Table>) {
        for table in tables {
            self.tables += 1;
            for (player, row) in table {
                self.values.insert((player, row.kind, row.board, row.keys, row.column), row.value);
            }
        }
    }

    /// The player whose statistics these are: the one with career rows (the game reads those for
    /// its own player only), the one with the most if there were ever two.
    #[must_use]
    pub fn player(&self) -> Option<u32> {
        let mut counts: BTreeMap<u32, usize> = BTreeMap::new();
        for (player, _, board, ..) in self.values.keys() {
            if CAREER.contains(board) {
                *counts.entry(*player).or_default() += 1;
            }
        }
        counts.into_iter().max_by_key(|(_, n)| *n).map(|(p, _)| p)
    }

    /// The player's own rows to bring over: everything of theirs but the challenges' numbers.
    #[must_use]
    pub fn rows(&self) -> Vec<Row> {
        let Some(me) = self.player() else { return Vec::new() };
        self.values
            .iter()
            .filter(|((player, _, board, ..), _)| *player == me && *board != CHALLENGES)
            .map(|((_, kind, board, keys, column), value)| Row {
                kind: *kind,
                board: *board,
                keys: keys.clone(),
                column: *column,
                value: value.clone(),
            })
            .filter(Row::valid)
            .collect()
    }

    /// The player's Career characters (board 2: experience, class, level), the ones made.
    #[must_use]
    pub fn characters(&self) -> Vec<Character> {
        let Some(me) = self.player() else { return Vec::new() };
        let int = |slot: u32, column: u8| {
            self.values
                .get(&(me, 1, 2, vec![slot], column))
                .and_then(|v| v.get(..4)?.try_into().ok())
                .map_or(0, i32::from_le_bytes)
        };
        let slots: std::collections::BTreeSet<u32> = self
            .values
            .keys()
            .filter(|(p, kind, board, keys, _)| *p == me && *kind == 1 && *board == 2 && keys.len() == 1)
            .map(|(.., keys, _)| keys[0])
            .collect();
        slots
            .into_iter()
            .map(|slot| Character {
                slot,
                experience: int(slot, 1),
                class: int(slot, 3),
                level: int(slot, 4),
            })
            .filter(|c| c.experience > 0 || c.level > 0)
            .collect()
    }
}

/// The game's process, if it's running: the exe the game itself runs as (DX11 or DX9), not the
/// short-lived one it's started through.
#[must_use]
pub fn game_process() -> Option<u32> {
    platform::game_process()
}

/// Looks through the game's memory (process `pid`) once: the tables found.
///
/// # Errors
/// The game's memory couldn't be read (on Linux, a game the launcher didn't start may need
/// `ptrace` allowed: `kernel.yama.ptrace_scope` 0).
pub fn look(pid: u32) -> Result<Vec<Table>, String> {
    let process = platform::Process::open(pid)?;
    let mut vectors = Vec::new();
    let finder = memchr::memmem::Finder::new(VECTOR_NAME);
    process.each_region(&mut |base, buf| {
        for at in finder.find_iter(buf) {
            if let Some(v) = (base + at as u64).checked_sub(VECTOR_NAME_AT as u64).and_then(|v| u32::try_from(v).ok()) {
                vectors.push(v);
            }
        }
    });
    vectors.sort_unstable();
    vectors.dedup();
    Ok(tables(&process, &vectors))
}

/// The name every one of the statistics' vectors carries, and where in a vector it is (after its
/// data pointer, capacity, size and growth).
const VECTOR_NAME: &[u8] = b"Vector(VT_Statistic)\0";
const VECTOR_NAME_AT: usize = 0x10;
/// A vector: its data, capacity and size (u32 each), then the rest.
const VECTOR_SIZE: usize = 0x90;
/// A player: something, their id, then their vector of rows.
const PLAYER_ID_BEFORE_ROWS: u32 = 4;
/// A row: its board (u32), its keys' vector, its values' vector.
const ROW_SIZE: usize = 0x124;
const ROW_KEYS: usize = 4;
const ROW_VALUES: usize = ROW_KEYS + VECTOR_SIZE;
/// A value: its column (u32), then a variant: its type (u32) at 8, its value at 0x10.
const VALUE_SIZE: usize = 0x18;

/// Reading another process's memory.
pub trait Memory {
    /// `len` bytes at `at`, if they're all readable.
    fn read(&self, at: u32, len: usize) -> Option<Vec<u8>>;
}

fn u32_at(buf: &[u8], at: usize) -> u32 {
    buf.get(at..at + 4).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// A vector's data pointer and size, if it's one (its size within its capacity and `max`).
fn vector(buf: &[u8], at: usize, max: u32) -> Option<(u32, u32)> {
    let (data, capacity, size) = (u32_at(buf, at), u32_at(buf, at + 4), u32_at(buf, at + 8));
    let named = buf.get(at + VECTOR_NAME_AT..)?.starts_with(VECTOR_NAME);
    (named && size <= capacity && size <= max && (size == 0 || data != 0)).then_some((data, size))
}

/// The rows of the vectors at `vectors` that are vectors of rows, with their players.
pub fn tables(mem: &dyn Memory, vectors: &[u32]) -> Vec<Table> {
    let mut found = Vec::new();
    for &at in vectors {
        let Some(header) = mem.read(at, VECTOR_SIZE) else { continue };
        let Some((data, size)) = vector(&header, 0, MAX_ROWS).filter(|(_, size)| *size > 0) else {
            continue;
        };
        let Some(rows) = mem.read(data, size as usize * ROW_SIZE) else { continue };
        let Some(player) = at
            .checked_sub(PLAYER_ID_BEFORE_ROWS)
            .and_then(|p| mem.read(p, 4))
            .map(|b| u32_at(&b, 0))
            .filter(|p| *p != 0)
        else {
            continue;
        };
        let read: Option<Vec<Vec<Row>>> = rows.chunks_exact(ROW_SIZE).map(|row| table_row(mem, row)).collect();
        if let Some(read) = read {
            let table: Table = read.into_iter().flatten().map(|row| (player, row)).collect();
            if !table.is_empty() {
                found.push(table);
            }
        }
    }
    found
}

/// A row's values, one [`Row`] each, if it reads as a row.
fn table_row(mem: &dyn Memory, row: &[u8]) -> Option<Vec<Row>> {
    let board = u8::try_from(u32_at(row, 0)).ok()?;
    let (keys_at, keys) = vector(row, ROW_KEYS, MAX_KEYS)?;
    let (values_at, values) = vector(row, ROW_VALUES, MAX_COLUMNS)?;
    let keys: Vec<u32> = if keys == 0 {
        Vec::new()
    } else {
        mem.read(keys_at, keys as usize * 4)?.chunks_exact(4).map(|k| u32_at(k, 0)).collect()
    };
    if values == 0 {
        return Some(Vec::new());
    }
    let values = mem.read(values_at, values as usize * VALUE_SIZE)?;
    let mut out = Vec::new();
    for value in values.chunks_exact(VALUE_SIZE) {
        let column = u8::try_from(u32_at(value, 0)).ok()?;
        let (kind, value) = match u32_at(value, 8) {
            1 => (1, value[0x10..0x14].to_vec()),
            2 => (2, value[0x10..0x18].to_vec()),
            3 => (3, value[0x10..0x14].to_vec()),
            5 => (4, text(mem, u32_at(value, 0x10))?),
            6 => (5, blob(mem, u32_at(value, 0x10), u32_at(value, 0x14))?),
            // Nothing (a column not read), or a type the protocol doesn't have.
            _ => continue,
        };
        out.push(Row {
            kind,
            board,
            keys: keys.clone(),
            column,
            value,
        });
    }
    Some(out)
}

/// The string at `at` (ending in a nul), as the protocol has it: its u16 length with the nul,
/// then it with the nul; an empty one is just the length 0.
fn text(mem: &dyn Memory, at: u32) -> Option<Vec<u8>> {
    if at == 0 {
        return Some(vec![0, 0]);
    }
    // A page at a time, so a short string at the end of what's readable is still read.
    let mut bytes = Vec::new();
    let mut next = at;
    while bytes.len() <= MAX_TEXT {
        let len = 0x1000 - (next & 0xfff) as usize;
        let page = mem.read(next, len)?;
        if let Some(end) = page.iter().position(|b| *b == 0) {
            bytes.extend_from_slice(&page[..end]);
            if bytes.is_empty() {
                return Some(vec![0, 0]);
            }
            let len = u16::try_from(bytes.len() + 1).ok()?;
            let mut out = len.to_le_bytes().to_vec();
            out.extend_from_slice(&bytes);
            out.push(0);
            return (out.len() - 2 <= MAX_TEXT).then_some(out);
        }
        bytes.extend_from_slice(&page);
        next = next.checked_add(u32::try_from(len).ok()?)?;
    }
    None
}

/// The `len` bytes at `at`, as the protocol has them: their u16 length, then them.
fn blob(mem: &dyn Memory, at: u32, len: u32) -> Option<Vec<u8>> {
    let len = usize::try_from(len).ok().filter(|n| *n <= MAX_TEXT)?;
    let mut out = u16::try_from(len).ok()?.to_le_bytes().to_vec();
    if len > 0 {
        out.extend(mem.read(at, len)?);
    }
    Some(out)
}

#[cfg(windows)]
mod platform {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::CreateToolhelp32Snapshot;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::Process32FirstW;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::Process32NextW;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::PROCESSENTRY32W;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::TH32CS_SNAPPROCESS;
    use windows_sys::Win32::System::Memory::VirtualQueryEx;
    use windows_sys::Win32::System::Memory::MEMORY_BASIC_INFORMATION;
    use windows_sys::Win32::System::Memory::MEM_COMMIT;
    use windows_sys::Win32::System::Memory::MEM_PRIVATE;
    use windows_sys::Win32::System::Memory::PAGE_EXECUTE_READWRITE;
    use windows_sys::Win32::System::Memory::PAGE_GUARD;
    use windows_sys::Win32::System::Memory::PAGE_READWRITE;
    use windows_sys::Win32::System::Threading::OpenProcess;
    use windows_sys::Win32::System::Threading::PROCESS_QUERY_INFORMATION;
    use windows_sys::Win32::System::Threading::PROCESS_VM_READ;

    pub fn game_process() -> Option<u32> {
        // SAFETY: a snapshot of the processes, walked with a structure of the size it says, and
        // closed.
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap.is_null() || snap as isize == -1 {
                return None;
            }
            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dwSize = u32::try_from(std::mem::size_of::<PROCESSENTRY32W>()).unwrap_or(0);
            let mut found = None;
            let mut more = Process32FirstW(snap, &raw mut entry) != 0;
            while more {
                let len = entry.szExeFile.iter().position(|c| *c == 0).unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                if super::is_game_exe(&name) {
                    found = Some(entry.th32ProcessID);
                    break;
                }
                more = Process32NextW(snap, &raw mut entry) != 0;
            }
            CloseHandle(snap);
            found
        }
    }

    /// The game, opened for reading only.
    pub struct Process(HANDLE);

    impl Process {
        pub fn open(pid: u32) -> Result<Self, String> {
            // SAFETY: opening a process for reading; the handle is checked and closed on drop.
            let handle = unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid) };
            if handle.is_null() {
                // SAFETY: no arguments.
                return Err(format!("couldn't open the game to read it (error {})", unsafe {
                    windows_sys::Win32::Foundation::GetLastError()
                }));
            }
            Ok(Self(handle))
        }

        /// Each of the game's heaps (private, read-write memory: not its code, or files mapped
        /// in), in chunks, with where each starts.
        pub fn each_region(&self, f: &mut dyn FnMut(u64, &[u8])) {
            let mut buf = vec![0u8; super::CHUNK];
            let mut at: usize = 0;
            // The game is 32-bit: its memory is below 4 GB.
            while at < 0x1_0000_0000 {
                // SAFETY: a structure of the size given.
                let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
                // SAFETY: as above, for the handle opened.
                if unsafe { VirtualQueryEx(self.0, at as *const _, &raw mut info, std::mem::size_of::<MEMORY_BASIC_INFORMATION>()) } == 0 {
                    break;
                }
                let (base, size) = (info.BaseAddress as usize, info.RegionSize);
                if size == 0 {
                    break;
                }
                let readable =
                    info.State == MEM_COMMIT && info.Type == MEM_PRIVATE && info.Protect & (PAGE_READWRITE | PAGE_EXECUTE_READWRITE) != 0 && info.Protect & PAGE_GUARD == 0;
                if readable {
                    // In chunks into one buffer, each overlapping the last.
                    let mut offset = 0;
                    while offset < size {
                        let len = (size - offset).min(super::CHUNK);
                        let mut read = 0usize;
                        // SAFETY: into a buffer at least `len` long. A chunk partly read gives
                        // what it could.
                        unsafe { ReadProcessMemory(self.0, (base + offset) as *const _, buf.as_mut_ptr().cast(), len, &raw mut read) };
                        if read > 0 {
                            f((base + offset) as u64, &buf[..read]);
                        }
                        if offset + len >= size {
                            break;
                        }
                        offset += len - super::OVERLAP;
                    }
                }
                at = base + size;
            }
        }
    }

    impl super::Memory for Process {
        fn read(&self, at: u32, len: usize) -> Option<Vec<u8>> {
            let mut buf = vec![0u8; len];
            let mut read = 0usize;
            // SAFETY: into a buffer `len` long.
            let ok = unsafe { ReadProcessMemory(self.0, at as usize as *const _, buf.as_mut_ptr().cast(), len, &raw mut read) } != 0;
            (ok && read == len).then_some(buf)
        }
    }

    impl Drop for Process {
        fn drop(&mut self) {
            // SAFETY: the handle opened, closed once.
            unsafe { CloseHandle(self.0) };
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::os::unix::fs::FileExt;

    /// Under Wine: the process whose command line starts with the game's exe.
    pub fn game_process() -> Option<u32> {
        std::fs::read_dir("/proc").ok()?.flatten().find_map(|entry| {
            let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
            let cmdline = std::fs::read(entry.path().join("cmdline")).ok()?;
            let first = cmdline.split(|b| *b == 0).next()?;
            let first = String::from_utf8_lossy(first);
            let exe = first.rsplit(['\\', '/']).next()?;
            super::is_game_exe(exe).then_some(pid)
        })
    }

    pub struct Process {
        pid: u32,
        mem: std::fs::File,
    }

    impl Process {
        pub fn open(pid: u32) -> Result<Self, String> {
            let mem = std::fs::File::open(format!("/proc/{pid}/mem")).map_err(|e| format!("couldn't read the game's memory: {e}"))?;
            Ok(Self { pid, mem })
        }

        /// Each readable region of the 32-bit game's memory, in chunks, with where each starts.
        pub fn each_region(&self, f: &mut dyn FnMut(u64, &[u8])) {
            let Ok(maps) = std::fs::read_to_string(format!("/proc/{}/maps", self.pid)) else {
                return;
            };
            let mut buf = vec![0u8; super::CHUNK];
            for line in maps.lines() {
                let mut parts = line.split_whitespace();
                let (Some(range), Some(perms)) = (parts.next(), parts.next()) else { continue };
                let Some((start, end)) = range.split_once('-') else { continue };
                let (Ok(start), Ok(end)) = (u64::from_str_radix(start, 16), u64::from_str_radix(end, 16)) else {
                    continue;
                };
                if !perms.starts_with('r') || start >= 0x1_0000_0000 {
                    continue;
                }
                let Ok(size) = usize::try_from(end - start) else { continue };
                let mut offset = 0;
                while offset < size {
                    let len = (size - offset).min(super::CHUNK);
                    if self.mem.read_exact_at(&mut buf[..len], start + offset as u64).is_ok() {
                        f(start + offset as u64, &buf[..len]);
                    }
                    if offset + len >= size {
                        break;
                    }
                    offset += len - super::OVERLAP;
                }
            }
        }
    }

    impl super::Memory for Process {
        fn read(&self, at: u32, len: usize) -> Option<Vec<u8>> {
            let mut buf = vec![0u8; len];
            self.mem.read_exact_at(&mut buf, u64::from(at)).ok()?;
            Some(buf)
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod platform {
    pub fn game_process() -> Option<u32> {
        None
    }

    pub struct Process;

    impl Process {
        pub fn open(_pid: u32) -> Result<Self, String> {
            Err("reading the game's memory isn't done on this system".into())
        }

        pub fn each_region(&self, _f: &mut dyn FnMut(u64, &[u8])) {}
    }

    impl super::Memory for Process {
        fn read(&self, _at: u32, _len: usize) -> Option<Vec<u8>> {
            None
        }
    }
}

/// The game's memory is read in chunks this big, each overlapping the one before by more than a
/// vector's name, so a name across two chunks is still found.
const CHUNK: usize = 4 * 1024 * 1024;
const OVERLAP: usize = 4096;

/// What's kept on this PC of progress found in the game, before it's sent: the server and account
/// it's for, when, the Career characters (to read), and every row as the server is sent them
/// (`crosscom_identity::import::encode`, in hex), so it can be sent again.
#[must_use]
pub fn backup(server: &str, account: &str, time: i64, rows: &[Row]) -> serde_json::Value {
    let mut collected = Collected::default();
    collected.add(vec![rows.iter().map(|r| (0, r.clone())).collect()]);
    let characters: Vec<serde_json::Value> = collected
        .characters()
        .iter()
        .map(|c| serde_json::json!({ "slot": c.slot, "class": c.class, "level": c.level, "experience": c.experience }))
        .collect();
    let hex: String = crosscom_identity::import::encode(rows).iter().map(|b| format!("{b:02x}")).collect();
    serde_json::json!({
        "what": BACKUP_WHAT,
        "server": server,
        "account": account,
        "time": time,
        "characters": characters,
        "count": rows.len(),
        "rows": hex,
    })
}

/// What a [`backup`] says it is.
const BACKUP_WHAT: &str = "Cross-Com progress found in the game";

/// The rows a [`backup`] holds.
pub fn from_backup(text: &str) -> Result<Vec<Row>, String> {
    let value: serde_json::Value = serde_json::from_str(text).map_err(|e| format!("not a progress backup: {e}"))?;
    if value["what"] != BACKUP_WHAT {
        return Err("not a progress backup".into());
    }
    let hex = value["rows"].as_str().ok_or("a progress backup without its rows")?;
    let bytes: Option<Vec<u8>> = (0..hex.len()).step_by(2).map(|i| hex.get(i..i + 2).and_then(|b| u8::from_str_radix(b, 16).ok())).collect();
    let rows = bytes.and_then(|b| crosscom_identity::import::decode(&b)).ok_or("a progress backup whose rows don't read")?;
    if value["count"].as_u64() != Some(rows.len() as u64) {
        return Err("a progress backup that's lost rows".into());
    }
    Ok(rows)
}

/// Whether `name` is the exe the game runs as.
pub(crate) fn is_game_exe(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name == crate::game::EXE_DX11.to_ascii_lowercase() || name == crate::game::EXE_DX9.to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int(board: u8, keys: Vec<u32>, column: u8, value: i32) -> Row {
        Row {
            kind: 1,
            board,
            keys,
            column,
            value: value.to_le_bytes().to_vec(),
        }
    }

    /// What the game held of its own player's career (slot 0: XP 412337, class 23, level 5).
    fn profile() -> Table {
        let me = 0x10_0000;
        let mut rows = vec![int(1, vec![], 1, 3), int(3, vec![0, 0], 1, 17), int(10, vec![2], 1, 987_653)];
        for (column, value) in [(1, 412_337), (2, 32768), (3, 23), (4, 5), (5, 4)] {
            rows.push(int(2, vec![0], column, value));
        }
        for (column, value) in [(1, 0), (3, 26), (4, 0)] {
            rows.push(int(2, vec![1], column, value));
        }
        rows.into_iter().map(|r| (me, r)).collect()
    }

    #[test]
    fn keeps_the_players_own_career_and_leaves_friends_and_challenges() {
        let mut collected = Collected::default();
        collected.add(vec![profile()]);
        // A friend's challenge numbers, and the player's own.
        collected.add(vec![vec![(0x10_0009, int(18, vec![1], 1, 50)), (0x10_0000, int(18, vec![1], 1, 7))]]);
        assert_eq!(collected.player(), Some(0x10_0000));
        let rows = collected.rows();
        assert!(rows.iter().all(|r| r.board != 18));
        assert!(rows.contains(&int(2, vec![0], 1, 412_337)));
        assert!(rows.contains(&int(10, vec![2], 1, 987_653)));
        assert_eq!(rows.len(), profile().len());
        assert_eq!(
            collected.characters(),
            vec![Character {
                slot: 0,
                class: 23,
                level: 5,
                experience: 412_337
            }]
        );
    }

    /// Memory for a test: pieces at their addresses.
    #[derive(Default)]
    struct Fake(Vec<(u32, Vec<u8>)>);

    impl Memory for Fake {
        fn read(&self, at: u32, len: usize) -> Option<Vec<u8>> {
            self.0.iter().find_map(|(start, bytes)| {
                let from = usize::try_from(at.checked_sub(*start)?).ok()?;
                bytes.get(from..from + len).map(<[u8]>::to_vec)
            })
        }
    }

    /// A vector's 0x90 bytes: data, capacity, size, growth, name.
    fn vector_bytes(data: u32, size: u32) -> Vec<u8> {
        let mut out = Vec::new();
        for word in [data, size, size, 1] {
            out.extend_from_slice(&word.to_le_bytes());
        }
        out.extend_from_slice(VECTOR_NAME);
        out.resize(VECTOR_SIZE, 0);
        out
    }

    /// A value's 0x18 bytes: column, then the variant's type and value.
    fn value_bytes(column: u32, kind: u32, lo: u32, hi: u32) -> Vec<u8> {
        let mut out = column.to_le_bytes().to_vec();
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&kind.to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&lo.to_le_bytes());
        out.extend_from_slice(&hi.to_le_bytes());
        out
    }

    #[test]
    fn reads_the_games_own_tables() {
        let mut mem = Fake::default();
        // The player 0x100000's rows vector at 0x1000 (their id just before it), two rows at
        // 0x2000: board 2 slot 0 (Int32 XP, Int64, a string), board 1 with no keys (a blob).
        let mut player = 0x10_0000_u32.to_le_bytes().to_vec();
        player.extend(vector_bytes(0x2000, 2));
        mem.0.push((0x1000 - 4, player));
        let mut rows = Vec::new();
        for (board, keys, values) in [(2_u32, (0x3000, 1), (0x4000, 3)), (1, (0, 0), (0x5000, 1))] {
            let mut row = board.to_le_bytes().to_vec();
            row.extend(vector_bytes(keys.0, keys.1));
            row.extend(vector_bytes(values.0, values.1));
            row.resize(ROW_SIZE, 0);
            rows.extend(row);
        }
        mem.0.push((0x2000, rows));
        mem.0.push((0x3000, 0_u32.to_le_bytes().to_vec()));
        let mut values = value_bytes(1, 1, 412_337, 0);
        values.extend(value_bytes(7, 2, 5, 1));
        values.extend(value_bytes(9, 5, 0x6000, 0));
        mem.0.push((0x4000, values));
        mem.0.push((0x5000, value_bytes(4, 6, 0x7000, 3)));
        // Strings are read a page at a time.
        let mut text = b"hi\0".to_vec();
        text.resize(0x1000, 0xee);
        mem.0.push((0x6000, text));
        mem.0.push((0x7000, vec![9, 8, 7]));
        // A vector of something else (a row's keys) is passed over.
        let found = tables(&mem, &[0x1000, 0x2000 + 4]);
        assert_eq!(found.len(), 1);
        let rows: Vec<&Row> = found[0]
            .iter()
            .map(|(p, r)| {
                assert_eq!(*p, 0x10_0000);
                r
            })
            .collect();
        let row = |kind, board, keys: Vec<u32>, column, value: Vec<u8>| Row { kind, board, keys, column, value };
        assert_eq!(
            rows,
            [
                &row(1, 2, vec![0], 1, 412_337_i32.to_le_bytes().to_vec()),
                &row(2, 2, vec![0], 7, ((1_i64 << 32) + 5).to_le_bytes().to_vec()),
                &row(4, 2, vec![0], 9, vec![3, 0, b'h', b'i', 0]),
                &row(5, 1, vec![], 4, vec![3, 0, 9, 8, 7]),
            ]
        );
        assert!(rows.iter().all(|r| r.valid()));
    }

    #[test]
    fn a_table_with_a_row_that_doesnt_read_is_left_alone() {
        let mut mem = Fake::default();
        let mut player = 7_u32.to_le_bytes().to_vec();
        player.extend(vector_bytes(0x2000, 1));
        mem.0.push((0x1000 - 4, player));
        let mut row = 2_u32.to_le_bytes().to_vec();
        row.extend(vector_bytes(0, 0));
        row.extend(vector_bytes(0x4000, 1));
        row.resize(ROW_SIZE, 0);
        mem.0.push((0x2000, row));
        // The values' memory isn't readable.
        assert!(tables(&mem, &[0x1000]).is_empty());
    }

    #[test]
    fn a_backup_reads_back_as_it_was_found() {
        let rows: Vec<Row> = profile().into_iter().map(|(_, r)| r).collect();
        let text = backup("grfs-test.jdevwebb.net", "Kozak", 1_764_547_200, &rows).to_string();
        assert_eq!(from_backup(&text), Ok(rows.clone()));
        let read: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(read["account"], "Kozak");
        assert_eq!(read["characters"][0]["level"], 5, "the characters, to read");
        assert_eq!(read["characters"].as_array().unwrap().len(), 1, "an empty slot isn't one");

        let mut cut = read.clone();
        cut["rows"] = serde_json::Value::from(&cut["rows"].as_str().unwrap()[..20]);
        assert!(from_backup(&cut.to_string()).is_err());
        let mut fewer = read;
        fewer["count"] = 3.into();
        assert!(from_backup(&fewer.to_string()).is_err());
        assert!(from_backup("{}").is_err() && from_backup("not json").is_err());
    }

    #[test]
    fn knows_the_games_exe() {
        assert!(is_game_exe("Future Soldier DX11.exe"));
        assert!(is_game_exe("future soldier dx9.exe"));
        assert!(!is_game_exe("Future Soldier.exe"));
    }
}
