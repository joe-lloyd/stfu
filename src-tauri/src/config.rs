use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// A named pair of providers you can switch between: cloud models for everyday use, a fully local
/// set for anything that must not leave the machine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    pub stt: SttConfig,
    pub llm: LlmConfig,
}

impl Profile {
    /// Everything stays on this machine: whisper.cpp for speech, Ollama for clean-up.
    pub fn local() -> Self {
        Self {
            name: "Local (offline)".into(),
            stt: SttConfig {
                base_url: "http://localhost:8080".into(),
                api: Some("whispercpp".into()),
                model: String::new(),
                api_key: "local".into(),
                language: default_language(),
            },
            llm: LlmConfig {
                enabled: true,
                base_url: "http://localhost:11434/v1".into(),
                model: "llama3.2:3b".into(),
                api_key: "ollama".into(),
                timeout_secs: 20,
                wire: None,
            },
        }
    }

    /// The free cloud default: Groq for both roles, one key.
    pub fn cloud() -> Self {
        Self {
            name: "Cloud (free)".into(),
            stt: SttConfig {
                base_url: "https://api.groq.com/openai/v1".into(),
                api: None,
                model: "whisper-large-v3-turbo".into(),
                api_key: String::new(),
                language: default_language(),
            },
            llm: LlmConfig {
                enabled: true,
                base_url: "https://api.groq.com/openai/v1".into(),
                model: "qwen/qwen3.8-27b".into(),
                api_key: String::new(),
                timeout_secs: default_timeout(),
                wire: None,
            },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Keys that must all be held to record. Settings offers the names in `hotkey::CHOICES`;
    /// macOS also accepts Fn, Command and Option variants, others rdev's `Key` names.
    pub hotkey: Vec<String>,
    /// Which hotkey default this config has been brought up to (see `migrate`). Missing in
    /// configs written before the field existed, which reads as 0.
    #[serde(default)]
    pub hotkey_rev: u32,
    /// Name of the profile currently in use.
    #[serde(default)]
    pub active_profile: String,
    #[serde(default)]
    pub profiles: Vec<Profile>,

    // Pre-profiles config had stt/llm at the top level. Kept so an existing install keeps working;
    // `migrate` folds them into a profile and they stop being written.
    #[serde(default, skip_serializing)]
    stt: Option<SttConfig>,
    #[serde(default, skip_serializing)]
    llm: Option<LlmConfig>,
    /// Start with the OS session so dictation is always available. Toggle from the tray menu.
    #[serde(default = "default_true")]
    pub launch_at_login: bool,
    /// Check GitHub for a newer release in the background and install it.
    #[serde(default = "default_true")]
    pub auto_update: bool,
    /// Local dictation history (see history.rs). Never leaves the machine.
    #[serde(default)]
    pub history: HistoryConfig,
    /// Whether a dictation stays on the clipboard after it is pasted.
    #[serde(default)]
    pub clipboard: ClipboardMode,
    /// Pasted, or typed key by key for a remote desktop (see typing.rs).
    #[serde(default)]
    pub insert: InsertMode,
    /// Meeting transcripts (see meeting.rs).
    #[serde(default)]
    pub meeting: MeetingConfig,
    /// Words to spell a particular way, and how the transcriber mishears them (see
    /// dictionary.rs). Shared by every profile.
    #[serde(default)]
    pub dictionary: Vec<crate::dictionary::Entry>,
    /// STFU mode: condense a ramble to its points instead of keeping every word.
    #[serde(default)]
    pub stfu: StfuConfig,
    /// When a clean-up model on this machine is loaded ahead of a take (see warm.rs).
    #[serde(default)]
    pub warm: WarmMode,
    /// Speech to text inside stfu, on this machine (see local_stt.rs), and how it shares the work
    /// with the profile's speech-to-text.
    #[serde(default)]
    pub local_stt: LocalStt,
}

/// Cloud speech-to-text has rate limits (Groq's free tier stops after 100 takes a day) and needs a
/// network; the model inside stfu has neither. The profile's speech-to-text stays configured
/// either way, as the other half of the pair.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalStt {
    /// Every take is transcribed on this machine. The profile's speech-to-text is used only while
    /// the model is still downloading, for a language it does not know, or if it fails.
    #[default]
    First,
    /// The profile's speech-to-text first, and this machine whenever that fails: a rate limit, no
    /// network, a server that is down.
    Backup,
    /// Only the profile's speech-to-text.
    Off,
}

impl LocalStt {
    /// Whether the model inside stfu is wanted at all.
    pub fn wanted(self) -> bool {
        self != LocalStt::Off
    }
}

/// Ollama unloads a model after five idle minutes, and loading it again made the next take wait
/// 6 to 18 seconds. This decides when stfu loads it ahead of time. Cloud models are never warmed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WarmMode {
    /// A take loads the model itself when the server has unloaded it.
    Off,
    /// When the hotkey goes down, so the model loads while you speak.
    #[default]
    Press,
    /// All the time, so the server never unloads it.
    Always,
}

