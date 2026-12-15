//! Tauri commands used by the settings window.

use crate::config::Config;
use crate::dictionary::{self, Entry};
use crate::{audio, history, lang, llm, stt, SharedConfig};
use tauri::menu::{CheckMenuItem, Submenu};
use tauri::{Emitter, State, Wry};

/// The tray's language submenu, so a change made in Settings updates the menu too.
/// The tray's "STFU mode" tick, kept in step when Settings changes it.
pub struct StfuMenu(pub CheckMenuItem<Wry>);

pub struct LangMenu {
    pub items: Vec<CheckMenuItem<Wry>>,
    pub submenu: Submenu<Wry>,
}

#[tauri::command]
pub fn get_config(state: State<'_, SharedConfig>) -> Config {
    state.read().unwrap().clone()
}

#[tauri::command]
pub fn config_path() -> String {
    Config::path().map(|p| p.display().to_string()).unwrap_or_default()
}

#[tauri::command]
pub fn save_config(
    state: State<'_, SharedConfig>,
    lang_menu: State<'_, LangMenu>,
    profile_menu: State<'_, ProfileMenu>,
    mut cfg: Config,
) -> Result<(), String> {
    // The hotkey is owned by `set_hotkey`, which applies it live, the dictionary by
    // `set_dictionary`, STFU mode by `set_stfu`, warming by `set_warm_mode`, speech to text on
    // this machine by `set_local_stt` and the call reminder by `meeting_set_remind`; a save from
    // a window that loaded the config earlier must not put old values back. Read and written
    // under one lock, so a tray change in between is not lost.
    // The menus are updated after the lock is released.
    {
        let mut live = state.write().unwrap();
        cfg.hotkey = live.hotkey.clone();
        cfg.hotkey_rev = live.hotkey_rev;
        cfg.dictionary = live.dictionary.clone();
        cfg.stfu = live.stfu.clone();
        cfg.warm = live.warm;
        cfg.local_stt = live.local_stt;
        cfg.meeting.remind = live.meeting.remind;
        cfg.save().map_err(|e| format!("{e:#}"))?;
        *live = cfg.clone();
    }
    crate::warm::nudge();
    sync_profile_menu(&profile_menu, &cfg);
    let code = cfg.stt().language.trim().to_string();
    for (item, (c, _)) in lang_menu.items.iter().zip(lang::LANGUAGES) {
        let _ = item.set_checked(*c == code);
    }
    let _ = lang_menu.submenu.set_text(format!("Language: {}", lang::label(&code)));
    log::info!("config saved");
    Ok(())
}

#[derive(serde::Serialize)]
pub struct Language {
    pub code: String,
    pub label: String,
}

/// The language list shown in Settings; same source as the tray submenu.
#[tauri::command]
pub fn languages() -> Vec<Language> {
    lang::LANGUAGES
        .iter()
        .map(|(code, label)| Language { code: (*code).into(), label: (*label).into() })
        .collect()
}

/// Sends half a second of silence to the transcription endpoint. A 200 proves URL, model and key.
#[tauri::command]
pub async fn test_stt(cfg: Config) -> Result<String, String> {
    let client = reqwest::Client::new();
    let wav = audio::silent_wav(0.6).map_err(|e| format!("{e:#}"))?;
    let t = std::time::Instant::now();
    stt::transcribe(&client, &cfg, wav)
        .await
        .map(|_| format!("Works. {} responded in {} ms.", cfg.stt().model, t.elapsed().as_millis()))
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub async fn test_llm(cfg: Config) -> Result<String, String> {
    let client = reqwest::Client::new();
    let t = std::time::Instant::now();
    llm::cleanup(&client, &cfg, "um so this is like a test, a test of the, uh, cleanup model")
        .await
        .map(|out| format!("Works in {} ms: “{}”", t.elapsed().as_millis(), out.chars().take(80).collect::<String>()))
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub fn open_url(url: String) -> Result<(), String> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("refusing to open a non-http URL".into());
    }
    #[cfg(target_os = "macos")]
    let result = std::process::Command::new("open").arg(&url).spawn();
    #[cfg(target_os = "windows")]
    let result = std::process::Command::new("cmd").args(["/C", "start", "", &url]).spawn();
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    let result = std::process::Command::new("xdg-open").arg(&url).spawn();
    result.map(|_| ()).map_err(|e| e.to_string())
}

#[derive(serde::Serialize)]
pub struct ModelInfo {
    pub id: String,
    pub free: bool,
    pub wire: String,
}

