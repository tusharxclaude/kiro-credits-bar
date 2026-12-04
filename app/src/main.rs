// Hide the console window on Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod storage;

use chrono::{Local, NaiveDate};
use kcb_core::budget::Schedule;
use kcb_core::engine::{Engine, ManualEntry, Snapshot, Tone, TrayState, Update};
use kcb_core::source::CliSource;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, WebviewWindow, WindowEvent};
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_log::{RotationStrategy, Target, TargetKind, TimezoneStrategy};
use tauri_plugin_notification::NotificationExt;

/// Kiro refreshes usage at most every 5 minutes, so polling faster gains nothing.
const POLL_EVERY: Duration = Duration::from_secs(300);
/// Ignore a tray click this soon after the panel hid itself on blur (that blur was the click).
const REOPEN_GUARD_MS: u64 = 400;
/// Rotate log files once they reach 2 MiB, keeping the 5 most recent files.
const MAX_LOG_FILE_BYTES: u128 = 2 * 1024 * 1024;
const KEEP_LOG_FILES: usize = 5;

struct Shared {
    engine: Mutex<Engine<CliSource>>,
    latest: Mutex<Snapshot>,
    data_dir: PathBuf,
    last_hidden_ms: AtomicU64,
}

fn lock_or_recover<'a, T>(mutex: &'a Mutex<T>, name: &str) -> MutexGuard<'a, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            log::error!("mutex '{name}' was poisoned; recovering inner state");
            poisoned.into_inner()
        }
    }
}

fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let thread_name = thread.name().unwrap_or("<unnamed>");
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".to_string());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "<non-string panic payload>".to_string()
        };
        log::error!("panic on thread '{thread_name}' at {location}: {payload}");
        previous(info);
    }));
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn today() -> NaiveDate {
    Local::now().date_naive()
}

/// Where `kiro-cli` lives. GUI apps on macOS do not inherit the shell PATH, so look in the usual places.
fn find_cli(explicit: &Option<String>) -> PathBuf {
    if let Some(p) = explicit.as_ref().filter(|p| !p.trim().is_empty()) {
        let path = PathBuf::from(p.trim());
        log::debug!("resolved kiro-cli from settings: {}", path.display());
        return path;
    }
    if let Ok(p) = std::env::var("KCB_CLI") {
        let path = PathBuf::from(p);
        log::debug!("resolved kiro-cli from KCB_CLI env: {}", path.display());
        return path;
    }
    let name = if cfg!(windows) {
        "kiro-cli.exe"
    } else {
        "kiro-cli"
    };
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        dirs.push(PathBuf::from(&home).join(".local").join("bin"));
    }
    dirs.extend(["/usr/local/bin", "/opt/homebrew/bin"].map(PathBuf::from));
    for dir in dirs {
        let candidate = dir.join(name);
        if candidate.is_file() {
            log::debug!("resolved kiro-cli on disk: {}", candidate.display());
            return candidate;
        }
    }
    log::warn!("kiro-cli not found in PATH or standard directories; falling back to '{name}'");
    PathBuf::from(name) // let the spawn fail; the panel explains it
}

fn tone_icon(app: &AppHandle, tone: Tone) -> tauri::Result<Image<'static>> {
    let file = match tone {
        Tone::Green => "tray-green.png",
        Tone::Amber => "tray-amber.png",
        Tone::Red => "tray-red.png",
        Tone::Grey => "tray-grey.png",
    };
    // Icons are embedded at build time so the app has no loose files to lose.
    let bytes: &'static [u8] = match file {
        "tray-green.png" => include_bytes!("../icons/tray-green.png"),
        "tray-amber.png" => include_bytes!("../icons/tray-amber.png"),
        "tray-red.png" => include_bytes!("../icons/tray-red.png"),
        _ => include_bytes!("../icons/tray-grey.png"),
    };
    let _ = app;
    Image::from_bytes(bytes)
}

