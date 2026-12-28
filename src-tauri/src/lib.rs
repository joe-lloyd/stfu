mod audio;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod calls;
mod cleanup;
mod commands;
mod config;
mod dictionary;
mod dump;
mod flac;
mod focus;
mod hallucination;
mod history;
mod hotkey;
mod inject;
mod lang;
mod llm;
mod local_stt;
mod loudness;
#[cfg(target_os = "macos")]
mod meeting;
mod models;
#[cfg(target_os = "macos")]
mod permissions;
mod stt;
#[cfg(target_os = "macos")]
mod syscap;
mod typing;
mod updater;
mod warm;

use audio::Recorder;
use config::Config;
use hotkey::HotkeyEvent;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tauri::{
    menu::{CheckMenuItem, CheckMenuItemBuilder, MenuBuilder, MenuItemBuilder, SubmenuBuilder},
    tray::TrayIconBuilder,
    AppHandle, Emitter, Manager, WebviewWindow,
};

#[cfg(target_os = "macos")]
use tauri::LogicalPosition;
#[cfg(not(target_os = "macos"))]
use tauri::PhysicalPosition;

const PILL: &str = "pill";
const SETTINGS: &str = "settings";
const TRAY: &str = "tray";

fn tray_tooltip(hotkey: &str) -> String {
    format!("stfu {} — hold {hotkey} to dictate", env!("CARGO_PKG_VERSION"))
}

/// Keeps the tray tooltip naming the hotkey in use after it changes.
pub(crate) fn set_tray_tooltip(app: &AppHandle, hotkey: &str) {
    if let Some(tray) = app.tray_by_id(TRAY) {
        let _ = tray.set_tooltip(Some(tray_tooltip(hotkey)));
    }
}

pub type SharedConfig = Arc<RwLock<Config>>;

/// The last dictation that produced text, for "Copy last dictation" when it had nowhere to go.
#[derive(Serialize, Clone, Debug)]
pub(crate) struct LastDictation {
    pub text: String,
    /// When it was spoken, RFC 3339.
    pub ts: String,
    /// The app that was in front.
    pub app: Option<String>,
}

static LAST_DICTATION: Mutex<Option<LastDictation>> = Mutex::new(None);

/// The last dictation, from memory, or from history right after a launch.
pub(crate) fn last_dictation() -> Option<LastDictation> {
    if let Some(last) = LAST_DICTATION.lock().unwrap().clone() {
        return Some(last);
    }
    let (text, ts, app) = history::dir().ok().and_then(|root| history::last_output(&root))?;
    Some(LastDictation { text, ts, app })
}

fn set_last_dictation(app: &AppHandle, last: LastDictation) {
    *LAST_DICTATION.lock().unwrap() = Some(last.clone());
    let _ = app.emit_to(SETTINGS, "last-dictation", last);
}

/// Tray "Copy last dictation".
fn copy_last_dictation() {
    let Some(last) = last_dictation() else {
        log::info!("copy last dictation: nothing dictated yet");
        return;
    };
    match arboard::Clipboard::new().and_then(|mut c| c.set_text(last.text)) {
        Ok(()) => log::info!("copied the last dictation from {}", last.ts),
        Err(e) => log::warn!("could not copy the last dictation: {e}"),
    }
}

#[cfg(target_os = "macos")]
const START_MEETING: &str = "Start meeting transcript";

/// The tray's meeting item, so the call prompt (calls.rs) can start and stop a transcript the
/// same way the menu does.
#[cfg(target_os = "macos")]
struct MeetingItem(tauri::menu::MenuItem<tauri::Wry>);

/// Starts or stops the meeting transcript as the tray item does.
#[cfg(target_os = "macos")]
pub(crate) fn toggle_meeting_from(app: &AppHandle) {
    // The item is disabled while a transcript is starting or finishing, as in the menu.
    match app.try_state::<MeetingItem>() {
        Some(item) if item.0.is_enabled().unwrap_or(true) => toggle_meeting(app, &item.0),
        Some(_) => log::info!("a meeting transcript is already starting or finishing"),
        None => log::error!("meeting menu item is not ready"),
    }
}

/// Tray "Start/Stop meeting transcript". Starting needs the speech model and Screen Recording;
/// without either, Settings opens on the Meetings tab, which explains and fixes both.
#[cfg(target_os = "macos")]
fn toggle_meeting(app: &AppHandle, item: &tauri::menu::MenuItem<tauri::Wry>) {
    let (app, item) = (app.clone(), item.clone());
    if meeting::running() {
        let _ = item.set_text("Finishing meeting transcript…");
        let _ = item.set_enabled(false);
        std::thread::spawn(move || {
            let result = meeting::stop();
            let _ = item.set_text(START_MEETING);
            let _ = item.set_enabled(true);
            let done = result.map(|_| Some(Done { note: Some("Meeting transcript saved") }));
            finish(&app, claim_pill(&app), done);
        });
        return;
    }
    let screen = permissions::screen_recording_granted();
    if !screen || !meeting::model_ready() {
        if !screen {
            permissions::request_screen_recording();
        }
        show_settings(&app);
        let _ = app.emit_to(SETTINGS, "show-tab", "meetings");
        return;
    }
    let (apps, dictionary) = {
        let state = app.state::<SharedConfig>();
        let cfg = state.read().unwrap();
        (cfg.meeting.apps.clone(), cfg.dictionary.clone())
    };
    let _ = item.set_enabled(false);
    std::thread::spawn(move || {
        // A meeting that dies part-way (disk full, say) must not leave the tray saying it runs.
        let (failed_app, failed_item) = (app.clone(), item.clone());
        let on_failure = move |e: anyhow::Error| {
            let _ = failed_item.set_text(START_MEETING);
            finish(&failed_app, claim_pill(&failed_app), Err(e));
        };
        let result = meeting::start(apps, dictionary, on_failure);
        let _ = item.set_enabled(true);
        if result.is_ok() {
            let _ = item.set_text("Stop meeting transcript");
        }
        let done = result.map(|_| Some(Done { note: Some("Meeting transcript started") }));
        finish(&app, claim_pill(&app), done);
    });
}

/// Tray "Quit". A running meeting is finished first, so its last half minute of speech is
/// transcribed and the capture is stopped cleanly.
fn quit_app(app: &AppHandle) {
    #[cfg(target_os = "macos")]
    if meeting::running() {
        let app = app.clone();
        std::thread::spawn(move || {
            if let Err(e) = meeting::stop() {
                log::warn!("finishing the meeting transcript before quitting: {e:#}");
            }
            app.exit(0);
        });
        return;
    }
    app.exit(0);
}

/// Tray "Copy last meeting transcript", to paste into another tool.
#[cfg(target_os = "macos")]
fn copy_last_meeting() {
    let Some(path) = meeting::last_transcript() else {
        log::info!("copy last meeting transcript: there is none yet");
        return;
    };
    let copied = std::fs::read_to_string(&path)
        .map_err(|e| e.to_string())
        .and_then(|text| arboard::Clipboard::new().and_then(|mut c| c.set_text(text)).map_err(|e| e.to_string()));
    match copied {
        Ok(()) => log::info!("copied meeting transcript {}", path.display()),
        Err(e) => log::warn!("could not copy meeting transcript {}: {e}", path.display()),
    }
}

#[derive(Serialize, Clone)]
struct StateEvent<'a> {
    phase: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