/// Live model list from OpenCode Zen. Free models are the ones Zen prices at zero, which today
/// all carry a "-free" suffix or are the two long-standing free ids.
#[tauri::command]
pub async fn zen_models(api_key: String) -> Result<Vec<ModelInfo>, String> {
    let base = "https://opencode.ai/zen/v1";
    let client = reqwest::Client::new();
    let mut req = client.get(format!("{base}/models"));
    if !api_key.trim().is_empty() {
        req = req.bearer_auth(api_key.trim());
    }
    let res = req
        .send()
        .await
        .map_err(|e| format!("could not reach OpenCode Zen: {e}"))?;
    if res.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err("OpenCode rejected this key. Copy a new one from opencode.ai/zen.".into());
    }
    let v: serde_json::Value = res
        .error_for_status()
        .map_err(|e| format!("OpenCode Zen refused the model list: {e}"))?
        .json()
        .await
        .map_err(|e| format!("unexpected response from OpenCode Zen: {e}"))?;
    let mut out: Vec<ModelInfo> = v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["id"].as_str().map(str::to_string))
        .map(|id| {
            let free = id.ends_with("-free") || id == "big-pickle" || id == "union-alpha";
            let wire = format!("{:?}", llm::wire_for(base, &id, None)).to_ascii_lowercase();
            ModelInfo { id, free, wire }
        })
        .collect();
    out.sort_by(|a, b| b.free.cmp(&a.free).then_with(|| a.id.cmp(&b.id)));
    Ok(out)
}

/// The OpenCode CLI stores provider credentials in auth.json. If the user has already logged in
/// to Zen there, reuse that key instead of asking them to copy it again.
#[tauri::command]
pub fn import_opencode_key() -> Result<String, String> {
    let mut candidates = Vec::new();
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".local/share/opencode/auth.json"));
    }
    if let Some(data) = dirs::data_dir() {
        candidates.push(data.join("opencode/auth.json"));
    }
    if let Some(data) = dirs::data_local_dir() {
        candidates.push(data.join("opencode/auth.json"));
    }
    for path in &candidates {
        let Ok(text) = std::fs::read_to_string(path) else { continue };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
        if let Some(key) = v["opencode"]["key"].as_str() {
            log::info!("imported OpenCode Zen key from {}", path.display());
            return Ok(key.to_string());
        }
    }
    Err("No OpenCode Zen credentials found. Run `opencode auth login`, pick OpenCode Zen, or paste a key from opencode.ai/zen.".into())
}

#[derive(serde::Serialize)]
pub struct Permission {
    /// Stable key used by the UI and by `request_permission`.
    pub key: String,
    pub label: String,
    pub granted: bool,
    /// Why the app needs it, in the user's terms.
    pub detail: String,
    /// True while the OS is still willing to show its own prompt.
    pub can_prompt: bool,
}

/// Every OS permission the app needs, with its current state. Platform-specific: macOS gates
/// microphone, accessibility and input monitoring; Windows only really gates the microphone.
#[tauri::command]
pub fn permission_status() -> Vec<Permission> {
    #[cfg(target_os = "macos")]
    {
        use crate::permissions as p;
        let mic = p::microphone_granted();
        let ax = p::accessibility_trusted();
        let im = p::input_monitoring_granted();
        vec![
            Permission {
                key: "microphone".into(),
                label: "Microphone".into(),
                granted: mic,
                detail: "Records your voice while the hotkey is held. Without it macOS hands the app silence instead of an error.".into(),
                can_prompt: !mic,
            },
            Permission {
                key: "input_monitoring".into(),
                label: "Input Monitoring".into(),
                granted: im,
                detail: "Lets the app notice the hotkey being held anywhere. Without it the hotkey does nothing at all.".into(),
                can_prompt: !im,
            },
            Permission {
                key: "accessibility".into(),
                label: "Accessibility".into(),
                granted: ax,
                detail: "Pastes the finished text into whatever app you are typing in. The app restarts itself once you grant this.".into(),
                can_prompt: !ax,
            },
        ]
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mic = crate::audio::input_device_available();
        vec![Permission {
            key: "microphone".into(),
            label: "Microphone".into(),
            granted: mic,
            detail: "Records your voice while the hotkey is held. If this is red, allow desktop apps to use the microphone in Windows privacy settings.".into(),
            can_prompt: false,
        }]
    }
}