/// STFU mode condenses what was said to its points (see llm.rs). It can be on for every take, or
/// switched for one take by pressing `key` while the hotkey is held.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StfuConfig {
    /// Every take is condensed. The switch key then gives one take plain clean-up instead.
    #[serde(default)]
    pub on: bool,
    /// Pressing this key while the hotkey is held switches that one take to the other style.
    /// A name from `hotkey::CHOICES`; empty means no switch key.
    #[serde(default = "default_stfu_key")]
    pub key: String,
}

impl Default for StfuConfig {
    fn default() -> Self {
        Self { on: false, key: default_stfu_key() }
    }
}

/// Option on a Mac and Alt elsewhere: a modifier, so it never types anything or cancels the
/// take, and not part of either platform's default hotkey.
fn default_stfu_key() -> String {
    if cfg!(target_os = "macos") { "Option" } else { "Alt" }.to_string()
}

/// Apps whose sound a meeting transcript hears, by bundle id: call apps and browsers. Anything
/// else, music players included, is never captured.
pub const MEETING_APPS: &[(&str, &str)] = &[
    ("us.zoom.xos", "Zoom"),
    ("com.microsoft.teams2", "Microsoft Teams"),
    ("com.microsoft.teams", "Microsoft Teams (classic)"),
    ("com.tinyspeck.slackmacgap", "Slack"),
    ("com.apple.FaceTime", "FaceTime"),
    ("Cisco-Systems.Spark", "Webex"),
    ("com.cisco.webexmeetingsapp", "Webex Meetings"),
    ("com.hnc.Discord", "Discord"),
    ("com.google.Chrome", "Google Chrome"),
    ("com.apple.Safari", "Safari"),
    ("company.thebrowser.Browser", "Arc"),
    ("com.microsoft.edgemac", "Microsoft Edge"),
    ("org.mozilla.firefox", "Firefox"),
    ("com.brave.Browser", "Brave"),
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeetingConfig {
    /// Bundle ids of the apps to hear (see `MEETING_APPS`).
    #[serde(default = "default_meeting_apps")]
    pub apps: Vec<String>,
    /// Offer a transcript when one of those apps starts a call, and point out its end (calls.rs).
    #[serde(default = "default_true")]
    pub remind: bool,
}

impl Default for MeetingConfig {
    fn default() -> Self {
        Self { apps: default_meeting_apps(), remind: true }
    }
}

fn default_meeting_apps() -> Vec<String> {
    MEETING_APPS.iter().map(|(id, _)| id.to_string()).collect()
}

/// Pasting goes through the clipboard and then puts back what was there before. This decides
/// when the dictation is left there instead.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardMode {
    /// Only when no text field had focus, so the text is not lost. Where that cannot be told
    /// (Chrome and Electron apps) the old clipboard comes back, as before.
    #[default]
    WhenNoTextField,
    Always,
    /// Always put the previous clipboard back.
    Never,
}

impl ClipboardMode {
    pub fn keeps(self, focus: crate::focus::Focus) -> bool {
        match self {
            ClipboardMode::Always => true,
            ClipboardMode::Never => false,
            ClipboardMode::WhenNoTextField => focus == crate::focus::Focus::NoTextField,
        }
    }
}

/// How a dictation goes into the app in front.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InsertMode {
    /// Through the clipboard and the paste shortcut: instant, and any character.
    #[default]
    Paste,
    /// Key by key on a US layout: remote desktop mode. Chrome Remote Desktop and others pass key
    /// presses to the far computer but not the clipboard.
    Type,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryConfig {
    /// Write every dictation, with each stage's input and output, to a daily file.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Keep each take's audio next to it (about 32 KB per second of speech).
    #[serde(default = "default_true")]
    pub save_audio: bool,
    /// Days to keep recordings; older ones go and their transcripts stay. 0 = keep forever.
    /// Read from `keep_days`, its name when it removed whole days, so a chosen value carries over.
    #[serde(default = "default_audio_days", alias = "keep_days")]
    pub audio_days: u32,
    /// Days to keep transcripts and results; older days go entirely. 0 (the default) = forever.
    #[serde(default)]
    pub text_days: u32,
    /// Size cap for the recordings in MB; over it, the oldest go first. Transcripts are not
    /// counted. 0 = no cap.
    #[serde(default = "default_max_mb")]
    pub max_mb: u64,
    /// Ask in Settings before deleting anything, instead of cleaning up automatically.
    #[serde(default = "default_true")]
    pub confirm_cleanup: bool,
}

