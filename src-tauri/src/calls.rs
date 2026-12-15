//! Offers a meeting transcript when a call starts, and points out when the call has ended while
//! one is still running. A call is one of the call apps in Settings › Meetings holding the
//! microphone. Nothing is ever recorded without a click: this only asks.

/// What the microphone check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mic {
    /// This call app, by bundle id, is using a microphone.
    InCall(String),
    Free,
    /// Cannot tell: before macOS 14 only "something is using it" can be read, and while stfu
    /// itself has the microphone that says nothing about the call app.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Prompt {
    /// Offer a transcript of the call in this app.
    Start(String),
    /// The call is over and a transcript is still running.
    End,
}

/// A call counts as started after this many checks in a row, so a quick microphone test in a
/// call app does not ask.
const START_CHECKS: u8 = 2;
/// And as over after this many: switching headsets lets go of the microphone for a moment.
const END_CHECKS: u8 = 8;
pub const CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(2);

/// Follows one call at a time from microphone checks. Each call is offered once.
#[derive(Debug, Default)]
pub struct Watch {
    call: Option<String>,
    seen: u8,
    gone: u8,
}

impl Watch {
    pub fn in_call(&self) -> bool {
        self.call.is_some()
    }

    pub fn step(&mut self, mic: &Mic, transcribing: bool) -> Option<Prompt> {
        match (mic, self.call.is_some()) {
            (Mic::Unknown, _) => None,
            (Mic::InCall(_), true) => {
                self.gone = 0;
                None
            }
            (Mic::InCall(app), false) => {
                self.seen += 1;
                if self.seen < START_CHECKS {
                    return None;
                }
                self.seen = 0;
                self.call = Some(app.clone());
                (!transcribing).then(|| Prompt::Start(app.clone()))
            }
            (Mic::Free, false) => {
                self.seen = 0;
                None
            }
            (Mic::Free, true) => {
                self.gone += 1;
                if self.gone < END_CHECKS {
                    return None;
                }
                self.gone = 0;
                self.call = None;
                transcribing.then_some(Prompt::End)
            }
        }
    }
}

/// The name people know an app by, from the Meetings list; the bundle id when it is not listed.
pub fn app_name(bundle_id: &str) -> String {
    crate::config::MEETING_APPS
        .iter()
        .find(|(id, _)| *id == bundle_id)
        .map_or_else(|| bundle_id.to_string(), |(_, name)| name.to_string())
}

#[cfg(target_os = "macos")]
pub use mac::{answer, spawn};

#[cfg(target_os = "macos")]
mod mac {
    use super::{app_name, Mic, Prompt, Watch, CHECK_EVERY};
    use crate::SharedConfig;
    use objc2::rc::Retained;
    use objc2_core_audio::{
        kAudioDevicePropertyDeviceIsRunningSomewhere, kAudioHardwarePropertyDefaultInputDevice,
        kAudioHardwarePropertyProcessObjectList, kAudioObjectPropertyElementMain,
        kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject, kAudioProcessPropertyBundleID,
        kAudioProcessPropertyIsRunningInput, AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize,
        AudioObjectHasProperty, AudioObjectID, AudioObjectPropertyAddress,
    };
    use objc2_foundation::NSString;
    use std::ffi::c_void;
    use std::ptr::{null, NonNull};
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::time::{Duration, Instant};
    use tauri::{AppHandle, Emitter, LogicalPosition, Manager};

    const WINDOW: &str = "call";
    const WIDTH: f64 = 300.0;
    const HEIGHT: f64 = 96.0;
    /// An unanswered offer goes away by itself; a call already under way is not worth asking about.
    const OFFER_FOR: Duration = Duration::from_secs(45);

    const NONE: u8 = 0;
    const OFFERED: u8 = 1;
    const ENDED: u8 = 2;
    static SHOWING: AtomicU8 = AtomicU8::new(NONE);

    const SYSTEM: AudioObjectID = kAudioObjectSystemObject as AudioObjectID;

    fn address(selector: u32) -> AudioObjectPropertyAddress {
        AudioObjectPropertyAddress {
            mSelector: selector,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        }
    }