/// Ask the OS to show its own prompt for a permission, or open the relevant settings pane when
/// the OS will no longer prompt (macOS only ever asks once).
#[tauri::command]
pub fn request_permission(key: String) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        use crate::permissions as p;
        match key.as_str() {
            "microphone" => {
                if p::microphone_granted() {
                    return Ok(());
                }
                p::request_microphone(|granted| log::info!("microphone prompt result: {granted}"));
                open_pane("microphone")
            }
            "input_monitoring" => {
                if !p::request_input_monitoring() {
                    open_pane("input_monitoring")?;
                }
                Ok(())
            }
            "accessibility" => {
                p::request_accessibility();
                open_pane("accessibility")
            }
            "screen_recording" => {
                if !p::request_screen_recording() {
                    open_pane("screen_recording")?;
                }
                Ok(())
            }
            other => Err(format!("unknown permission: {other}")),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = key;
        open_pane("microphone")
    }
}

/// Opens the OS settings page for a permission. Kept separate from `open_url` so the app never
/// opens an arbitrary non-http scheme on request from the webview.
#[tauri::command]
pub fn open_pane(key: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let url = match key {
            "microphone" => "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone",
            "accessibility" => "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
            "input_monitoring" => "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent",
            "screen_recording" => "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture",
            other => return Err(format!("unknown settings pane: {other}")),
        };
        std::process::Command::new("open")
            .arg(url)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(target_os = "windows")]
    {
        let url = match key {
            "microphone" => "ms-settings:privacy-microphone",
            other => return Err(format!("unknown settings pane: {other}")),
        };
        std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        // No per-permission settings pane to open on Linux.
        let _ = key;
        Ok(())
    }
}

/// Version of the running app, shown in Settings next to the update button.
#[tauri::command]
pub fn app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// Check GitHub for a newer release. Returns a message for the UI. When an update exists it is
/// downloaded and installed, and the app restarts, so this call does not return normally.
#[tauri::command]
pub async fn check_for_updates(app: tauri::AppHandle) -> Result<String, String> {
    match crate::updater::check_and_install(&app).await {
        Ok(Some(version)) => Ok(format!("Updating to {version}. stfu will restart.")),
        Ok(None) => Ok(format!("Up to date (version {}).", env!("CARGO_PKG_VERSION"))),
        Err(e) => Err(format!("{e:#}")),
    }
}

#[derive(serde::Serialize)]
pub struct LocalStatus {
    pub ollama_up: bool,
    pub ollama_models: Vec<String>,
    pub whisper_up: bool,
}

/// Is anything usable running on this machine right now? Drives the green/red hints in Settings
/// so a local profile can be set up without guesswork.
#[tauri::command]
pub async fn probe_local(ollama_url: String, whisper_url: String) -> LocalStatus {
    let client = reqwest::Client::new();
    let ollama_models = ollama_models_inner(&client, &ollama_url).await.unwrap_or_default();
    let whisper_up = reachable(&client, &whisper_url).await;
    LocalStatus {
        ollama_up: !ollama_models.is_empty() || reachable(&client, &ollama_url).await,
        ollama_models,
        whisper_up,
    }
}

async fn reachable(client: &reqwest::Client, url: &str) -> bool {
    let base = url.trim_end_matches('/').trim_end_matches("/v1");
    client
        .get(base)
        .timeout(std::time::Duration::from_millis(1200))
        .send()
        .await
        .is_ok()
}

/// Models already pulled in Ollama. Uses the native `/api/tags`, which lives beside `/v1`.
async fn ollama_models_inner(client: &reqwest::Client, url: &str) -> Option<Vec<String>> {
    let base = url.trim_end_matches('/').trim_end_matches("/v1");
    let v: serde_json::Value = client
        .get(format!("{base}/api/tags"))
        .timeout(std::time::Duration::from_millis(1500))
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    Some(
        v["models"]
            .as_array()?
            .iter()
            .filter_map(|m| m["name"].as_str().map(str::to_string))
            .collect(),
    )
}

/// Switch profile without opening Settings. Keeps the tray menu and the config in step.
#[tauri::command]
pub fn set_active_profile(
    app: tauri::AppHandle,
    state: State<'_, SharedConfig>,
    profile_menu: State<'_, ProfileMenu>,
    lang_menu: State<'_, LangMenu>,
    name: String,
) -> Result<(), String> {
    let mut cfg = state.write().unwrap();
    if !cfg.profiles.iter().any(|p| p.name == name) {
        return Err(format!("no profile called {name}"));
    }
    cfg.active_profile = name.clone();
    cfg.save().map_err(|e| format!("{e:#}"))?;
    sync_profile_menu(&profile_menu, &cfg);
    // The language lives in the profile, so the language menu follows it.
    let code = cfg.stt().language.trim().to_string();
    for (item, (c, _)) in lang_menu.items.iter().zip(lang::LANGUAGES) {
        let _ = item.set_checked(*c == code);
    }
    let _ = lang_menu.submenu.set_text(format!("Language: {}", lang::label(&code)));
    log::info!("profile switched to {name:?}");
    crate::warm::nudge();
    let _ = app.emit_to("settings", "config-changed", ());
    Ok(())
}

