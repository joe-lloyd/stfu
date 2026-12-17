//! Puts text where the cursor is: clipboard + synthetic paste keystroke, then restores the
//! clipboard unless the text should stay there. Remote desktop mode types it instead.

use crate::config::InsertMode;
use anyhow::{Context, Result};
use std::sync::atomic::AtomicBool;
use std::thread::sleep;
use std::time::Duration;

/// What became of the text besides going in.
pub struct Inserted {
    /// The dictation was left on the clipboard.
    pub kept: bool,
    /// Characters remote desktop mode could not type.
    pub left_out: usize,
}

/// Typing leaves the clipboard alone unless the text should stay there, or some of it could not
/// be typed: then all of it waits on the clipboard. The keys are already in by then, so a failed
/// copy is not a failed take.
pub fn insert(text: &str, how: InsertMode, keep_on_clipboard: bool, paused: &AtomicBool) -> Result<Inserted> {
    if how == InsertMode::Paste {
        paste(text, keep_on_clipboard)?;
        return Ok(Inserted { kept: keep_on_clipboard, left_out: 0 });
    }
    let left_out = crate::typing::type_text(text, paused)?;
    let copy = || arboard::Clipboard::new().and_then(|mut c| c.set_text(text.to_string()));
    let kept = (keep_on_clipboard || left_out > 0)
        && copy().inspect_err(|e| log::warn!("typed, but could not copy the dictation: {e}")).is_ok();
    Ok(Inserted { kept, left_out })
}

fn paste(text: &str, keep_on_clipboard: bool) -> Result<()> {
    let mut clipboard = arboard::Clipboard::new().context("opening clipboard")?;
    let previous = clipboard.get_text().ok();
    clipboard.set_text(text.to_string()).context("writing clipboard")?;
    sleep(Duration::from_millis(60));

    send_paste_keystroke()?;
    if keep_on_clipboard {
        return Ok(());
    }

    // Give the target app time to read the clipboard before we put the old content back.
    sleep(Duration::from_millis(250));
    if let Some(prev) = previous {
        let _ = clipboard.set_text(prev);
    }
    Ok(())
}

/// macOS: post Cmd+V as raw CGEvents using the virtual keycode for V. This deliberately avoids
/// any character-to-keycode lookup, because Text Input Services must not be called off the
/// main thread on macOS 26 and that is exactly what generic input libraries do.
#[cfg(target_os = "macos")]
fn send_paste_keystroke() -> Result<()> {
    use anyhow::anyhow;
    use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation};
    use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

    const KVK_ANSI_V: u16 = 9;
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|_| anyhow!("creating event source"))?;
    for down in [true, false] {
        let ev = CGEvent::new_keyboard_event(source.clone(), KVK_ANSI_V, down)
            .map_err(|_| anyhow!("creating key event"))?;
        ev.set_flags(CGEventFlags::CGEventFlagCommand);
        ev.post(CGEventTapLocation::HID);
        sleep(Duration::from_millis(10));
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn send_paste_keystroke() -> Result<()> {
    use enigo::{Direction, Enigo, Key, Keyboard, Settings};
    let mut enigo = Enigo::new(&Settings::default()).context("initialising input synthesis")?;
    enigo.key(Key::Control, Direction::Press)?;
    enigo.key(Key::Unicode('v'), Direction::Click)?;
    enigo.key(Key::Control, Direction::Release)?;
    Ok(())
}
