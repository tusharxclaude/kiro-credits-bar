//! Settings and ledger files in the app data directory. Local only.

use chrono::{Duration, Local};
use kcb_core::engine::Settings;
use kcb_core::ledger::Ledger;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

const SETTINGS: &str = "settings.json";
const LEDGER: &str = "ledger.json";
/// Keep roughly four billing cycles of history.
const KEEP_DAYS: i64 = 125;

/// Write via a temp file and rename so a crash never leaves half a file.
fn write_atomic(path: &Path, contents: &str) {
    let tmp = path.with_extension("tmp");
    if let Err(e) = fs::write(&tmp, contents) {
        log::error!("failed to write temp file {}: {e}", tmp.display());
        return;
    }
    if let Err(e) = fs::rename(&tmp, path) {
        log::error!(
            "failed to rename {} -> {}: {e}",
            tmp.display(),
            path.display()
        );
    }
}

/// A corrupt or missing file is not fatal: start fresh and keep a copy of the bad file.
fn read(path: &Path) -> Option<String> {
    match fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            log::info!("{} not found; using defaults", path.display());
            None
        }
        Err(e) => {
            log::error!("failed to read {}: {e}; using defaults", path.display());
            None
        }
    }
}

fn quarantine(path: &Path) {
    let dest = path.with_extension("corrupt");
    match fs::rename(path, &dest) {
        Ok(()) => log::warn!(
            "quarantined corrupt file {} -> {}",
            path.display(),
            dest.display()
        ),
        Err(e) => log::error!(
            "failed to quarantine corrupt file {} -> {}: {e}",
            path.display(),
            dest.display()
        ),
    }
}

pub fn load(dir: &Path) -> (Settings, Ledger) {
    if let Err(e) = fs::create_dir_all(dir) {
        log::error!("failed to create data dir {}: {e}", dir.display());
    }
    let settings_path = dir.join(SETTINGS);
    let settings = match read(&settings_path) {
        Some(text) => match serde_json::from_str(&text) {
            Ok(s) => {
                log::debug!("loaded settings from {}", settings_path.display());
                s
            }
            Err(e) => {
                log::warn!("failed to parse {}: {e}", settings_path.display());
                quarantine(&settings_path);
                Settings::default()
            }
        },
        None => Settings::default(),
    };
    let ledger_path = dir.join(LEDGER);
    let ledger = match read(&ledger_path) {
        Some(text) => match Ledger::from_json(&text) {
            Ok(l) => {
                log::debug!("loaded ledger from {}", ledger_path.display());
                l
            }
            Err(e) => {
                log::warn!("failed to parse {}: {e}", ledger_path.display());
                quarantine(&ledger_path);
                Ledger::new()
            }
        },
        None => Ledger::new(),
    };
    (settings, ledger)
}

pub fn save(dir: &Path, settings: &Settings, ledger: &Ledger) {
    if let Err(e) = fs::create_dir_all(dir) {
        log::error!("failed to create data dir {}: {e}", dir.display());
        return;
    }
    match serde_json::to_string_pretty(settings) {
        Ok(text) => write_atomic(&dir.join(SETTINGS), &text),
        Err(e) => log::error!("failed to serialize settings: {e}"),
    }
    let mut pruned = ledger.clone();
    pruned.prune_before(Local::now().date_naive() - Duration::days(KEEP_DAYS));
    write_atomic(&dir.join(LEDGER), &pruned.to_json());
    log::debug!("saved settings and ledger to {}", dir.display());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kcb-storage-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn save_and_load_round_trip() {
        let dir = temp_dir("roundtrip");
        let settings = Settings {
            setup_done: true,
            cli_path: Some("/usr/local/bin/kiro-cli".into()),
            ..Default::default()
        };
        let ledger = Ledger::new();
        save(&dir, &settings, &ledger);
        let (loaded_settings, _loaded_ledger) = load(&dir);
        assert_eq!(loaded_settings, settings);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_files_are_quarantined_and_reset() {
        let dir = temp_dir("corrupt");
        fs::write(dir.join(SETTINGS), "{not valid json").unwrap();
        fs::write(dir.join(LEDGER), "{not valid json").unwrap();
        let (settings, _ledger) = load(&dir);
        assert_eq!(settings, Settings::default());
        assert!(dir.join("settings.corrupt").is_file());
        assert!(dir.join("ledger.corrupt").is_file());
        let _ = fs::remove_dir_all(&dir);
    }
}