/// The tray's profile submenu. Rebuilt when profiles are added or removed in Settings.
pub struct ProfileMenu {
    pub submenu: Submenu<Wry>,
    pub items: std::sync::Mutex<Vec<CheckMenuItem<Wry>>>,
}

pub fn sync_profile_menu(menu: &ProfileMenu, cfg: &Config) {
    let items = menu.items.lock().unwrap();
    for item in items.iter() {
        let checked = item.text().map(|t| t == cfg.active_profile).unwrap_or(false);
        let _ = item.set_checked(checked);
    }
    let _ = menu.submenu.set_text(format!("Profile: {}", cfg.active_profile));
}

/// Days that have history, newest first, with how many dictations each holds.
#[tauri::command]
pub fn history_days() -> Result<Vec<history::Day>, String> {
    history::dir().and_then(|root| history::days(&root)).map_err(|e| format!("{e:#}"))
}

/// Every record of one day (`YYYY-MM-DD`), newest first.
#[tauri::command]
pub fn history_entries(day: String) -> Result<Vec<serde_json::Value>, String> {
    history::dir().and_then(|root| history::read_day(&root, &day)).map_err(|e| format!("{e:#}"))
}

/// A take's WAV, as raw bytes so the webview can play it without a JSON number array.
#[tauri::command]
pub fn history_audio(id: String) -> Result<tauri::ipc::Response, String> {
    history::dir()
        .and_then(|root| history::read_audio(&root, &id))
        .map(tauri::ipc::Response::new)
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub fn history_delete_day(day: String) -> Result<(), String> {
    history::dir().and_then(|root| history::delete_day(&root, &day)).map_err(|e| format!("{e:#}"))?;
    log::info!("deleted history for {day}");
    Ok(())
}

/// Deletes a day's recordings and keeps its transcripts.
#[tauri::command]
pub fn history_delete_audio(day: String) -> Result<(), String> {
    if crate::COMPRESSING.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("Older recordings are being compressed. Try again in a moment.".into());
    }
    history::dir().and_then(|root| history::delete_audio(&root, &day)).map_err(|e| format!("{e:#}"))?;
    log::info!("deleted the recordings of {day}");
    Ok(())
}

/// Opens the history folder in Finder / Explorer / the file manager. Always this one fixed path.
#[tauri::command]
pub fn history_open_folder() -> Result<(), String> {
    open_folder(&history::dir().map_err(|e| format!("{e:#}"))?)
}

fn open_folder(root: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
    #[cfg(target_os = "macos")]
    let result = std::process::Command::new("open").arg(root).spawn();
    #[cfg(target_os = "windows")]
    let result = std::process::Command::new("explorer").arg(root).spawn();
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    let result = std::process::Command::new("xdg-open").arg(root).spawn();
    result.map(|_| ()).map_err(|e| e.to_string())
}

/// Save the History tab's options (on/off, audio, retention) without touching the rest of the form.
/// Returns the new status, since changing a limit changes what a cleanup would do.
#[tauri::command]
pub fn history_settings(
    app: tauri::AppHandle,
    state: State<'_, SharedConfig>,
    history: crate::config::HistoryConfig,
) -> Result<HistoryStatus, String> {
    let mut cfg = state.write().unwrap();
    cfg.history = history;
    cfg.save().map_err(|e| format!("{e:#}"))?;
    log::info!("history settings: {:?}", cfg.history);
    let h = cfg.history.clone();
    drop(cfg);
    // A lower limit may call for compression; never for deleting, that waits for a dictation or
    // for "Clean up now".
    let root = history::dir().map_err(|e| format!("{e:#}"))?;
    if history::compression_due(&root, h.limits(), &history::today()) {
        start_compressing(&app);
    }
    status_for(&h)
}

/// Marks compression as running before the background pass starts, so the status returned right
/// after already says so instead of offering a deletion the compression may make unnecessary.
fn start_compressing(app: &tauri::AppHandle) {
    crate::COMPRESSING.store(true, std::sync::atomic::Ordering::SeqCst);
    crate::request_upkeep(app, crate::Upkeep::CompressNow);
}