    fn read<T: Copy>(object: AudioObjectID, selector: u32, mut value: T) -> Option<T> {
        let addr = address(selector);
        let mut size = std::mem::size_of::<T>() as u32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                object,
                NonNull::from(&addr),
                0,
                null(),
                NonNull::from(&mut size),
                NonNull::from(&mut value).cast::<c_void>(),
            )
        };
        (status == 0).then_some(value)
    }

    /// Every process Core Audio knows about, from macOS 14 on; `None` before that.
    fn processes() -> Option<Vec<AudioObjectID>> {
        let addr = address(kAudioHardwarePropertyProcessObjectList);
        if !unsafe { AudioObjectHasProperty(SYSTEM, NonNull::from(&addr)) } {
            return None;
        }
        let mut size = 0u32;
        let status =
            unsafe { AudioObjectGetPropertyDataSize(SYSTEM, NonNull::from(&addr), 0, null(), NonNull::from(&mut size)) };
        if status != 0 {
            return None;
        }
        let mut ids: Vec<AudioObjectID> = vec![0; size as usize / std::mem::size_of::<AudioObjectID>()];
        if ids.is_empty() {
            return Some(ids);
        }
        let status = unsafe {
            AudioObjectGetPropertyData(
                SYSTEM,
                NonNull::from(&addr),
                0,
                null(),
                NonNull::from(&mut size),
                NonNull::from(&mut ids[0]).cast::<c_void>(),
            )
        };
        if status != 0 {
            return None;
        }
        ids.truncate(size as usize / std::mem::size_of::<AudioObjectID>());
        Some(ids)
    }

    fn bundle_id(process: AudioObjectID) -> Option<String> {
        let raw = read::<*mut NSString>(process, kAudioProcessPropertyBundleID, std::ptr::null_mut())?;
        // Core Audio hands over a retained CFString, which is an NSString.
        let id = unsafe { Retained::from_raw(raw) }?;
        Some(id.to_string())
    }

    /// Safari's microphone runs in WebKit's own processes, which no list of bundle ids covers.
    fn owner(bundle_id: &str) -> &str {
        if bundle_id.starts_with("com.apple.WebKit") {
            "com.apple.Safari"
        } else {
            bundle_id
        }
    }

    fn call_app(bundle_id: &str, apps: &[String]) -> Option<String> {
        let owner = owner(bundle_id);
        apps.iter()
            .find(|a| crate::syscap::allowed(owner, std::slice::from_ref(a)))
            .cloned()
    }

    fn device_in_use() -> bool {
        read::<AudioObjectID>(SYSTEM, kAudioHardwarePropertyDefaultInputDevice, 0)
            .filter(|&device| device != 0)
            .and_then(|device| read::<u32>(device, kAudioDevicePropertyDeviceIsRunningSomewhere, 0))
            .is_some_and(|running| running != 0)
    }

    /// Before macOS 14: the microphone is in use and stfu is not the one using it, so the call
    /// app is taken to be the one in front. With any other app in front there is no telling, so
    /// switching away from a call neither ends it nor offers it again on the way back.
    fn guess(apps: &[String]) -> Mic {
        if crate::audio::capturing() || crate::meeting::running() {
            return Mic::Unknown;
        }
        if !device_in_use() {
            return Mic::Free;
        }
        crate::history::frontmost_app()
            .and_then(|a| a.bundle_id)
            .and_then(|id| call_app(&id, apps))
            .map_or(Mic::Unknown, Mic::InCall)
    }

    fn check(apps: &[String]) -> Mic {
        let Some(processes) = processes() else {
            return guess(apps);
        };
        processes
            .into_iter()
            .filter(|&p| read::<u32>(p, kAudioProcessPropertyIsRunningInput, 0).is_some_and(|on| on != 0))
            .filter_map(bundle_id)
            .find_map(|id| call_app(&id, apps))
            .map_or(Mic::Free, Mic::InCall)
    }

    /// Made here rather than in tauri.conf.json, so Windows and Linux do not carry a webview that
    /// never shows. Never focused: the call app keeps the keyboard, and a button works on the
    /// first click.
    fn create_window(app: &AppHandle) -> tauri::Result<()> {
        tauri::WebviewWindowBuilder::new(app, WINDOW, tauri::WebviewUrl::App("call.html".into()))
            .title("stfu call")
            .inner_size(WIDTH, HEIGHT)
            .visible(false)
            .decorations(false)
            .transparent(true)
            .shadow(false)
            .always_on_top(true)
            .resizable(false)
            .focused(false)
            .focusable(false)
            .skip_taskbar(true)
            .visible_on_all_workspaces(true)
            .accept_first_mouse(true)
            .build()
            .map(drop)
    }

    /// Makes the prompt window and checks the microphone for as long as the app runs. Call from
    /// the main thread.
    pub fn spawn(app: AppHandle, cfg: SharedConfig) {
        if let Err(e) = create_window(&app) {
            log::error!("could not make the call prompt window: {e}");
            return;
        }
        let spawned = std::thread::Builder::new().name("calls".into()).spawn(move || {
            let mut watch = Watch::default();
            let mut offered_at = Instant::now();
            loop {
                std::thread::sleep(CHECK_EVERY);
                let (remind, apps) = {
                    let c = cfg.read().unwrap();
                    (c.meeting.remind, c.meeting.apps.clone())
                };
                let transcribing = crate::meeting::running();
                if !remind || !crate::syscap::supported() {
                    watch = Watch::default();
                    if SHOWING.load(Ordering::SeqCst) != NONE {
                        hide(&app);
                    }
                    continue;
                }
                match watch.step(&check(&apps), transcribing) {
                    Some(prompt) => {
                        log::info!("call: {prompt:?}");
                        offered_at = Instant::now();
                        show(&app, &prompt);
                    }
                    None => tidy(&app, transcribing, watch.in_call(), offered_at.elapsed()),
                }
            }
        });
        if let Err(e) = spawned {
            log::error!("could not start the call watcher: {e}");
        }
    }

    /// Takes a prompt away once it no longer applies: a transcript was started or stopped some
    /// other way, an offer went unanswered, or a call that ended is back (the next meeting).
    fn tidy(app: &AppHandle, transcribing: bool, in_call: bool, shown_for: Duration) {
        let stale = match SHOWING.load(Ordering::SeqCst) {
            OFFERED => transcribing || shown_for > OFFER_FOR,
            ENDED => !transcribing || in_call,
            _ => false,
        };
        if stale {
            hide(app);
        }
    }

    fn show(app: &AppHandle, prompt: &Prompt) {
        let Some(win) = app.get_webview_window(WINDOW) else {
            log::error!("call prompt window does not exist");
            return;
        };
        let (kind, state, name) = match prompt {
            Prompt::Start(id) => ("start", OFFERED, app_name(id)),
            Prompt::End => ("end", ENDED, String::new()),
        };
        SHOWING.store(state, Ordering::SeqCst);
        if let Ok(Some(m)) = win.primary_monitor() {
            let s = m.scale_factor();
            let right = (m.position().x as f64 + m.size().width as f64) / s;
            let top = m.position().y as f64 / s;
            let _ = win.set_position(LogicalPosition::new(right - WIDTH - 14.0, top + 38.0));
        }
        let _ = app.emit_to(WINDOW, "call-prompt", serde_json::json!({"kind": kind, "app": name}));
        if let Err(e) = win.show() {
            log::error!("could not show the call prompt: {e}");
        }
    }

    fn hide(app: &AppHandle) {
        SHOWING.store(NONE, Ordering::SeqCst);
        if let Some(win) = app.get_webview_window(WINDOW) {
            let _ = win.hide();
        }
    }

    /// A button on the prompt: start or stop the transcript, or just close it.
    pub fn answer(app: &AppHandle, action: &str) {
        hide(app);
        let wants = match action {
            "start" => true,
            "stop" => false,
            _ => return,
        };
        if crate::meeting::running() != wants {
            crate::toggle_meeting_from(app);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// What the microphone check sees, every two seconds, against the call apps in the real
        /// config: `STFU_CHECKS=30 cargo test live_calls -- --ignored --nocapture`
        #[test]
        #[ignore]
        fn live_calls() {
            let apps = crate::config::Config::load().map(|c| c.meeting.apps).unwrap_or_default();
            let checks = std::env::var("STFU_CHECKS").map_or(3, |n| n.parse().unwrap());
            println!("per-app list (macOS 14+): {:?}", processes().map(|p| p.len()));
            for _ in 0..checks {
                println!("{:?}, microphone in use: {}", check(&apps), device_in_use());
                std::thread::sleep(CHECK_EVERY);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(watch: &mut Watch, steps: &[(Mic, bool)]) -> Vec<Option<Prompt>> {
        steps.iter().map(|(mic, transcribing)| watch.step(mic, *transcribing)).collect()
    }

    #[test]
    fn a_call_is_offered_once_and_its_end_pointed_out() {
        let slack = || Mic::InCall("com.tinyspeck.slackmacgap".into());
        let mut watch = Watch::default();
        let mut steps = vec![(Mic::Free, false), (slack(), false), (slack(), false), (slack(), false)];
        steps.extend([(slack(), true), (Mic::Free, true), (slack(), true)]);
        steps.extend(std::iter::repeat_n((Mic::Free, true), END_CHECKS as usize));
        let prompts = run(&mut watch, &steps);

        let offered = Some(Prompt::Start("com.tinyspeck.slackmacgap".into()));
        assert_eq!(prompts[..4], [None, None, offered, None], "asks after two checks, once");
        assert!(prompts[4..prompts.len() - 1].iter().all(Option::is_none), "a dropout is not an end");
        assert_eq!(prompts.last().unwrap(), &Some(Prompt::End));
    }

    #[test]
    fn nothing_is_asked_that_would_not_help() {
        let meet = || Mic::InCall("com.google.Chrome".into());
        let mut watch = Watch::default();
        let mut steps = vec![(meet(), false), (Mic::Free, false), (meet(), false)];
        steps.extend([(meet(), true), (meet(), true)]);
        steps.extend(std::iter::repeat_n((Mic::Unknown, true), 20));
        steps.extend(std::iter::repeat_n((Mic::Free, false), END_CHECKS as usize));
        let prompts = run(&mut watch, &steps);
        assert!(prompts.iter().all(Option::is_none), "{prompts:?}");
    }
}