fn default_audio_days() -> u32 {
    30
}

/// About four and a half hours of speech.
fn default_max_mb() -> u64 {
    500
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            save_audio: true,
            audio_days: default_audio_days(),
            text_days: 0,
            max_mb: default_max_mb(),
            confirm_cleanup: true,
        }
    }
}

impl HistoryConfig {
    pub fn limits(&self) -> crate::history::Limits {
        crate::history::Limits {
            audio_days: self.audio_days,
            text_days: self.text_days,
            max_bytes: self.max_mb.saturating_mul(1024 * 1024),
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SttConfig {
    /// Base URL of the transcription server.
    pub base_url: String,
    /// Which shape the server speaks: "openai" (`/audio/transcriptions`, used by OpenAI, Groq,
    /// Speaches, LocalAI) or "whispercpp" (`/inference`, used by whisper.cpp's own server).
    /// Empty or missing means OpenAI.
    #[serde(default)]
    pub api: Option<String>,
    pub model: String,
    /// Leave empty to read from the STFU_STT_API_KEY environment variable.
    #[serde(default)]
    pub api_key: String,
    /// ISO-639-1 code (e.g. "en"); empty = let the model detect. Defaults to English.
    #[serde(default = "default_language")]
    pub language: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmConfig {
    /// Set to false to paste the raw transcript without any cleanup.
    pub enabled: bool,
    /// OpenAI-compatible base URL exposing `/chat/completions`.
    pub base_url: String,
    pub model: String,
    /// Leave empty to read from the STFU_LLM_API_KEY environment variable.
    #[serde(default)]
    pub api_key: String,
    /// Seconds to wait for cleanup before falling back to the raw transcript.
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    /// Force a wire format: "chat", "responses", "messages" or "gemini". Empty = auto (Zen models
    /// are routed by id; everything else is chat completions).
    #[serde(default)]
    pub wire: Option<String>,
}

fn default_timeout() -> u64 {
    8
}

/// English rather than auto-detect: auto-detect misreads short or accented utterances often
/// enough to be annoying, and most people dictate in one language most of the time.
fn default_language() -> String {
    "en".to_string()
}

/// Bumped whenever the default hotkey changes, so existing installs move to the new default once.
const HOTKEY_REV: u32 = 2;

/// Fn + Shift on macOS: Fn alone is also the system's own dictation and emoji key, and was too
/// easy to set off by accident.
fn default_hotkey(macos: bool) -> Vec<String> {
    let keys: &[&str] = if macos { &["Function", "Shift"] } else { &["ControlLeft", "MetaLeft"] };
    keys.iter().map(|k| k.to_string()).collect()
}

impl Default for Config {
    fn default() -> Self {
        let cloud = Profile::cloud();
        Self {
            hotkey: default_hotkey(cfg!(target_os = "macos")),
            hotkey_rev: HOTKEY_REV,
            active_profile: cloud.name.clone(),
            profiles: vec![cloud, Profile::local()],
            stt: None,
            llm: None,
            launch_at_login: true,
            auto_update: true,
            history: HistoryConfig::default(),
            clipboard: ClipboardMode::default(),
            insert: InsertMode::default(),
            meeting: MeetingConfig::default(),
            dictionary: Vec::new(),
            stfu: StfuConfig::default(),
            warm: WarmMode::default(),
            local_stt: LocalStt::default(),
        }
    }
}

impl Config {
    /// The profile in use, falling back to the first one so the app never has nothing to talk to.
    pub fn active(&self) -> &Profile {
        self.profiles
            .iter()
            .find(|p| p.name == self.active_profile)
            .or_else(|| self.profiles.first())
            .expect("config always has at least one profile")
    }

    pub fn active_mut(&mut self) -> &mut Profile {
        let name = self.active_profile.clone();
        let idx = self
            .profiles
            .iter()
            .position(|p| p.name == name)
            .unwrap_or(0);
        &mut self.profiles[idx]
    }

    pub fn stt(&self) -> &SttConfig {
        &self.active().stt
    }

    pub fn llm(&self) -> &LlmConfig {
        &self.active().llm
    }

    /// Folds a pre-profiles config into a profile, and guarantees there is always a local option
    /// to switch to. Safe to call on an already-migrated config.
    fn migrate(&mut self) {
        self.upgrade_hotkey(cfg!(target_os = "macos"));
        if self.profiles.is_empty() {
            let mut cloud = Profile::cloud();
            if let (Some(stt), Some(llm)) = (self.stt.take(), self.llm.take()) {
                log::info!("migrating pre-profiles config into a profile");
                cloud.stt = stt;
                cloud.llm = llm;
            }
            self.profiles.push(cloud);
        }
        if !self.profiles.iter().any(|p| p.name == Profile::local().name) {
            self.profiles.push(Profile::local());
        }
        if !self.profiles.iter().any(|p| p.name == self.active_profile) {
            self.active_profile = self.profiles[0].name.clone();
        }
    }

    /// Moves a hotkey that is still the old default to the current one, once. Fn alone was the
    /// macOS default before there was any way to choose, so it was never picked on purpose; a
    /// hotkey chosen in Settings afterwards (Fn alone included) is left alone.
    fn upgrade_hotkey(&mut self, macos: bool) {
        if self.hotkey_rev >= HOTKEY_REV {
            return;
        }
        if macos && self.hotkey == ["Function"] {
            log::info!("hotkey: moving the old Fn default to Fn + Shift");
            self.hotkey = default_hotkey(true);
        }
        self.hotkey_rev = HOTKEY_REV;
    }

    pub fn path() -> Result<PathBuf> {
        let dir = dirs::config_dir()
            .context("no config directory on this platform")?
            .join("stfu");
        Ok(dir.join("config.json"))
    }

    /// Loads the config, writing a default file on first run so the user has something to edit.
    pub fn load() -> Result<Self> {
        let path = Self::path()?;
        if !path.exists() {
            let cfg = Self::default();
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(&path, serde_json::to_string_pretty(&cfg)?)?;
            log::info!("wrote default config to {}", path.display());
            return Ok(cfg);
        }
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let mut cfg: Self =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        let before = serde_json::to_string(&cfg).unwrap_or_default();
        cfg.migrate();
        if serde_json::to_string(&cfg).unwrap_or_default() != before {
            let _ = cfg.save();
        }
        Ok(cfg)
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::path()?;
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(&path, serde_json::to_string_pretty(self)?)
            .with_context(|| format!("writing {}", path.display()))?;
        Ok(())
    }

    /// True when a dictation could not succeed with the current keys. Speech to text needs no
    /// key while it runs on this machine first, even before its model has downloaded: the model
    /// is fetched by itself, and the clean-up key is the one worth asking for.
    pub fn needs_setup(&self) -> bool {
        let here = self.local_stt == LocalStt::First && crate::local_stt::cpu_supported();
        let stt = self.stt_key().is_some() || here;
        !stt || (self.llm().enabled && self.llm_key().is_none())
    }

    /// The speech-to-text key, or a placeholder for a local server that does not need one.
    pub fn stt_key(&self) -> Option<String> {
        first_non_empty(&self.stt().api_key, &["STFU_STT_API_KEY", "GROQ_API_KEY", "OPENAI_API_KEY"])
            .or_else(|| is_local_url(&self.stt().base_url).then(|| "local".to_string()))
    }

    pub fn llm_key(&self) -> Option<String> {
        first_non_empty(&self.llm().api_key, &["STFU_LLM_API_KEY", "OPENCODE_API_KEY"])
            .or_else(|| is_local_url(&self.llm().base_url).then(|| "local".to_string()))
    }
}

/// True for a server running on this machine. Those need no API key, so the app must not nag for
/// one or refuse to dictate when a fully local profile is selected.
pub fn is_local_url(url: &str) -> bool {
    let u = url.to_ascii_lowercase();
    ["localhost", "127.0.0.1", "0.0.0.0", "[::1]", "::1"]
        .iter()
        .any(|h| u.contains(h))
}

fn first_non_empty(explicit: &str, env_names: &[&str]) -> Option<String> {
    if !explicit.trim().is_empty() {
        return Some(explicit.trim().to_string());
    }
    env_names
        .iter()
        .filter_map(|n| std::env::var(n).ok())
        .find(|v| !v.trim().is_empty())
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_urls_need_no_api_key() {
        assert!(is_local_url("http://localhost:8080"));
        assert!(is_local_url("http://127.0.0.1:11434/v1"));
        assert!(is_local_url("http://[::1]:8080"));
        assert!(!is_local_url("https://api.groq.com/openai/v1"));
    }

    #[test]
    fn a_pre_profiles_config_keeps_its_providers() {
        let old = r#"{
            "hotkey": ["Function"],
            "stt": {"base_url": "https://api.groq.com/openai/v1", "model": "whisper-large-v3-turbo", "api_key": "secret", "language": "nl"},
            "llm": {"enabled": true, "base_url": "https://api.groq.com/openai/v1", "model": "qwen/qwen3.8-27b", "api_key": "secret", "timeout_secs": 8}
        }"#;
        let mut cfg: Config = serde_json::from_str(old).expect("old config parses");
        cfg.migrate();

        assert_eq!(cfg.profiles.len(), 2, "the local profile is added alongside");
        assert_eq!(cfg.active_profile, "Cloud (free)");
        assert_eq!(cfg.stt().api_key, "secret", "the key survives migration");
        assert_eq!(cfg.stt().language, "nl", "so does the language");
        assert_eq!(cfg.llm().model, "qwen/qwen3.8-27b");
        assert!(cfg.profiles.iter().any(|p| p.name == "Local (offline)"));
    }

    #[test]
    fn the_old_fn_default_becomes_fn_shift_once() {
        let mut cfg: Config = serde_json::from_str(r#"{"hotkey": ["Function"]}"#).unwrap();
        assert_eq!(cfg.hotkey_rev, 0);
        cfg.upgrade_hotkey(true);
        assert_eq!(cfg.hotkey, ["Function", "Shift"]);
        assert_eq!(cfg.hotkey_rev, HOTKEY_REV);

        // Fn alone chosen again afterwards stays Fn alone.
        cfg.hotkey = vec!["Function".into()];
        cfg.upgrade_hotkey(true);
        assert_eq!(cfg.hotkey, ["Function"]);
    }

    #[test]
    fn a_chosen_or_non_mac_hotkey_is_kept() {
        let mut cfg: Config = serde_json::from_str(r#"{"hotkey": ["Control", "Option"]}"#).unwrap();
        cfg.upgrade_hotkey(true);
        assert_eq!(cfg.hotkey, ["Control", "Option"]);

        let mut cfg: Config = serde_json::from_str(r#"{"hotkey": ["Function"]}"#).unwrap();
        cfg.upgrade_hotkey(false);
        assert_eq!(cfg.hotkey, ["Function"], "only the macOS default moved");
        assert_eq!(cfg.hotkey_rev, HOTKEY_REV);
    }

    #[test]
    fn migrating_twice_changes_nothing() {
        let mut cfg = Config::default();
        let before = serde_json::to_string(&cfg).unwrap();
        cfg.migrate();
        assert_eq!(serde_json::to_string(&cfg).unwrap(), before);
    }

    #[test]
    fn a_local_profile_is_usable_without_any_key() {
        let cfg = Config { active_profile: "Local (offline)".into(), ..Default::default() };
        assert!(cfg.stt_key().is_some());
        assert!(cfg.llm_key().is_some());
        assert!(!cfg.needs_setup(), "a local profile must not nag for keys");
    }

    #[test]
    fn an_existing_config_transcribes_on_this_machine_first() {
        let cfg: Config = serde_json::from_str(r#"{"hotkey": ["Function"]}"#).unwrap();
        assert_eq!(cfg.local_stt, LocalStt::First);
        assert!(cfg.local_stt.wanted());
        assert!(!LocalStt::Off.wanted());
    }

    #[test]
    fn speech_to_text_on_this_machine_needs_no_key() {
        let mut cfg = Config::default();
        cfg.active_mut().llm.enabled = false;
        assert!(cfg.stt().api_key.is_empty());
        if ["STFU_STT_API_KEY", "GROQ_API_KEY", "OPENAI_API_KEY"].iter().any(|k| std::env::var(k).is_ok()) {
            return; // a key in the environment satisfies the check on its own
        }
        assert!(!cfg.needs_setup());
        cfg.local_stt = LocalStt::Backup;
        assert!(cfg.needs_setup(), "a backup only runs once the server has failed, so the server needs its key");
    }

    #[test]
    fn an_old_age_limit_now_applies_to_recordings_only() {
        let h: HistoryConfig = serde_json::from_str(r#"{"keep_days": 7, "max_mb": 300}"#).unwrap();
        assert_eq!((h.audio_days, h.text_days, h.max_mb), (7, 0, 300), "transcripts are kept");
        let h: HistoryConfig = serde_json::from_str("{}").unwrap();
        assert_eq!((h.audio_days, h.text_days, h.max_mb), (30, 0, 500));
        let huge = HistoryConfig { max_mb: (1 << 44) + 1, ..h };
        assert_eq!(huge.limits().max_bytes, u64::MAX, "not wrapped round to a 1 MB limit");
    }
}