/// "Compress now": losslessly compress every past day's recordings, whatever the limits say.
#[tauri::command]
pub fn history_compress(app: tauri::AppHandle, state: State<'_, SharedConfig>) -> Result<HistoryStatus, String> {
    let h = state.read().unwrap().history.clone();
    let root = history::dir().map_err(|e| format!("{e:#}"))?;
    if !history::compressible_days(&root, &history::today()).is_empty() {
        start_compressing(&app);
    }
    status_for(&h)
}

#[derive(serde::Serialize)]
pub struct HistoryStatus {
    pub path: String,
    pub usage: history::Usage,
    /// What a cleanup would delete right now under the current limits.
    pub plan: history::Plan,
    /// The recordings are past the warning share of the size cap.
    pub near_limit: bool,
    /// Older recordings are being compressed right now.
    pub compressing: bool,
}

fn status_for(h: &crate::config::HistoryConfig) -> Result<HistoryStatus, String> {
    let root = history::dir().map_err(|e| format!("{e:#}"))?;
    let today = history::today();
    let usage = history::usage(&root, &today);
    let limits = h.limits();
    let near_limit =
        limits.max_bytes > 0 && usage.audio_bytes as f64 >= limits.max_bytes as f64 * history::WARN_AT;
    Ok(HistoryStatus {
        path: root.display().to_string(),
        plan: history::plan(&root, limits, &today),
        usage,
        near_limit,
        compressing: crate::COMPRESSING.load(std::sync::atomic::Ordering::SeqCst),
    })
}

/// Disk use, and whether the limits call for a cleanup, for the History tab's warning.
#[tauri::command]
pub fn history_status(state: State<'_, SharedConfig>) -> Result<HistoryStatus, String> {
    let h = state.read().unwrap().history.clone();
    status_for(&h)
}

/// Run the cleanup the user just confirmed. The plan is rebuilt here rather than taken from the
/// webview, so only what the current limits allow can ever be deleted.
#[tauri::command]
pub fn history_cleanup(state: State<'_, SharedConfig>) -> Result<HistoryStatus, String> {
    if crate::COMPRESSING.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("Older recordings are being compressed, which may free enough space. Try again in a moment.".into());
    }
    let h = state.read().unwrap().history.clone();
    let root = history::dir().map_err(|e| format!("{e:#}"))?;
    let plan = history::plan(&root, h.limits(), &history::today());
    history::apply(&root, &plan).map_err(|e| format!("{e:#}"))?;
    status_for(&h)
}

/// Set at launch when history is over its limits and cleanup waits for the user, so Settings
/// opens on the History tab. A flag rather than an event: the page may not be listening yet.
#[derive(Default)]
pub struct HistoryPrompt(pub std::sync::atomic::AtomicBool);

#[tauri::command]
pub fn take_history_prompt(prompt: State<'_, HistoryPrompt>) -> bool {
    prompt.0.swap(false, std::sync::atomic::Ordering::SeqCst)
}

/// Clipboard write from the native side: reliable in every webview, unlike navigator.clipboard.
#[tauri::command]
pub fn copy_text(text: String) -> Result<(), String> {
    arboard::Clipboard::new()
        .and_then(|mut c| c.set_text(text))
        .map_err(|e| format!("could not copy: {e}"))
}

/// The last dictation that produced text, for the Settings card. None before the first one.
#[tauri::command]
pub fn last_dictation() -> Option<crate::LastDictation> {
    crate::last_dictation()
}

/// Saves when a dictation stays on the clipboard; takes effect from the next dictation.
#[tauri::command]
pub fn set_clipboard_mode(
    state: State<'_, SharedConfig>,
    mode: crate::config::ClipboardMode,
) -> Result<(), String> {
    let mut cfg = state.write().unwrap();
    cfg.clipboard = mode;
    cfg.save().map_err(|e| format!("{e:#}"))?;
    log::info!("clipboard mode: {mode:?}");
    Ok(())
}

/// Saves when a local clean-up model is loaded ahead of a take; the keeper applies it at once.
#[tauri::command]
pub fn set_warm_mode(state: State<'_, SharedConfig>, mode: crate::config::WarmMode) -> Result<(), String> {
    {
        let mut cfg = state.write().unwrap();
        cfg.warm = mode;
        cfg.save().map_err(|e| format!("{e:#}"))?;
    }
    log::info!("warm mode: {mode:?}");
    crate::warm::nudge();
    Ok(())
}