fn set_state(app: &AppHandle, phase: &str, message: Option<String>) {
    let _ = app.emit_to(PILL, "state", StateEvent { phase, message });
}

/// Which take owns the pill. Every hotkey press that starts recording takes the next number, and
/// only that take may repaint or hide the pill afterwards. Without this, a take finishing (its
/// "done" fade hides the pill a second later) would hide the pill of the next take the user is
/// already talking into.
///
/// A plain atomic, never a lock held around window calls: on Windows those calls wait for the
/// UI thread to answer, and the pill must never wait on anything but the window itself.
static PILL_OWNER: AtomicU64 = AtomicU64::new(0);

/// Makes a new take the pill's owner and shows the pill. Returns the take's number.
fn claim_pill(app: &AppHandle) -> u64 {
    let take = PILL_OWNER.fetch_add(1, Ordering::SeqCst) + 1;
    if let Some(win) = pill(app) {
        show_pill(&win);
    }
    log::info!("pill shown for take {take}");
    take
}

/// `set_state`, but only while `take` still owns the pill.
fn set_take_state(app: &AppHandle, take: u64, phase: &str, message: Option<String>) {
    if PILL_OWNER.load(Ordering::SeqCst) == take {
        set_state(app, phase, message);
    }
}

/// Hides the pill, unless a newer take has claimed it since `take` did.
fn release_pill(app: &AppHandle, take: u64) {
    if PILL_OWNER.load(Ordering::SeqCst) != take {
        log::info!("pill kept up: take {take} is done but a newer take owns it");
        return;
    }
    let Some(win) = pill(app) else { return };
    hide_pill(&win);
    // A new take may have claimed the pill while it was being hidden: put it back.
    if PILL_OWNER.load(Ordering::SeqCst) != take {
        log::info!("pill re-shown: a new take started while take {take} was hiding it");
        show_pill(&win);
    }
}

/// Tells the pill what the take will become, while `take` owns it.
fn set_take_output(app: &AppHandle, take: u64, output: Output) {
    if PILL_OWNER.load(Ordering::SeqCst) == take {
        let _ = app.emit_to(PILL, "style", output.name());
    }
}

/// What a take becomes: text in one of the clean-up styles, or the recording itself as an audio
/// file (file dump mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Output {
    Text(llm::Style),
    Dump,
}

impl Output {
    /// The name the pill is sent: "clean", "stfu" or "dump".
    fn name(self) -> &'static str {
        match self {
            Output::Text(style) => style.name(),
            Output::Dump => "dump",
        }
    }
}

/// The style a take starts in: STFU when it is on in the config.
pub(crate) fn usual_style(cfg: &Config) -> llm::Style {
    if cfg.stfu.on {
        llm::Style::Stfu
    } else {
        llm::Style::Clean
    }
}

/// What a take becomes after the switch key was pressed `presses` times during it. Each press
/// goes one step round: the usual style, the other style, a file dump, and back again.
fn take_output(cfg: &Config, presses: u32) -> Output {
    let usual = usual_style(cfg);
    let other = match usual {
        llm::Style::Clean => llm::Style::Stfu,
        llm::Style::Stfu => llm::Style::Clean,
    };
    match presses % 3 {
        0 => Output::Text(usual),
        1 => Output::Text(other),
        _ => Output::Dump,
    }
}

/// Saves STFU mode in one write, then applies it: the switch key, the tray tick, and (when the
/// change came from the tray) an open Settings window. Nothing changes if the save fails.
/// Settings makes its own changes and refreshes itself, so `notify_settings` is false there: a
/// full reload would throw away provider edits it has not saved yet.
pub(crate) fn set_stfu(app: &AppHandle, stfu: config::StfuConfig, notify_settings: bool) -> anyhow::Result<()> {
    let shared = app.state::<SharedConfig>();
    let mut cfg = shared.write().unwrap();
    let mut next = cfg.clone();
    next.stfu = stfu.clone();
    next.save()?;
    let hotkey = next.hotkey.clone();
    *cfg = next;
    drop(cfg);
    hotkey::set_switch(hotkey::switch_key(&stfu.key, &hotkey));
    let _ = app.state::<commands::StfuMenu>().0.set_checked(stfu.on);
    if notify_settings {
        let _ = app.emit_to(SETTINGS, "config-changed", ());
    }
    let key = if stfu.key.is_empty() { "none" } else { &stfu.key };
    log::info!("STFU mode {}, switch key {key}", if stfu.on { "on" } else { "off" });
    Ok(())
}

/// Switches remote desktop mode, keeping the tray tick and (when the change came from the tray)
/// an open Settings window in step. Nothing changes if the save fails.
pub(crate) fn set_insert(app: &AppHandle, how: config::InsertMode, notify_settings: bool) -> anyhow::Result<()> {
    let shared = app.state::<SharedConfig>();
    let mut cfg = shared.write().unwrap();
    let mut next = cfg.clone();
    next.insert = how;
    next.save()?;
    *cfg = next;
    drop(cfg);
    let _ = app.state::<commands::InsertMenu>().0.set_checked(how == config::InsertMode::Type);
    if notify_settings {
        let _ = app.emit_to(SETTINGS, "config-changed", ());
    }
    log::info!("insert mode: {how:?}");
    Ok(())
}

fn pill(app: &AppHandle) -> Option<WebviewWindow> {
    app.get_webview_window(PILL)
}

/// Brings Settings to the front. A menu-bar app runs with the Accessory activation policy, and
/// an accessory app cannot raise a window above other apps: on a first run the window would open
/// behind everything and the user would see nothing happen. So switch to Regular while the window
/// is up (it gains a Dock icon for that time) and back to Accessory when it closes.
fn show_settings(app: &AppHandle) {
    #[cfg(target_os = "macos")]
    let _ = app.set_activation_policy(tauri::ActivationPolicy::Regular);
    match app.get_webview_window(SETTINGS) {
        Some(win) => {
            let _ = win.show();
            let _ = win.unminimize();
            let _ = win.set_focus();
            // The window is reused rather than recreated, so tell it to re-read the config: the
            // profile or language may have been changed from the tray since it was last open.
            let _ = app.emit_to(SETTINGS, "config-changed", ());
        }
        None => log::error!("settings window does not exist"),
    }
}

/// Back to a pure menu-bar app once Settings is out of the way.
fn hide_settings(app: &AppHandle) {
    if let Some(win) = app.get_webview_window(SETTINGS) {
        let _ = win.hide();
    }
    #[cfg(target_os = "macos")]
    let _ = app.set_activation_policy(tauri::ActivationPolicy::Accessory);
}

/// A monitor's frame in the unit the pill is positioned in: points on macOS, pixels elsewhere.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Rect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl Rect {
    fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

/// Where the pill goes on `screen`: bottom-centre, `lift` above the bottom edge (clear of the dock/taskbar).
fn pill_origin(screen: Rect, pill_w: f64, pill_h: f64, lift: f64) -> (f64, f64) {
    (
        screen.x + (screen.w - pill_w) / 2.0,
        screen.y + screen.h - pill_h - lift,
    )
}

/// Puts the pill in front of the user, on the screen they are working on.
///
/// On Windows the pill window is never hidden after startup, only parked off-screen (see
/// `hide_pill`), so here it just moves into place; `show` is a no-op for a visible window.
fn show_pill(win: &WebviewWindow) {
    position_pill(win);
    if let Err(e) = win.show() {
        log::error!("could not show the pill: {e}");
    }
    raise_pill(win);
}