fn apply_tray(app: &AppHandle, tray: &TrayState) {
    let Some(icon) = app.tray_by_id("main") else {
        log::warn!("tray icon 'main' not found; skipping tray update");
        return;
    };
    match tone_icon(app, tray.tone) {
        Ok(img) => {
            if let Err(e) = icon.set_icon(Some(img)) {
                log::warn!("failed to set tray icon ({:?}): {e}", tray.tone);
            }
        }
        Err(e) => log::warn!("failed to decode tray icon ({:?}): {e}", tray.tone),
    }
    // The text next to the icon is macOS-only; elsewhere the tooltip carries it.
    if let Err(e) = icon.set_title(Some(tray.label.clone())) {
        log::warn!("failed to set tray title '{}': {e}", tray.label);
    }
    if let Err(e) = icon.set_tooltip(Some(format!("{}\n{}", tray.label, tray.tooltip))) {
        log::warn!("failed to set tray tooltip: {e}");
    }
}

/// Push an engine update to disk, the tray, the panel and (once a day) a notification.
fn publish(app: &AppHandle, shared: &Shared, update: Update) -> Snapshot {
    {
        let engine = lock_or_recover(&shared.engine, "engine");
        storage::save(&shared.data_dir, engine.settings(), engine.ledger());
    }
    *lock_or_recover(&shared.latest, "latest") = update.snapshot.clone();
    apply_tray(app, &update.tray);
    if update.notify {
        if let Some(v) = &update.snapshot.view {
            log::info!(
                "sending over-budget notification: used_today={:.1} daily_budget={:.1}",
                v.used_today,
                v.daily_budget
            );
            if let Err(e) = app
                .notification()
                .builder()
                .title("Kiro credits: over today's budget")
                .body(format!(
                    "Used {:.0} credits against a budget of {:.0}. Overspending carries into the next working day.",
                    v.used_today, v.daily_budget
                ))
                .show()
            {
                log::warn!("failed to show over-budget notification: {e}");
            }
        }
    }
    if let Err(e) = app.emit("state", &update.snapshot) {
        log::warn!("failed to emit 'state' event to webview: {e}");
    }
    update.snapshot
}

/// Run a closure on the engine on a worker thread (polling can take up to 30 seconds).
async fn with_engine<F>(app: AppHandle, shared: Arc<Shared>, f: F) -> Result<Snapshot, String>
where
    F: FnOnce(&mut Engine<CliSource>) -> Update + Send + 'static,
{
    let s2 = shared.clone();
    let update = tauri::async_runtime::spawn_blocking(move || {
        let mut engine = lock_or_recover(&s2.engine, "engine");
        let path = find_cli(&engine.settings().cli_path);
        engine.source_mut().program = path;
        f(&mut engine)
    })
    .await
    .map_err(|e| {
        log::error!("engine worker task failed: {e}");
        format!("internal worker error: {e}")
    })?;
    Ok(publish(&app, &shared, update))
}

fn open_directory(dir: &Path) -> Result<(), String> {
    if let Err(e) = std::fs::create_dir_all(dir) {
        log::error!("failed to create log dir {}: {e}", dir.display());
        return Err(format!("could not create log directory: {e}"));
    }
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = Command::new("open");
        c.arg(dir);
        c
    };
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = Command::new("explorer");
        c.arg(dir);
        c
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = {
        let mut c = Command::new("xdg-open");
        c.arg(dir);
        c
    };
    cmd.spawn().map_err(|e| {
        log::error!("failed to open log directory {}: {e}", dir.display());
        format!("could not open log directory: {e}")
    })?;
    log::info!("opened log directory: {}", dir.display());
    Ok(())
}

#[tauri::command]
fn get_state(shared: tauri::State<'_, Arc<Shared>>) -> Snapshot {
    lock_or_recover(&shared.latest, "latest").clone()
}

#[tauri::command]
async fn refresh(
    app: AppHandle,
    shared: tauri::State<'_, Arc<Shared>>,
) -> Result<Snapshot, String> {
    log::info!("manual refresh requested");
    with_engine(app, shared.inner().clone(), |e| e.tick(today())).await
}