/// What Settings shows about speech to text on this machine. `supported` is false off macOS.
#[derive(serde::Serialize, Default)]
pub struct LocalSttStatus {
    supported: bool,
    mode: crate::config::LocalStt,
    model_name: String,
    model_mb: u64,
    ready: bool,
    downloading: bool,
}

#[tauri::command]
pub fn local_stt_status(state: State<'_, SharedConfig>) -> LocalSttStatus {
    let mode = state.read().unwrap().local_stt;
    #[cfg(target_os = "macos")]
    {
        use crate::local_stt::MODEL;
        LocalSttStatus {
            supported: true,
            mode,
            model_name: MODEL.name.into(),
            model_mb: MODEL.bytes / 1_000_000,
            ready: MODEL.ready(),
            downloading: MODEL.downloading(),
        }
    }
    #[cfg(not(target_os = "macos"))]
    LocalSttStatus { mode, ..Default::default() }
}

/// Saves how speech to text on this machine shares the work with the profile's, and applies it:
/// the model is fetched if it is now wanted and missing, and freed if it is no longer wanted.
/// Off the main thread: freeing the model waits for a take that is being transcribed.
#[tauri::command(async)]
pub fn set_local_stt(
    app: tauri::AppHandle,
    state: State<'_, SharedConfig>,
    mode: crate::config::LocalStt,
) -> Result<(), String> {
    let cfg = {
        let mut live = state.write().unwrap();
        let mut cfg = live.clone();
        cfg.local_stt = mode;
        // Only a saved mode takes effect, so a failed save leaves takes as they were.
        cfg.save().map_err(|e| format!("{e:#}"))?;
        *live = cfg.clone();
        cfg
    };
    log::info!("speech to text on this machine: {mode:?}");
    #[cfg(target_os = "macos")]
    if mode.wanted() {
        crate::local_stt::ensure_model(&app, &cfg);
    } else {
        crate::local_stt::unload();
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (app, cfg);
    Ok(())
}

/// Downloads and verifies the local speech model now, reporting `local-stt-progress`.
#[tauri::command]
pub async fn local_stt_download(app: tauri::AppHandle) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    return crate::local_stt::download(&app).await.map_err(|e| format!("{e:#}"));
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        Err("speech to text on this machine is macOS only for now".into())
    }
}

/// Off the main thread, like `set_local_stt`: the model is freed first.
#[tauri::command(async)]
pub fn local_stt_delete() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    return crate::local_stt::delete().map_err(|e| format!("{e:#}"));
    #[cfg(not(target_os = "macos"))]
    Err("speech to text on this machine is macOS only for now".into())
}

/// A button on the call prompt: "start", "stop", or anything else to close it.
#[tauri::command]
pub fn call_answer(app: tauri::AppHandle, action: String) {
    #[cfg(target_os = "macos")]
    crate::calls::answer(&app, &action);
    #[cfg(not(target_os = "macos"))]
    let _ = (app, action);
}

/// Saves whether a call starting offers a transcript.
#[tauri::command]
pub fn meeting_set_remind(state: State<'_, SharedConfig>, on: bool) -> Result<(), String> {
    let mut cfg = state.write().unwrap();
    cfg.meeting.remind = on;
    cfg.save().map_err(|e| format!("{e:#}"))?;
    log::info!("call reminder: {on}");
    Ok(())
}

#[derive(serde::Serialize)]
pub struct HotkeyChoices {
    /// Keys that can be part of a hotkey on this platform.
    keys: Vec<crate::hotkey::Choice>,
    /// The hotkey in use.
    current: Vec<String>,
    /// How it reads, e.g. "Fn + Shift".
    label: String,
}

#[tauri::command]
pub fn hotkey_choices(state: State<'_, SharedConfig>) -> HotkeyChoices {
    let configured = state.read().unwrap().hotkey.clone();
    // In the names the picker offers, so a hand-written "Fn" still ticks the Fn box and is kept
    // when another key is added.
    let current = crate::hotkey::picker_names(&configured);
    HotkeyChoices {
        keys: crate::hotkey::CHOICES.to_vec(),
        label: crate::hotkey::label(&configured),
        current,
    }
}