/// Puts the pill back on top of every window, other always-on-top ones included.
///
/// On Windows the pill only ever moves, and moving never changes the z-order, so whatever was
/// raised since startup (the target app, the taskbar, another topmost window) could cover it.
/// Setting always-on-top again re-raises it, but Tauri skips a value that has not changed, so
/// turn it off first.
fn raise_pill(win: &WebviewWindow) {
    #[cfg(target_os = "windows")]
    {
        if let Err(e) = win
            .set_always_on_top(false)
            .and_then(|_| win.set_always_on_top(true))
        {
            log::error!("could not raise the pill: {e}");
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = win;
}

/// Takes the pill away.
///
/// WebView2 stops compositing a hidden window, and the pill is a transparent window, so after a
/// hide/show on Windows it could come back as an invisible, never-repainted surface: the hotkey
/// worked but there was no pill. Parking it off every screen keeps the webview live instead.
fn hide_pill(win: &WebviewWindow) {
    #[cfg(target_os = "windows")]
    {
        let monitors = win.available_monitors().unwrap_or_default();
        let (x, y) = park_origin(monitors.iter().map(|m| (m.position().x, m.position().y)));
        if let Err(e) = win.set_position(PhysicalPosition::new(x, y)) {
            log::error!("could not park the pill: {e}");
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = win.hide();
}

/// A spot left of and above every monitor, so a parked pill is on no screen at all.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn park_origin(monitor_origins: impl Iterator<Item = (i32, i32)>) -> (i32, i32) {
    let (x, y) = monitor_origins.fold((0, 0), |(x, y), (mx, my)| (x.min(mx), y.min(my)));
    (x - 4000, y - 4000)
}

/// Bottom-centre of the monitor the mouse is on, so the pill shows up where the user is working.
/// Falls back to the primary monitor when the cursor cannot be read (e.g. Wayland).
fn position_pill(win: &WebviewWindow) {
    let monitors = win.available_monitors().unwrap_or_default();
    let cursor = win.cursor_position().ok();
    let primary = win.primary_monitor().ok().flatten();

    // macOS lays displays out in points, and each display has its own scale, so Tauri's "physical"
    // monitor positions are not in one shared space there (and the cursor is scaled by the primary
    // display's factor). Work in points on macOS; Windows and X11 use one pixel space already.
    #[cfg(target_os = "macos")]
    let (to_unit, cursor_div) = (
        |m: &tauri::Monitor| m.scale_factor(),
        primary.as_ref().map_or(1.0, |m| m.scale_factor()),
    );
    #[cfg(not(target_os = "macos"))]
    let (to_unit, cursor_div) = (|_: &tauri::Monitor| 1.0, 1.0);

    let rect = |m: &tauri::Monitor| {
        let d = to_unit(m);
        Rect {
            x: m.position().x as f64 / d,
            y: m.position().y as f64 / d,
            w: m.size().width as f64 / d,
            h: m.size().height as f64 / d,
        }
    };

    let target = cursor
        .and_then(|c| {
            let (cx, cy) = (c.x / cursor_div, c.y / cursor_div);
            monitors.iter().find(|m| rect(m).contains(cx, cy)).cloned()
        })
        .or(primary);
    let Some(monitor) = target else { return };

    let screen = rect(&monitor);
    log::info!(
        "pill on {} {:?} (cursor {:?})",
        monitor.name().map_or("?", |n| n.as_str()),
        screen,
        cursor.map(|c| (c.x, c.y))
    );
    #[cfg(target_os = "macos")]
    {
        let (x, y) = pill_origin(screen, 190.0, 40.0, 90.0);
        let _ = win.set_position(LogicalPosition::new(x, y));
    }
    #[cfg(not(target_os = "macos"))]
    {
        let scale = monitor.scale_factor();
        let (w, h) = (190.0 * scale, 40.0 * scale);
        let (x, y) = pill_origin(screen, w, h, 90.0 * scale);
        let _ = win.set_position(PhysicalPosition::new(x as i32, y as i32));
    }
}

/// Logs to stderr and to `stfu.log` next to the config file, so a bundled app (no terminal) is debuggable.
fn init_logging() {
    let mut builder =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"));
    builder.format_timestamp_millis();
    // The speech library reports timings for every meeting chunk at info; keep only its problems.
    builder.filter_module("transcribe_cpp", log::LevelFilter::Warn);
    if let Ok(path) = Config::path() {
        let log_path = path.with_file_name("stfu.log");
        let _ = std::fs::create_dir_all(path.parent().unwrap());
        if let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(&log_path) {
            struct Tee(std::fs::File);
            impl std::io::Write for Tee {
                fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                    let _ = std::io::stderr().write_all(buf);
                    self.0.write(buf)
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    self.0.flush()
                }
            }
            builder.target(env_logger::Target::Pipe(Box::new(Tee(file))));
        }
    }
    builder.init();
}

pub fn run() {
    init_logging();

    let config = match Config::load() {
        Ok(c) => c,
        Err(e) => {
            log::error!("config error: {e:#}");
            Config::default()
        }
    };
    log::info!(
        "config: {} | profile {:?} | hotkey {:?} | stt {} @ {} | llm {} @ {} (enabled={})",
        Config::path().map(|p| p.display().to_string()).unwrap_or_default(),
        config.active_profile,
        config.hotkey,
        config.stt().model,
        config.stt().base_url,
        config.llm().model,
        config.llm().base_url,
        config.llm().enabled
    );

    let shared: SharedConfig = Arc::new(RwLock::new(config.clone()));

    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .manage(shared.clone())
        .manage(commands::HistoryPrompt::default())
        .invoke_handler(tauri::generate_handler![
            commands::get_config,
            commands::config_path,
            commands::save_config,
            commands::test_stt,
            commands::test_llm,
            commands::open_url,
            commands::languages,
            commands::permission_status,
            commands::request_permission,
            commands::open_pane,
            commands::app_version,
            commands::check_for_updates,
            commands::probe_local,
            commands::set_active_profile,
            commands::zen_models,
            commands::import_opencode_key,
            commands::history_days,
            commands::history_entries,
            commands::history_audio,
            commands::history_delete_day,
            commands::history_delete_audio,
            commands::history_open_folder,
            commands::history_settings,
            commands::history_status,
            commands::history_cleanup,
            commands::history_compress,
            commands::take_history_prompt,
            commands::copy_text,
            commands::last_dictation,
            commands::set_clipboard_mode,
            commands::set_warm_mode,
            commands::call_answer,
            commands::meeting_set_remind,
            commands::meeting_status,
            commands::meeting_download_model,
            commands::meeting_delete_model,
            commands::local_stt_status,
            commands::set_local_stt,
            commands::local_stt_download,
            commands::local_stt_delete,
            commands::meeting_open_folder,
            commands::meeting_set_apps,
            commands::hotkey_choices,
            commands::set_hotkey,
            commands::set_dictionary,
            commands::dictionary_preview,
            commands::dictionary_suggest,
            commands::pill_report,
            commands::set_stfu,
            commands::set_insert_mode,
        ])
        .on_window_event(|window, event| {
            // Closing the settings window hides it so it can be reopened from the tray.
            if window.label() == SETTINGS {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    hide_settings(&window.app_handle().clone());
                }
            }
        })
        .setup(move |app| {
            // Menu bar / tray app: no Dock icon, no app switcher entry. Tauri sets the activation
            // policy at runtime, so LSUIElement in Info.plist alone is not enough.
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            // Launch at login: make the OS registration match the config on every start, so the
            // setting follows the config file (and survives the app being moved by the updater).
            {
                use tauri_plugin_autostart::ManagerExt;
                let auto = app.autolaunch();
                let result = if config.launch_at_login { auto.enable() } else { auto.disable() };
                match result {
                    Ok(()) => log::info!("launch at login: {}", config.launch_at_login),
                    Err(e) => log::warn!("could not update launch-at-login registration: {e}"),
                }
            }

            // Profile submenu: swap the whole provider set (cloud vs fully local) in one click.
            let profile_items: Vec<CheckMenuItem<_>> = config
                .profiles
                .iter()
                .map(|p| {
                    CheckMenuItemBuilder::with_id(format!("profile:{}", p.name), &p.name)
                        .checked(p.name == config.active_profile)
                        .build(app)
                })
                .collect::<tauri::Result<_>>()?;
            let profile_refs: Vec<&dyn tauri::menu::IsMenuItem<_>> =
                profile_items.iter().map(|i| i as &dyn tauri::menu::IsMenuItem<_>).collect();
            let profile_menu = SubmenuBuilder::new(app, format!("Profile: {}", config.active_profile))
                .items(&profile_refs)
                .build()?;

            // Language submenu: switch dictation language without opening Settings.
            let current_lang = config.stt().language.trim().to_string();
            let lang_items: Vec<CheckMenuItem<_>> = lang::LANGUAGES
                .iter()
                .map(|(code, label)| {
                    CheckMenuItemBuilder::with_id(format!("lang:{code}"), *label)
                        .checked(*code == current_lang)
                        .build(app)
                })
                .collect::<tauri::Result<_>>()?;
            let lang_refs: Vec<&dyn tauri::menu::IsMenuItem<_>> =
                lang_items.iter().map(|i| i as &dyn tauri::menu::IsMenuItem<_>).collect();
            let language_menu = SubmenuBuilder::new(app, format!("Language: {}", lang::label(&current_lang)))
                .items(&lang_refs)
                .build()?;

            app.manage(commands::ProfileMenu {
                submenu: profile_menu.clone(),
                items: std::sync::Mutex::new(profile_items.clone()),
            });
            app.manage(commands::LangMenu {
                items: lang_items.clone(),
                submenu: language_menu.clone(),
            });

            // Tray with Settings, Language, Launch at login, Check for updates and Quit; the app has no main window.
            let settings = MenuItemBuilder::with_id("settings", "Settings…").build(app)?;
            let copy_last = MenuItemBuilder::with_id("copy-last", "Copy last dictation").build(app)?;
            let stfu = CheckMenuItemBuilder::with_id("stfu", "STFU mode: just the point")
                .checked(config.stfu.on)
                .build(app)?;
            app.manage(commands::StfuMenu(stfu.clone()));
            let remote = CheckMenuItemBuilder::with_id("remote", "Remote desktop mode: type, don't paste")
                .checked(config.insert == config::InsertMode::Type)
                .build(app)?;
            app.manage(commands::InsertMenu(remote.clone()));
            let autostart = CheckMenuItemBuilder::with_id("autostart", "Launch at login")
                .checked(config.launch_at_login)
                .build(app)?;
            let update = MenuItemBuilder::with_id("update", "Check for updates").build(app)?;
            let quit = MenuItemBuilder::with_id("quit", "Quit stfu").build(app)?;
            let menu = MenuBuilder::new(app)
                .items(&[&settings, &copy_last])
                .item(&profile_menu)
                .item(&language_menu)
                .items(&[&stfu, &remote, &autostart])
                .separator();
            #[cfg(target_os = "macos")]
            let meeting_item = MenuItemBuilder::with_id("meeting", START_MEETING).build(app)?;
            #[cfg(target_os = "macos")]
            app.manage(MeetingItem(meeting_item.clone()));
            #[cfg(target_os = "macos")]
            let menu = menu
                .item(&meeting_item)
                .item(&MenuItemBuilder::with_id("meeting-copy", "Copy last meeting transcript").build(app)?)
                .separator();
            let menu = menu.items(&[&update, &quit]).build()?;
            let autostart_item = autostart.clone();
            let stfu_item = stfu.clone();
            let remote_item = remote.clone();
            let shared_for_tray = shared.clone();
            let lang_items_for_tray = lang_items.clone();
            let language_menu_for_tray = language_menu.clone();
            let mut tray = TrayIconBuilder::with_id(TRAY)
                .menu(&menu)
                .tooltip(tray_tooltip(&hotkey::label(&config.hotkey)))
                .on_menu_event(move |app, event| match event.id.as_ref() {
                    "quit" => quit_app(app),
                    "settings" => show_settings(app),
                    "copy-last" => copy_last_dictation(),
                    #[cfg(target_os = "macos")]
                    "meeting" => toggle_meeting(app, &meeting_item),
                    #[cfg(target_os = "macos")]
                    "meeting-copy" => copy_last_meeting(),
                    "update" => updater::check_now(app.clone()),
                    "stfu" => {
                        // The menu has already flipped the tick; the config follows it.
                        let on = stfu_item.is_checked().unwrap_or(false);
                        let stfu = config::StfuConfig { on, ..shared_for_tray.read().unwrap().stfu.clone() };
                        if let Err(e) = set_stfu(app, stfu, true) {
                            log::error!("could not save STFU mode: {e:#}");
                            let _ = stfu_item.set_checked(!on);
                        }
                    }
                    "remote" => {
                        let on = remote_item.is_checked().unwrap_or(false);
                        let how = if on { config::InsertMode::Type } else { config::InsertMode::Paste };
                        if let Err(e) = set_insert(app, how, true) {
                            log::error!("could not save remote desktop mode: {e:#}");
                            let _ = remote_item.set_checked(!on);
                        }
                    }
                    id if id.starts_with("profile:") => {
                        let name = id.trim_start_matches("profile:").to_string();
                        if let Err(e) = commands::set_active_profile(
                            app.clone(),
                            app.state(),
                            app.state(),
                            app.state(),
                            name,
                        ) {
                            log::error!("could not switch profile: {e}");
                        }
                    }
                    id if id.starts_with("lang:") => {
                        let code = id.trim_start_matches("lang:").to_string();
                        // Radio behaviour: the clicked item wins, every other one clears.
                        for (item, (c, _)) in lang_items_for_tray.iter().zip(lang::LANGUAGES) {
                            let _ = item.set_checked(*c == code);
                        }
                        let _ = language_menu_for_tray
                            .set_text(format!("Language: {}", lang::label(&code)));
                        let mut cfg = shared_for_tray.write().unwrap();
                        cfg.active_mut().stt.language = code.clone();
                        let _ = app.emit_to(SETTINGS, "config-changed", ());
                        match cfg.save() {
                            Ok(()) => log::info!("dictation language set to {:?}", code),
                            Err(e) => log::warn!("could not save config: {e:#}"),
                        }
                    }
                    "autostart" => {
                        use tauri_plugin_autostart::ManagerExt;
                        let enable = autostart_item.is_checked().unwrap_or(true);
                        let auto = app.autolaunch();
                        let result = if enable { auto.enable() } else { auto.disable() };
                        match result {
                            Ok(()) => {
                                log::info!("launch at login set to {enable}");
                                let mut cfg = shared_for_tray.write().unwrap();
                                cfg.launch_at_login = enable;
                                if let Err(e) = cfg.save() {
                                    log::warn!("could not save config: {e:#}");
                                }
                            }
                            Err(e) => {
                                log::error!("could not change launch at login: {e}");
                                let _ = autostart_item.set_checked(!enable);
                            }
                        }
                    }
                    _ => {}
                });
            #[cfg(target_os = "macos")]
            {
                // Monochrome template image: macOS tints it for light/dark menu bars.
                let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/tray-template@2x.png"))?;
                tray = tray.icon(icon).icon_as_template(true);
            }
            #[cfg(not(target_os = "macos"))]
            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            tray.build(app)?;

            // Background auto-update: first check shortly after launch, then every few hours.
            updater::start(app.handle().clone());

            // A development test take (audio.rs) plays a file, not the microphone, and asks for no
            // permission, so it leaves no dialog behind.
            #[cfg(all(target_os = "macos", debug_assertions))]
            let ask = audio::test_take::recording().is_none();
            #[cfg(all(target_os = "macos", not(debug_assertions)))]
            let ask = true;

            // macOS applies a new Accessibility or Input Monitoring grant only to a freshly
            // started process, so watch for either landing and restart ourselves. Without this the
            // user grants the permission, nothing changes, and the app looks broken.
            #[cfg(target_os = "macos")]
            {
                let ax = permissions::accessibility_trusted();
                let im = permissions::input_monitoring_granted();
                log::info!("accessibility trusted: {ax} | input monitoring granted: {im}");
                if !ax && ask {
                    log::warn!("requesting Accessibility; will restart once granted");
                    permissions::request_accessibility();
                }
                if !ax || !im {
                    let handle = app.handle().clone();
                    std::thread::spawn(move || loop {
                        std::thread::sleep(Duration::from_secs(2));
                        if permissions::accessibility_trusted() != ax
                            || permissions::input_monitoring_granted() != im
                        {
                            log::info!("a permission changed; restarting to apply it");
                            handle.restart();
                        }
                    });
                }
            }

            // Input Monitoring is what makes the hotkey visible to the app. macOS shows its own
            // prompt the first time an event tap is created, but only once ever: someone who
            // misses it is left with a hotkey that silently does nothing, so ask explicitly and
            // surface the state in Settings.
            #[cfg(target_os = "macos")]
            let input_monitoring = {
                let granted = permissions::input_monitoring_granted();
                if !granted && ask {
                    log::warn!("requesting Input Monitoring; without it the hotkey cannot work");
                    permissions::request_input_monitoring();
                }
                granted
            };
            #[cfg(not(target_os = "macos"))]
            let input_monitoring = true;

            // First run, missing keys or missing permissions: open Settings so the user can see
            // exactly what is still needed instead of pressing the hotkey and getting nothing.
            #[cfg(target_os = "macos")]
            let permissions_ok = input_monitoring
                && permissions::accessibility_trusted()
                && permissions::microphone_granted();
            #[cfg(not(target_os = "macos"))]
            let permissions_ok = input_monitoring;
            if config.needs_setup() || !permissions_ok {
                show_settings(&app.handle().clone());
                request_upkeep(app.handle(), Upkeep::AfterTake);
            } else {
                request_upkeep(app.handle(), Upkeep::Launch);
            }

            // Windows: show the pill once, parked off-screen, so WebView2 composites it from the
            // start and it only ever moves after this (see hide_pill).
            #[cfg(target_os = "windows")]
            if let Some(win) = pill(app.handle()) {
                hide_pill(&win);
                if let Err(e) = win.show() {
                    log::error!("could not show the parked pill: {e}");
                }
            }

            // Global hotkey listener.
            let keys = config
                .hotkey
                .iter()
                .map(|k| hotkey::parse_key(k))
                .collect::<anyhow::Result<Vec<_>>>()
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            let (tx, rx) = mpsc::channel::<HotkeyEvent>();
            hotkey::set_switch(hotkey::switch_key(&config.stfu.key, &config.hotkey));
            #[cfg(debug_assertions)]
            let test_tx = tx.clone();
            hotkey::spawn(keys, tx);

            warm::spawn_keeper(shared.clone());
            // Speech to text on this machine: fetch its model on first run.
            local_stt::ensure_model(app.handle(), &config);
            #[cfg(target_os = "macos")]
            calls::spawn(app.handle().clone(), shared.clone());
            let recorder = Recorder::spawn();
            let handle = app.handle().clone();
            let cfg = shared.clone();
            std::thread::Builder::new()
                .name("pipeline".into())
                .spawn(move || pipeline_loop(handle, cfg, recorder, rx))
                .expect("spawn pipeline thread");

            // Development builds: STFU_TEST_TAKE plays a recording into one take (audio.rs). The
            // take starts once the pill has loaded and is cancelled when the recording ends, so
            // nothing is transcribed; then the app quits. STFU_TEST_TRACE names the file the
            // pill's trace of what it drew goes to. STFU_TEST_SWITCH presses the switch key that
            // many times during the take, and STFU_TEST_LET_GO lets go of the hotkey instead of
            // cancelling, so the take is processed (scripts/dump-check.py).
            #[cfg(debug_assertions)]
            if let Some(length) = audio::test_take::length() {
                let handle = app.handle().clone();
                let (presses, let_go) = (audio::test_take::presses(), audio::test_take::let_go());
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(4));
                    let _ = handle.emit_to(PILL, "pill-trace", true);
                    let _ = test_tx.send(HotkeyEvent::Down);
                    for _ in 0..presses {
                        std::thread::sleep(Duration::from_millis(150));
                        let _ = test_tx.send(HotkeyEvent::Switch);
                    }
                    std::thread::sleep(length + Duration::from_millis(600));
                    let end = if let_go { HotkeyEvent::Up } else { HotkeyEvent::Cancel };
                    let _ = test_tx.send(end);
                    std::thread::sleep(Duration::from_secs(if let_go { 6 } else { 2 }));
                    handle.exit(0);
                });
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

/// Owns the record -> transcribe -> clean -> paste flow. One recording at a time, but a new one
/// may start while the last is still being transcribed: takes are processed and pasted in order,
/// and a paste waits until the hotkey is released so it never lands mid-press.
fn pipeline_loop(
    app: AppHandle,
    cfg: SharedConfig,
    recorder: Recorder,
    rx: mpsc::Receiver<HotkeyEvent>,
) {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let client = reqwest::Client::new();
    // True while the hotkey is held for a take; pastes wait for it to drop.
    let holding = Arc::new(AtomicBool::new(false));
    let mut recording = false;
    let mut started_at = Instant::now();
    // The history record for the take in progress, stamped when the hotkey goes down.
    let mut take = history::new_record();
    // The take's claim on the pill (see `claim_pill`).
    let mut take_no = 0;
    // How often the switch key was pressed during this take (see `take_output`).
    let mut presses = 0;
    // The previous take's processing, which the next one waits for so pastes keep their order.
    let mut previous: Option<tokio::task::JoinHandle<()>> = None;

    while let Ok(ev) = rx.recv() {
        match ev {
            HotkeyEvent::Down => {
                log::info!("hotkey down");
                if recording {
                    continue;
                }
                match recorder.start() {
                    Ok(levels) => {
                        recording = true;
                        holding.store(true, Ordering::SeqCst);
                        started_at = Instant::now();
                        // Read before the pill appears: the app in front now is where the text goes.
                        take = history::new_record();
                        take.target_app = history::frontmost_app();
                        take_no = claim_pill(&app);
                        presses = 0;
                        // Read first: no lock may be held across the pill event.
                        let snapshot = cfg.read().unwrap().clone();
                        let style = usual_style(&snapshot);
                        // The local speech model loads in ~25 ms, while you speak.
                        if snapshot.local_stt == config::LocalStt::First {
                            local_stt::preload();
                        }
                        if warm::wanted(&snapshot) {
                            let client = client.clone();
                            rt.spawn(async move { warm::warm(&client, &snapshot, style).await });
                        }
                        set_take_output(&app, take_no, Output::Text(style));
                        set_take_state(&app, take_no, "recording", None);
                        let app2 = app.clone();
                        std::thread::spawn(move || {
                            // Only the newest level is sent: if the pill has fallen behind, levels
                            // it never drew are skipped rather than played late.
                            while let Ok(mut level) = levels.recv() {
                                while let Ok(newer) = levels.try_recv() {
                                    level = newer;
                                }
                                let _ = app2.emit_to(PILL, "level", level);
                            }
                        });
                    }
                    Err(e) => log::error!("start recording: {e:#}"),
                }
            }
            HotkeyEvent::Switch => {
                if !recording {
                    continue;
                }
                presses += 1;
                let output = take_output(&cfg.read().unwrap(), presses);
                log::info!("switch key: this take is {}", output.name());
                set_take_output(&app, take_no, output);
            }
            HotkeyEvent::Cancel => {
                if !recording {
                    continue;
                }
                recording = false;
                holding.store(false, Ordering::SeqCst);
                let _ = recorder.stop();
                take = history::new_record();
                if PILL_OWNER.load(Ordering::SeqCst) == take_no {
                    let _ = app.emit_to(PILL, "recording-ended", ());
                }
                release_pill(&app, take_no);
            }
            HotkeyEvent::Up => {
                log::info!("hotkey up");
                if !recording {
                    continue;
                }
                recording = false;
                holding.store(false, Ordering::SeqCst);
                let wav = recorder.stop();
                // Every take's recording ends here, including the ones dropped below as too
                // short or silent, which never send another state: the pill closes its report.
                if PILL_OWNER.load(Ordering::SeqCst) == take_no {
                    let _ = app.emit_to(PILL, "recording-ended", ());
                }
                let held = started_at.elapsed();
                let snapshot = cfg.read().unwrap().clone();
                let output = take_output(&snapshot, presses);
                let mut rec = std::mem::replace(&mut take, history::new_record());
                rec.profile = snapshot.active_profile.clone();
                rec.language = snapshot.stt().language.trim().to_string();
                rec.audio.held_ms = held.as_millis() as u64;
                // Taps shorter than this are almost always accidental.
                if held < Duration::from_millis(300) {
                    release_pill(&app, take_no);
                    continue;
                }
                let wav = match wav {
                    Ok(w) if w.is_empty() => {
                        // Nothing usable was recorded: hide the pill, no error.
                        release_pill(&app, take_no);
                        continue;
                    }
                    Ok(w) => w,
                    Err(e) => {
                        rec.outcome = "failed".into();
                        rec.error = Some(format!("recording: {e:#}"));
                        if snapshot.history.enabled {
                            record_history(&app, &rec);
                        }
                        finish(&app, take_no, Err(e));
                        continue;
                    }
                };
                // Keep the most recent take next to the config for debugging ("what did it hear?").
                if let Ok(path) = Config::path() {
                    let _ = std::fs::write(path.with_file_name("last.wav"), &wav);
                }
                rec.audio.bytes = wav.len();
                rec.audio.duration_ms = history::wav_duration_ms(&wav);
                if snapshot.history.enabled && snapshot.history.save_audio {
                    match history::dir().and_then(|root| history::save_audio(&root, &rec.id, &wav)) {
                        Ok(rel) => rec.audio.file = Some(rel),
                        Err(e) => log::warn!("could not keep audio for history: {e:#}"),
                    }
                }
                let doing = if output == Output::Dump { "Saving the file…" } else { "Transcribing…" };
                set_take_state(&app, take_no, "processing", Some(doing.into()));

                if snapshot.needs_setup() && output != Output::Dump {
                    show_settings(&app);
                }
                let (app2, client2, holding2) = (app.clone(), client.clone(), holding.clone());
                let (no, before) = (take_no, previous.take());
                previous = Some(rt.spawn(async move {
                    if let Some(before) = before {
                        let _ = before.await;
                    }
                    let t0 = Instant::now();
                    let result = match output {
                        Output::Text(style) => {
                            process(&app2, no, &holding2, &snapshot, &client2, wav, style, &mut rec).await
                        }
                        Output::Dump => dump(&app2, no, &holding2, &snapshot, &wav, &mut rec).await,
                    };
                    rec.total_ms = t0.elapsed().as_millis() as u64;
                    if let Err(e) = &result {
                        rec.outcome = "failed".into();
                        rec.error = Some(format!("{e:#}"));
                    }
                    if snapshot.history.enabled {
                        record_history(&app2, &rec);
                    }
                    finish(&app2, no, result);
                    request_upkeep(&app2, Upkeep::AfterTake);
                }));
            }
        }
    }
}

/// A take that produced text. `note` is shown on the pill, e.g. that the text went to the
/// clipboard because there was no text field to paste into.
struct Done {
    note: Option<&'static str>,
}

/// Returns `Ok(None)` when there was nothing worth pasting (no speech), so the caller stays quiet.
/// Fills `rec` with each stage's input, output and timing as it goes, including on failure.
#[allow(clippy::too_many_arguments)]
async fn process(
    app: &AppHandle,
    take_no: u64,
    holding: &Arc<AtomicBool>,
    cfg: &Config,
    client: &reqwest::Client,
    wav: Vec<u8>,
    style: llm::Style,
    rec: &mut history::Record,
) -> anyhow::Result<Option<Done>> {
    let t0 = Instant::now();
    rec.stt.base_url = cfg.stt().base_url.clone();
    rec.stt.api = cfg.stt().api.clone();
    rec.stt.model = cfg.stt().model.clone();
    // A missing local model starts downloading now; this take goes to the server meanwhile.
    local_stt::ensure_model(app, cfg);
    // Kept to check the audio if the transcript is one of Whisper's answers to silence.
    let heard = wav.clone();
    let transcribed = stt::transcribe_take(client, cfg, wav).await;
    rec.stt.duration_ms = t0.elapsed().as_millis() as u64;
    let raw = match transcribed {
        Ok(h) => {
            if h.engine == stt::Engine::Local {
                rec.stt.base_url = String::new();
                rec.stt.api = Some("local".into());
                rec.stt.model = local_stt::MODEL.file.into();
            }
            rec.stt.text = h.text.clone();
            rec.stt.response = Some(h.response);
            rec.stt.fell_back = h.fell_back;
            log::info!("stt on {} {:?}: {:?}", h.engine.name(), t0.elapsed(), h.text);
            h.text
        }
        Err(e) => {
            rec.stt.error = Some(format!("{e:#}"));
            return Err(e);
        }
    };
    let echo = dictionary::is_prompt_echo(&raw, &cfg.dictionary);
    if echo {
        log::info!("transcript is only the dictionary hint read back, treating it as silence");
    }
    let stock = !echo && hallucination::heard_nothing(&raw, &heard);
    if stock {
        log::info!("transcript is Whisper's stock answer to silence and nobody spoke, treating it as silence");
    }
    if echo || stock || !raw.chars().any(|c| c.is_alphanumeric()) {
        log::info!("no speech in transcript, skipping");
        rec.outcome = "no_speech".into();
        return Ok(None);
    }
    // Fix known mishearings before clean-up, so the model reads the right names; and again
    // after, in case it wrote one back.
    let (raw, fixes) = dictionary::resolve(&raw, &cfg.dictionary);
    rec.dictionary.extend(fixes);

    rec.llm.enabled = cfg.llm().enabled;
    rec.llm.base_url = cfg.llm().base_url.clone();
    rec.llm.model = cfg.llm().model.clone();
    let text = if cfg.llm().enabled {
        let doing = match style {
            llm::Style::Clean => "Cleaning up…",
            llm::Style::Stfu => "Getting to the point…",
        };
        set_take_state(app, take_no, "processing", Some(doing.into()));
        let t1 = Instant::now();
        let mut trace = llm::Trace::default();
        let cleaned = llm::cleanup_traced(client, cfg, &raw, style, &mut trace).await;
        rec.llm.duration_ms = t1.elapsed().as_millis() as u64;
        rec.llm.style = trace.style.name().into();
        rec.llm.wire = trace.wire.map(|w| format!("{w:?}").to_ascii_lowercase());
        rec.llm.prompt = trace.prompt;
        rec.llm.reply = trace.reply;
        match cleaned {
            Ok(clean) => {
                log::info!("llm {:?}: {clean:?}", t1.elapsed());
                rec.llm.cleaned = Some(clean.clone());
                clean
            }
            Err(e) => {
                log::warn!("cleanup failed, pasting raw transcript: {e:#}");
                rec.llm.error = Some(format!("{e:#}"));
                rec.llm.fell_back = true;
                raw.clone()
            }
        }
    } else {
        if style == llm::Style::Stfu {
            log::warn!("STFU take, but this profile's clean-up model is off: pasting the transcript as heard");
        }
        raw.clone()
    };
    let (text, fixes) = dictionary::resolve(&text, &cfg.dictionary);
    rec.dictionary.extend(fixes);
    if !rec.dictionary.is_empty() {
        let pairs: Vec<String> = rec.dictionary.iter().map(|f| format!("{} -> {}", f.from, f.to)).collect();
        log::info!("dictionary: {}", pairs.join(", "));
    }
    rec.output.text = text.clone();

    if !text.chars().any(|c| c.is_alphanumeric()) {
        log::info!("cleanup produced no text, skipping");
        rec.outcome = "empty_cleanup".into();
        return Ok(None);
    }
    set_last_dictation(
        app,
        LastDictation { text: text.clone(), ts: rec.ts.clone(), app: rec.target_app.as_ref().map(|a| a.name.clone()) },
    );

    let how = cfg.insert;
    let doing = match how {
        config::InsertMode::Paste => "Pasting…",
        config::InsertMode::Type => "Typing…",
    };
    let (to_paste, mode, paused) = (text.clone(), cfg.clipboard, holding.clone());
    let put = move |focus| inject::insert(&to_paste, how, mode.keeps(focus), &paused);
    let (focus, inserted) = deliver(app, take_no, holding, doing, rec, put).await?;
    let kept = inserted.kept;
    rec.output.typed = how == config::InsertMode::Type;
    rec.output.on_clipboard = kept;
    rec.outcome = "pasted".into();
    log::info!(
        "total {:?} | {how:?} | focus {} | left on clipboard: {kept} | could not type: {}",
        t0.elapsed(),
        focus.as_str(),
        inserted.left_out
    );
    let note = match (inserted.left_out, kept && focus == focus::Focus::NoTextField) {
        (1.., _) => Some("Couldn't type it all: copied"),
        (0, true) => Some("Copied to clipboard"),
        (0, false) => None,
    };
    Ok(Some(Done { note }))
}

/// File dump mode: saves the recording as a WAV file and pastes the file itself, for a chat with
/// a model that listens to audio. Nothing is transcribed or cleaned up.
async fn dump(
    app: &AppHandle,
    take_no: u64,
    holding: &AtomicBool,
    cfg: &Config,
    wav: &[u8],
    rec: &mut history::Record,
) -> anyhow::Result<Option<Done>> {
    let file = dump::dir().and_then(|root| dump::save(&root, &rec.id, wav))?;
    log::info!("file dump saved to {}", file.display());
    rec.output.file = Some(file.display().to_string());
    if cfg.insert == config::InsertMode::Type {
        log::info!("remote desktop mode cannot type a file, so the file dump is pasted");
    }
    let mode = cfg.clipboard;
    let put = move |focus| {
        let keep = mode.keeps(focus);
        inject::paste_file(&file, keep).map(|()| keep)
    };
    let (focus, kept) = deliver(app, take_no, holding, "Pasting the file…", rec, put).await?;
    rec.output.on_clipboard = kept;
    rec.outcome = "dumped".into();
    log::info!("file dump pasted | focus {} | left on clipboard: {kept}", focus.as_str());
    let note = (kept && focus == focus::Focus::NoTextField).then_some("Audio file copied");
    Ok(Some(Done { note }))
}

/// Puts a take where the cursor is with `put`, once the hotkey is let go, and records how that
/// went. `put` is told where the focus is, which decides whether the take also stays on the
/// clipboard: with no text field to paste into it would otherwise be lost. It is still pasted
/// either way: the check can be wrong, and some apps take a paste without a text field in focus.
async fn deliver<T: Send + 'static>(
    app: &AppHandle,
    take_no: u64,
    holding: &AtomicBool,
    doing: &str,
    rec: &mut history::Record,
    put: impl FnOnce(focus::Focus) -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<(focus::Focus, T)> {
    // The user may already be holding the hotkey for the next take: a paste now would be
    // combined with the held key, so wait for the release.
    while holding.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    set_take_state(app, take_no, "processing", Some(doing.into()));
    let t = Instant::now();
    let done = tokio::task::spawn_blocking(move || {
        let focus = focus::current();
        put(focus).map(|out| (focus, out))
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|r| r);
    rec.output.paste_ms = t.elapsed().as_millis() as u64;
    match &done {
        Ok((focus, _)) => {
            rec.output.pasted = true;
            rec.output.focus = Some(focus.as_str().into());
        }
        Err(e) => rec.output.paste_error = Some(format!("{e:#}")),
    }
    done
}

/// Why history upkeep was asked for, which decides how far it may go.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Upkeep {
    /// After a dictation: compress if due, then delete in automatic mode.
    AfterTake,
    /// At launch: like a dictation, and if a deletion waits for a yes, open Settings to ask.
    Launch,
    /// "Compress now": compress every past day regardless of the limit, never delete.
    CompressNow,
}

/// True while older recordings are being compressed, so Settings can say so and hold back a
/// deletion that the compression may make unnecessary.
pub(crate) static COMPRESSING: AtomicBool = AtomicBool::new(false);
static UPKEEP_RUNNING: AtomicBool = AtomicBool::new(false);
static UPKEEP_AGAIN: AtomicBool = AtomicBool::new(false);
static UPKEEP_DELETE: AtomicBool = AtomicBool::new(false);
static UPKEEP_ASK: AtomicBool = AtomicBool::new(false);
static UPKEEP_FORCE: AtomicBool = AtomicBool::new(false);

/// Keeps the history inside its limits, on a thread of its own so a dictation never waits for
/// it (compressing a few hundred MB takes seconds). Requests made while it runs are merged into
/// one more pass rather than run side by side.
///
/// First, once history nears its size limit, past days' recordings are compressed: lossless, so
/// it never asks. Whatever is still over the limits is then deleted straight away in automatic
/// mode; in confirm mode (the default) it is only flagged in Settings, never deleted.
pub(crate) fn request_upkeep(app: &AppHandle, why: Upkeep) {
    match why {
        Upkeep::AfterTake => UPKEEP_DELETE.store(true, Ordering::SeqCst),
        Upkeep::Launch => {
            UPKEEP_DELETE.store(true, Ordering::SeqCst);
            UPKEEP_ASK.store(true, Ordering::SeqCst);
        }
        Upkeep::CompressNow => UPKEEP_FORCE.store(true, Ordering::SeqCst),
    }
    UPKEEP_AGAIN.store(true, Ordering::SeqCst);
    if UPKEEP_RUNNING.swap(true, Ordering::SeqCst) {
        return; // the running pass picks this up
    }
    let app = app.clone();
    std::thread::spawn(move || loop {
        while UPKEEP_AGAIN.swap(false, Ordering::SeqCst) {
            upkeep_pass(&app);
        }
        UPKEEP_RUNNING.store(false, Ordering::SeqCst);
        // A request that landed between the last check and the store above still gets its pass.
        if !UPKEEP_AGAIN.load(Ordering::SeqCst) || UPKEEP_RUNNING.swap(true, Ordering::SeqCst) {
            break;
        }
    });
}

fn upkeep_pass(app: &AppHandle) {
    let h = app.state::<SharedConfig>().read().unwrap().history.clone();
    let Ok(root) = history::dir() else { return };
    let today = history::today();
    let (force, delete, ask) = (
        UPKEEP_FORCE.swap(false, Ordering::SeqCst),
        UPKEEP_DELETE.swap(false, Ordering::SeqCst),
        UPKEEP_ASK.swap(false, Ordering::SeqCst),
    );

    if force || history::compression_due(&root, h.limits(), &today) {
        let days = history::compressible_days(&root, &today);
        if !days.is_empty() {
            COMPRESSING.store(true, Ordering::SeqCst);
            let _ = app.emit_to(SETTINGS, "history-changed", ());
            let (mut was, mut now) = (0u64, 0u64);
            for day in &days {
                match history::compress_day(&root, day) {
                    Ok((a, b)) => (was, now) = (was + a, now + b),
                    Err(e) => log::warn!("could not compress the recordings of {day}: {e:#}"),
                }
            }
            log::info!(
                "compressed the recordings of {} day(s): {} KB -> {} KB",
                days.len(),
                was / 1024,
                now / 1024
            );
        }
    }
    // Also clears a flag set for a request that turned out to have nothing to compress.
    if COMPRESSING.swap(false, Ordering::SeqCst) {
        let _ = app.emit_to(SETTINGS, "history-changed", ());
    }

    if !delete {
        return;
    }
    let plan = history::plan(&root, h.limits(), &today);
    if plan.is_empty() {
        return;
    }
    if h.confirm_cleanup {
        let _ = app.emit_to(SETTINGS, "history-changed", ());
        if ask {
            // Old or excess history is waiting for a yes: ask once per launch, on the History tab.
            log::info!("history is over its limits; asking before cleaning up");
            app.state::<commands::HistoryPrompt>().0.store(true, Ordering::SeqCst);
            show_settings(app);
        }
        return;
    }
    match history::apply(&root, &plan) {
        Ok(()) => {
            let _ = app.emit_to(SETTINGS, "history-changed", ());
        }
        Err(e) => log::warn!("history cleanup failed: {e:#}"),
    }
}

/// Appends the take to today's history file and lets an open Settings window refresh its list.
fn record_history(app: &AppHandle, rec: &history::Record) {
    match history::dir().and_then(|root| history::append(&root, rec)) {
        Ok(()) => {
            let _ = app.emit_to(SETTINGS, "history-changed", &rec.id);
        }
        Err(e) => log::warn!("could not write history: {e:#}"),
    }
}

fn finish(app: &AppHandle, take_no: u64, result: anyhow::Result<Option<Done>>) {
    let hide_after = match result {
        Ok(None) => Duration::ZERO,
        Ok(Some(Done { note: None })) => {
            set_take_state(app, take_no, "done", None);
            Duration::from_millis(1000) // ripple + fade-out play inside the webview
        }
        Ok(Some(Done { note: Some(note) })) => {
            set_take_state(app, take_no, "done", Some(note.into()));
            Duration::from_millis(2200) // long enough to read; the webview fades it out first
        }
        Err(e) => {
            log::error!("dictation failed: {e:#}");
            let short: String = e.to_string().chars().take(60).collect();
            set_take_state(app, take_no, "error", Some(short));
            Duration::from_millis(2500)
        }
    };
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(hide_after);
        release_pill(&app, take_no);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    // A laptop at the origin with a bigger external display to its right and one above it,
    // laid out the way macOS reports them (points, top-left origin, negative y above).
    const LAPTOP: Rect = Rect { x: 0.0, y: 0.0, w: 1512.0, h: 982.0 };
    const RIGHT: Rect = Rect { x: 1512.0, y: -200.0, w: 2560.0, h: 1440.0 };
    const ABOVE: Rect = Rect { x: 0.0, y: -1080.0, w: 1920.0, h: 1080.0 };

    #[test]
    fn contains_is_half_open_so_shared_edges_pick_one_screen() {
        assert!(LAPTOP.contains(0.0, 0.0));
        assert!(!LAPTOP.contains(1512.0, 10.0));
        assert!(RIGHT.contains(1512.0, 10.0));
        assert!(ABOVE.contains(100.0, -1.0));
        assert!(!LAPTOP.contains(100.0, -1.0));
    }

    #[test]
    fn parked_pill_is_off_every_screen() {
        assert_eq!(park_origin([(0, 0)].into_iter()), (-4000, -4000));
        // A monitor left of and above the primary pushes the parking spot further out.
        assert_eq!(park_origin([(0, 0), (-2560, -1440), (3840, 0)].into_iter()), (-6560, -5440));
        assert_eq!(park_origin(std::iter::empty()), (-4000, -4000));
    }

    #[test]
    fn each_switch_press_goes_one_step_round_through_a_file_dump_and_back() {
        use llm::Style::{Clean, Stfu};
        let steps = |cfg: &Config| (0..4).map(|n| take_output(cfg, n)).collect::<Vec<_>>();
        let mut cfg = Config::default();
        assert_eq!(steps(&cfg), [Output::Text(Clean), Output::Text(Stfu), Output::Dump, Output::Text(Clean)]);
        cfg.stfu.on = true;
        assert_eq!(steps(&cfg), [Output::Text(Stfu), Output::Text(Clean), Output::Dump, Output::Text(Stfu)]);
    }

    #[test]
    fn pill_is_bottom_centre_of_the_chosen_screen() {
        assert_eq!(pill_origin(LAPTOP, 190.0, 40.0, 90.0), (661.0, 852.0));
        assert_eq!(pill_origin(RIGHT, 190.0, 40.0, 90.0), (2697.0, 1110.0));
        assert_eq!(pill_origin(ABOVE, 190.0, 40.0, 90.0), (865.0, -130.0));
    }
}
