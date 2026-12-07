//! The Cross-Com launcher: one native window (ui.rs, ui/*.slint) on the launcher library
//! (core.rs).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

slint::include_modules!();

mod core;
mod host;
mod journal;
mod shots;
mod ui;
mod update;

fn main() {
    compat81::keep();
    // The README's screenshots, on made-up data (scripts/launcher-shots.sh).
    let args: Vec<String> = std::env::args().collect();
    if let Some(at) = args.iter().position(|a| a == "--shots") {
        let dir = args.get(at + 1).map_or_else(|| "shots".into(), std::path::PathBuf::from);
        if let Err(e) = shots::run(&dir) {
            eprintln!("shots: {e}");
            std::process::exit(1);
        }
        return;
    }
    // What the game holds of the player's progress on the server it plays on, looked for every few
    // seconds for a while (default 60), written to a file as JSON: for checking the import of
    // progress from another server on a test PC (`--find-progress OUT.json [SECONDS]`).
    if let Some(at) = args.iter().position(|a| a == "--find-progress") {
        let out = args.get(at + 1).map_or_else(|| "progress.json".into(), std::path::PathBuf::from);
        let seconds = args.get(at + 2).and_then(|s| s.parse().ok()).unwrap_or(60);
        let _ = std::fs::write(out, find_progress(seconds).to_string());
        return;
    }
    // The launcher's own log, in its folder: a launcher that stops leaves a line saying where.
    if let Some(dir) = core::Launcher::default_prefs_path().parent() {
        journal::start(dir);
    }
    // OpenGL where there's OpenGL 2 or later; Slint's software renderer where there isn't (a
    // virtual machine without its graphics driver), or with CROSSCOM_RENDERER=software.
    if std::env::var("CROSSCOM_RENDERER").as_deref() == Ok("software") && std::env::var_os("SLINT_BACKEND").is_none() {
        std::env::set_var("SLINT_BACKEND", "winit-software");
    }
    if let Err(e) = ui::run() {
        journal::note(&format!("The window couldn't open: {e}"));
        let said = format!("The launcher couldn't open its window: {e}\n\nIf this is a virtual machine, turn on its 3D acceleration or install its graphics driver, or start the launcher with CROSSCOM_RENDERER=software.");
        #[cfg(windows)]
        rfd::MessageDialog::new()
            .set_title("Cross-Com Enhanced")
            .set_description(&said)
            .set_level(rfd::MessageLevel::Error)
            .show();
        eprintln!("{said}");
        std::process::exit(1);
    }
}

/// `--find-progress`: looks again and again for `seconds`, and says what it found.
fn find_progress(seconds: u64) -> serde_json::Value {
    use crosscom_launcher::progress;
    let started = std::time::Instant::now();
    let mut collected = progress::Collected::default();
    let mut looks = Vec::new();
    loop {
        let look = match progress::game_process() {
            None => serde_json::json!({ "game": null }),
            Some(pid) => {
                let at = std::time::Instant::now();
                match progress::look(pid) {
                    Ok(tables) => {
                        let rows: usize = tables.iter().map(Vec::len).sum();
                        let n = tables.len();
                        collected.add(tables);
                        serde_json::json!({ "game": pid, "tables": n, "rows": rows, "ms": at.elapsed().as_millis() })
                    }
                    Err(e) => serde_json::json!({ "game": pid, "error": e }),
                }
            }
        };
        looks.push(look);
        if started.elapsed().as_secs() >= seconds {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    let rows = collected.rows();
    let mut boards: std::collections::BTreeMap<u8, usize> = std::collections::BTreeMap::new();
    for row in &rows {
        *boards.entry(row.board).or_default() += 1;
    }
    let characters: Vec<_> = collected
        .characters()
        .iter()
        .map(|c| serde_json::json!({ "slot": c.slot, "class": c.class, "level": c.level, "experience": c.experience }))
        .collect();
    let hex = |v: &[u8]| v.iter().map(|b| format!("{b:02x}")).collect::<String>();
    serde_json::json!({
        "looks": looks,
        "tables": collected.tables,
        "player": collected.player(),
        "rows": rows.len(),
        "boards": boards,
        "characters": characters,
        "all": rows.iter().map(|r| format!("{} {} {:?} {} {}", r.kind, r.board, r.keys, r.column, hex(&r.value))).collect::<Vec<_>>(),
    })
}