/// Switches the hotkey right away (the key listener reads it on every key event) and saves it.
/// Returns how the new hotkey reads.
#[tauri::command]
pub fn set_hotkey(
    app: tauri::AppHandle,
    state: State<'_, SharedConfig>,
    keys: Vec<String>,
) -> Result<String, String> {
    crate::hotkey::validate(&keys).map_err(|e| format!("{e:#}"))?;
    let parsed = keys
        .iter()
        .map(|k| crate::hotkey::parse_key(k))
        .collect::<anyhow::Result<Vec<_>>>()
        .map_err(|e| format!("{e:#}"))?;
    {
        let mut cfg = state.write().unwrap();
        let mut next = cfg.clone();
        next.hotkey = keys.clone();
        next.save().map_err(|e| format!("{e:#}"))?;
        *cfg = next;
    }
    crate::hotkey::set_combo(parsed);
    // A switch key that clashed with the old hotkey may work with the new one, or the reverse.
    let switch = state.read().unwrap().stfu.key.clone();
    crate::hotkey::set_switch(crate::hotkey::switch_key(&switch, &keys));
    let label = crate::hotkey::label(&keys);
    crate::set_tray_tooltip(&app, &label);
    log::info!("hotkey set to {label}");
    Ok(label)
}

/// Saves STFU mode: on for every take or not, and the key that switches one take. The switch key
/// applies straight away. Empty `key` means no switch key.
#[tauri::command]
pub fn set_stfu(app: tauri::AppHandle, state: State<'_, SharedConfig>, on: bool, key: String) -> Result<(), String> {
    let key = if key.is_empty() { key } else { crate::hotkey::canonical(&key) };
    // Only a newly chosen key is checked. A stored key that clashes with a later hotkey does
    // nothing (the listener ignores it), and must not stop STFU mode being switched on or off.
    let (hotkey, stored) = {
        let cfg = state.read().unwrap();
        (cfg.hotkey.clone(), cfg.stfu.key.clone())
    };
    if key != stored {
        crate::hotkey::validate_switch(&key, &hotkey).map_err(|e| format!("{e:#}"))?;
    }
    crate::set_stfu(&app, crate::config::StfuConfig { on, key }, false).map_err(|e| format!("{e:#}"))
}

/// What the pill saw during one recording, sent when the recording ends. A pill that drew no
/// frames, got no levels, or got them late while the microphone was live shows up here instead
/// of only on screen.
#[derive(Debug, serde::Deserialize)]
pub struct PillReport {
    ms: f64,
    /// Redraws with new bar heights (about 60 a second while the voice moves).
    frames: u32,
    /// Levels received.
    levels: u32,
    /// Highest level received (0..1).
    peak: f32,
    /// How long levels took from the microphone to the page, in ms: median and slowest 5%.
    #[serde(default)]
    lag: [f64; 2],
    /// Height in px of the tallest bar measured during the take (2 = flat line).
    #[serde(default)]
    tallest: f32,
    visibility: String,
    /// What the pill drew and when, sent only while a development build runs a test take.
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    #[serde(default)]
    trace: Option<serde_json::Value>,
}

#[tauri::command]
pub fn pill_report(report: PillReport) {
    let fps = if report.ms > 0.0 { report.frames as f64 * 1000.0 / report.ms } else { 0.0 };
    log::info!(
        "pill: {:.0} ms recording, {} redraws ({fps:.0}/s), {} levels arriving {:.0} ms after the microphone (slowest 5% {:.0} ms), highest {:.2}, tallest bar {:.0}px, page {}",
        report.ms,
        report.frames,
        report.levels,
        report.lag[0],
        report.lag[1],
        report.peak,
        report.tallest,
        report.visibility
    );
    #[cfg(debug_assertions)]
    if let (Some(trace), Some(path)) = (&report.trace, std::env::var_os("STFU_TEST_TRACE")) {
        match std::fs::write(&path, trace.to_string()) {
            Ok(()) => log::info!("pill trace written to {}", std::path::Path::new(&path).display()),
            Err(e) => log::warn!("could not write the pill trace: {e}"),
        }
    }
}

#[derive(serde::Serialize)]
pub struct MeetingApp {
    id: String,
    label: String,
    enabled: bool,
}

/// Everything the Meetings tab shows. `supported` is false off macOS 13+, and the rest is then
/// left at its defaults.
#[derive(serde::Serialize, Default)]
pub struct MeetingStatus {
    supported: bool,
    running: bool,
    model_name: String,
    model_mb: u64,
    model_ready: bool,
    downloading: bool,
    screen_recording: bool,
    folder: String,
    apps: Vec<MeetingApp>,
    remind: bool,
}