#[tauri::command]
async fn resume(app: AppHandle, shared: tauri::State<'_, Arc<Shared>>) -> Result<Snapshot, String> {
    log::info!("resume requested");
    with_engine(app, shared.inner().clone(), |e| {
        e.resume();
        e.tick(today())
    })
    .await
}

#[tauri::command]
async fn save_schedule(
    app: AppHandle,
    shared: tauri::State<'_, Arc<Shared>>,
    weekdays: Vec<u8>,
    leave_days: Vec<NaiveDate>,
    setup_done: bool,
) -> Result<Snapshot, String> {
    let schedule = Schedule {
        working_weekdays: weekdays.into_iter().filter(|d| *d < 7).collect(),
        leave_days: leave_days.into_iter().collect(),
    };
    with_engine(app, shared.inner().clone(), move |e| {
        e.set_schedule(today(), schedule, setup_done)
    })
    .await
}

#[tauri::command]
async fn manual_entry(
    app: AppHandle,
    shared: tauri::State<'_, Arc<Shared>>,
    entry: ManualEntry,
) -> Result<Snapshot, String> {
    with_engine(app, shared.inner().clone(), move |e| {
        e.apply_manual(today(), entry)
    })
    .await
}

#[tauri::command]
async fn set_cli_path(
    app: AppHandle,
    shared: tauri::State<'_, Arc<Shared>>,
    path: Option<String>,
) -> Result<Snapshot, String> {
    with_engine(app, shared.inner().clone(), move |e| {
        e.set_cli_path(path.filter(|p| !p.trim().is_empty()));
        e.source_mut().program = find_cli(&e.settings().cli_path);
        e.resume();
        e.tick(today())
    })
    .await
}

#[tauri::command]
fn autostart_enabled(app: AppHandle) -> Result<bool, String> {
    app.autolaunch().is_enabled().map_err(|e| {
        log::warn!("failed to query autostart state: {e}");
        e.to_string()
    })
}

#[tauri::command]
fn set_autostart(app: AppHandle, enabled: bool) -> Result<bool, String> {
    let manager = app.autolaunch();
    let res = if enabled {
        manager.enable()
    } else {
        manager.disable()
    };
    if let Err(e) = res {
        log::warn!("failed to set autostart={enabled}: {e}");
        return Err(e.to_string());
    }
    let state = manager.is_enabled().map_err(|e| {
        log::warn!("failed to re-check autostart state: {e}");
        e.to_string()
    })?;
    log::info!("autostart updated: enabled={state}");
    Ok(state)
}

#[tauri::command]
fn log_frontend(level: String, message: String) {
    match level.as_str() {
        "error" => log::error!("[ui] {message}"),
        "warn" => log::warn!("[ui] {message}"),
        "debug" => log::debug!("[ui] {message}"),
        _ => log::info!("[ui] {message}"),
    }
}

#[tauri::command]
fn open_logs_dir(app: AppHandle) -> Result<String, String> {
    let dir = app.path().app_log_dir().map_err(|e| {
        log::error!("failed to resolve app log dir: {e}");
        e.to_string()
    })?;
    open_directory(&dir)?;
    Ok(dir.display().to_string())
}

#[tauri::command]
fn hide_panel(window: WebviewWindow) {
    if let Err(e) = window.hide() {
        log::warn!("failed to hide panel: {e}");
    }
}

#[tauri::command]
fn quit_app(app: AppHandle) {
    log::info!("quit requested from panel");
    app.exit(0);
}

/// Open the panel next to the tray icon: below it on a top bar, above it on a bottom taskbar.
fn show_panel_near(window: &WebviewWindow, click: PhysicalPosition<f64>) {
    let size = match window.outer_size() {
        Ok(s) => s,
        Err(e) => {
            log::warn!("failed to query panel outer_size, using fallback: {e}");
            tauri::PhysicalSize::new(380, 640)
        }
    };
    let (w, h) = (size.width as f64, size.height as f64);
    let (mut x, mut y) = (click.x - w / 2.0, click.y + 12.0);
    match window
        .current_monitor()
        .or_else(|_| window.primary_monitor())
    {
        Ok(Some(monitor)) => {
            let mpos = monitor.position();
            let msize = monitor.size();
            let (left, top) = (mpos.x as f64, mpos.y as f64);
            let (right, bottom) = (left + msize.width as f64, top + msize.height as f64);
            if click.y > top + (bottom - top) / 2.0 {
                y = click.y - h - 12.0; // taskbar at the bottom
            }
            x = x.clamp(left + 8.0, (right - w - 8.0).max(left + 8.0));
            y = y.clamp(top + 8.0, (bottom - h - 8.0).max(top + 8.0));
        }
        Ok(None) => log::debug!("no monitor detected for panel placement"),
        Err(e) => log::warn!("failed to query monitor for panel placement: {e}"),
    }
    if let Err(e) = window.set_position(PhysicalPosition::new(x, y)) {
        log::warn!("failed to position panel at ({x:.0}, {y:.0}): {e}");
    }
    if let Err(e) = window.show() {
        log::warn!("failed to show panel: {e}");
    }
    if let Err(e) = window.set_focus() {
        log::warn!("failed to focus panel: {e}");
    }
}