#[tauri::command]
pub fn meeting_status(state: State<'_, SharedConfig>) -> MeetingStatus {
    #[cfg(target_os = "macos")]
    {
        use crate::meeting;
        let cfg = state.read().unwrap();
        let mut apps: Vec<MeetingApp> = crate::config::MEETING_APPS
            .iter()
            .map(|(id, label)| MeetingApp {
                id: id.to_string(),
                label: label.to_string(),
                enabled: cfg.meeting.apps.iter().any(|a| a == id),
            })
            .collect();
        // Ids added by hand in config.json are shown too, so saving never drops them.
        for id in &cfg.meeting.apps {
            if !apps.iter().any(|a| &a.id == id) {
                apps.push(MeetingApp { id: id.clone(), label: id.clone(), enabled: true });
            }
        }
        MeetingStatus {
            supported: crate::syscap::supported(),
            running: meeting::running(),
            model_name: meeting::MODEL.name.into(),
            model_mb: meeting::MODEL.bytes / 1_000_000,
            model_ready: meeting::model_ready(),
            downloading: meeting::downloading(),
            screen_recording: crate::permissions::screen_recording_granted(),
            folder: meeting::dir().map(|p| p.display().to_string()).unwrap_or_default(),
            apps,
            remind: cfg.meeting.remind,
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = state;
        MeetingStatus::default()
    }
}

#[cfg(target_os = "macos")]
#[derive(serde::Serialize, Clone)]
struct DownloadProgress {
    done: u64,
    total: u64,
}

/// Downloads and verifies the speech model, reporting progress to Settings as
/// `meeting-model-progress` about four times a second.
#[tauri::command]
pub async fn meeting_download_model(app: tauri::AppHandle) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let mut last = std::time::Instant::now();
        crate::meeting::download_model(move |done, total| {
            if last.elapsed().as_millis() >= 250 || done == total {
                last = std::time::Instant::now();
                let _ = app.emit_to(crate::SETTINGS, "meeting-model-progress", DownloadProgress { done, total });
            }
        })
        .await
        .map_err(|e| format!("{e:#}"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        Err("meeting transcripts are macOS only for now".into())
    }
}

#[tauri::command]
pub fn meeting_delete_model() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    return crate::meeting::delete_model().map_err(|e| format!("{e:#}"));
    #[cfg(not(target_os = "macos"))]
    Err("meeting transcripts are macOS only for now".into())
}

#[tauri::command]
pub fn meeting_open_folder() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    return open_folder(&crate::meeting::dir().map_err(|e| format!("{e:#}"))?);
    #[cfg(not(target_os = "macos"))]
    Err("meeting transcripts are macOS only for now".into())
}

/// Saves which apps a meeting transcript hears. Takes effect from the next meeting.
#[tauri::command]
pub fn meeting_set_apps(state: State<'_, SharedConfig>, apps: Vec<String>) -> Result<(), String> {
    let mut cfg = state.write().unwrap();
    cfg.meeting.apps = apps;
    cfg.save().map_err(|e| format!("{e:#}"))?;
    log::info!("meeting apps: {:?}", cfg.meeting.apps);
    Ok(())
}

/// Saves the personal dictionary and returns it tidied up (trimmed, duplicates dropped), so the
/// Dictionary tab shows exactly what is in use. Applies from the next take on.
#[tauri::command]
pub fn set_dictionary(state: State<'_, SharedConfig>, entries: Vec<Entry>) -> Result<Vec<Entry>, String> {
    let entries = dictionary::normalize(entries);
    let mut cfg = state.write().unwrap();
    cfg.dictionary = entries.clone();
    cfg.save().map_err(|e| format!("{e:#}"))?;
    log::info!("dictionary saved: {} word(s)", entries.len());
    Ok(entries)
}

#[derive(serde::Serialize)]
pub struct DictionaryPreview {
    text: String,
    fixes: Vec<dictionary::Fix>,
}

/// What the dictionary (as currently typed, saved or not) makes of a sample sentence.
#[tauri::command]
pub fn dictionary_preview(entries: Vec<Entry>, text: String) -> DictionaryPreview {
    let (text, fixes) = dictionary::resolve(&text, &dictionary::normalize(entries));
    DictionaryPreview { text, fixes }
}

/// Spellings in the dictation history that sound like `word`, to add as "sounds like" with one
/// click. Reads raw transcripts only, which the dictionary never changes.
#[tauri::command]
pub async fn dictionary_suggest(word: String, known: Vec<String>) -> Result<Vec<dictionary::Suggestion>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let root = history::dir()?;
        let mut texts = Vec::new();
        for day in history::days(&root)? {
            for rec in history::read_day(&root, &day.day).unwrap_or_default() {
                if let Some(t) = rec["stt"]["text"].as_str() {
                    texts.push(t.to_string());
                }
            }
        }
        Ok::<_, anyhow::Error>(dictionary::suggest(&word, texts.iter().map(String::as_str), &known))
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("{e:#}"))
}