fn main() {
    install_panic_hook();

    let log_plugin = tauri_plugin_log::Builder::new()
        .targets([
            Target::new(TargetKind::LogDir { file_name: None }),
            Target::new(TargetKind::Stderr),
        ])
        .max_file_size(MAX_LOG_FILE_BYTES)
        .rotation_strategy(RotationStrategy::KeepSome(KEEP_LOG_FILES))
        .timezone_strategy(TimezoneStrategy::UseLocal)
        .level(log::LevelFilter::Info)
        .level_for("kcb_app", log::LevelFilter::Debug)
        .level_for("kcb_core", log::LevelFilter::Debug)
        .build();

    let result = tauri::Builder::default()
        .plugin(log_plugin)
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .invoke_handler(tauri::generate_handler![
            get_state,
            autostart_enabled,
            set_autostart,
            refresh,
            resume,
            save_schedule,
            manual_entry,
            set_cli_path,
            log_frontend,
            open_logs_dir,
            hide_panel,
            quit_app
        ])
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            let data_dir = match std::env::var_os("KCB_DATA_DIR") {
                Some(p) => PathBuf::from(p),
                None => app.path().app_data_dir()?,
            };
            let log_dir = app
                .path()
                .app_log_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|e| format!("<unavailable: {e}>"));

            let (settings, ledger) = storage::load(&data_dir);
            let first_run = !settings.setup_done;
            let program = find_cli(&settings.cli_path);
            log::info!(
                "starting Kiro Credits Bar v{} | data_dir={} | log_dir={} | first_run={} | cli={}",
                app.package_info().version,
                data_dir.display(),
                log_dir,
                first_run,
                program.display()
            );

            let mut engine = Engine::new(CliSource::new(program), settings, ledger);
            let initial = engine.update(today()); // no reading yet: an empty, grey state
            let shared = Arc::new(Shared {
                engine: Mutex::new(engine),
                latest: Mutex::new(initial.snapshot.clone()),
                data_dir,
                last_hidden_ms: AtomicU64::new(0),
            });
            app.manage(shared.clone());

            // Tray icon with a small menu; left click toggles the panel.
            let refresh_item =
                MenuItem::with_id(app, "refresh", "Refresh now", true, None::<&str>)?;
            let logs_item =
                MenuItem::with_id(app, "open_logs", "Open logs folder", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&refresh_item, &logs_item, &quit_item])?;
            TrayIconBuilder::with_id("main")
                .icon(tone_icon(app.handle(), Tone::Grey)?)
                .tooltip("Kiro credits")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event({
                    let shared = shared.clone();
                    move |app, event| match event.id.as_ref() {
                        "quit" => {
                            log::info!("quit requested from tray menu");
                            app.exit(0);
                        }
                        "open_logs" => {
                            if let Ok(dir) = app.path().app_log_dir() {
                                if let Err(e) = open_directory(&dir) {
                                    log::warn!("tray open_logs failed: {e}");
                                }
                            } else {
                                log::warn!("tray open_logs: failed to resolve log directory");
                            }
                        }
                        "refresh" => {
                            log::info!("refresh requested from tray menu");
                            let (app, shared) = (app.clone(), shared.clone());
                            tauri::async_runtime::spawn(async move {
                                if let Err(e) =
                                    with_engine(app.clone(), shared, |e| e.tick(today())).await
                                {
                                    log::error!("tray refresh failed: {e}");
                                }
                            });
                        }
                        other => log::debug!("unhandled tray menu event: {other}"),
                    }
                })
                .on_tray_icon_event({
                    let shared = shared.clone();
                    move |tray, event| {
                        if let TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            position,
                            ..
                        } = event
                        {
                            let app = tray.app_handle();
                            if let Some(window) = app.get_webview_window("main") {
                                if window.is_visible().unwrap_or(false) {
                                    if let Err(e) = window.hide() {
                                        log::warn!("failed to hide panel on tray click: {e}");
                                    }
                                } else if now_ms()
                                    .saturating_sub(shared.last_hidden_ms.load(Ordering::Relaxed))
                                    > REOPEN_GUARD_MS
                                {
                                    show_panel_near(&window, position);
                                }
                            } else {
                                log::warn!("webview window 'main' not found on tray click");
                            }
                        }
                    }
                })
                .build(app)?;
            apply_tray(app.handle(), &initial.tray);

            // Hide the panel when it loses focus, remembering when.
            if let Some(window) = app.get_webview_window("main") {
                let (w, shared) = (window.clone(), shared.clone());
                window.on_window_event(move |event| {
                    if let WindowEvent::Focused(false) = event {
                        shared.last_hidden_ms.store(now_ms(), Ordering::Relaxed);
                        if let Err(e) = w.hide() {
                            log::warn!("failed to hide panel on blur: {e}");
                        }
                    }
                });
                if first_run {
                    // Nothing else to anchor to yet: greet the user near the top right.
                    if let Err(e) = window.center() {
                        log::warn!("failed to center panel on first run: {e}");
                    }
                    if let Err(e) = window.show() {
                        log::warn!("failed to show panel on first run: {e}");
                    }
                }
            } else {
                log::warn!("webview window 'main' not found during setup");
            }

            if let Err(e) = app.notification().request_permission() {
                log::warn!("failed to request notification permission: {e}");
            }

            // Poll now, then every five minutes.
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    log::debug!("background poll tick starting");
                    if let Err(e) =
                        with_engine(handle.clone(), shared.clone(), |e| e.tick(today())).await
                    {
                        log::error!("background poll tick failed: {e}");
                    }
                    log::debug!("sleeping {}s until next poll", POLL_EVERY.as_secs());
                    tokio_free_sleep(POLL_EVERY).await;
                }
            });
            Ok(())
        })
        .run(tauri::generate_context!());

    if let Err(e) = result {
        log::error!("fatal error while running Kiro Credits Bar: {e}");
        std::process::exit(1);
    }
}

/// Sleep without pulling in an async runtime crate of our own.
async fn tokio_free_sleep(d: Duration) {
    if let Err(e) = tauri::async_runtime::spawn_blocking(move || std::thread::sleep(d)).await {
        log::warn!("sleep worker interrupted: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn lock_or_recover_survives_poisoned_mutex() {
        let m = Arc::new(Mutex::new(42u32));
        let m2 = m.clone();
        let _ = std::thread::spawn(move || {
            let mut g = m2.lock().unwrap();
            *g = 99;
            panic!("intentional poison");
        })
        .join();
        assert!(m.is_poisoned());
        let g = lock_or_recover(&m, "test");
        assert_eq!(*g, 99);
    }
}
