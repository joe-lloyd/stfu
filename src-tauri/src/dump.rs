//! File dump mode: the recording itself goes into the app in front as an audio file, for a chat
//! with a model that listens to audio. Nothing is transcribed or cleaned up.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// Dumped recordings kept on disk. A chat may read a pasted file only when it uploads it, after
/// the paste, so the newest stay and the oldest go as new ones arrive.
const KEEP: usize = 20;

/// Where dumped recordings go: `dumps/` next to the config file.
pub fn dir() -> Result<PathBuf> {
    Ok(crate::config::Config::path()?.with_file_name("dumps"))
}

/// Writes the recording as `stfu-<id>.wav` in `root`, which only this user can read, then
/// removes all but the newest `KEEP`.
pub fn save(root: &Path, id: &str, wav: &[u8]) -> Result<PathBuf> {
    crate::history::create_private_dir(root)?;
    let path = root.join(format!("stfu-{id}.wav"));
    std::fs::write(&path, wav).with_context(|| format!("writing {}", path.display()))?;
    prune(root, &path);
    Ok(path)
}

/// Removes the oldest dumps, so `KEEP` are left counting `new`, the one just written, which is
/// never removed. Record ids start with the local date and time, so the names sort oldest first;
/// a clock set back could sort `new` first, which is why it is left out by name.
fn prune(root: &Path, new: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else { return };
    let mut dumps: Vec<PathBuf> =
        entries.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| is_dump(p) && p != new).collect();
    dumps.sort();
    let extra = dumps.len().saturating_sub(KEEP - 1);
    for old in &dumps[..extra] {
        if let Err(e) = std::fs::remove_file(old) {
            log::warn!("could not remove the old file dump {}: {e}", old.display());
        }
    }
}

fn is_dump(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    name.starts_with("stfu-") && name.ends_with(".wav")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_newest_dumps_and_nothing_else_is_touched() {
        let root = std::env::temp_dir().join(format!("stfu-dump-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("notes.txt"), "mine").unwrap();
        let ids: Vec<String> = (0..KEEP + 2).map(|i| format!("20261218-1430{i:02}-000")).collect();
        let mut last = PathBuf::new();
        for id in &ids {
            last = save(&root, id, b"RIFF").unwrap();
        }
        assert_eq!(last, root.join(format!("stfu-{}.wav", ids[KEEP + 1])));
        assert_eq!(std::fs::read(&last).unwrap(), b"RIFF");
        let mut left: Vec<String> =
            std::fs::read_dir(&root).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        let mut expected = vec!["notes.txt".to_string()];
        expected.extend(ids[2..].iter().map(|id| format!("stfu-{id}.wav")));
        assert_eq!(left, expected, "the two oldest dumps went; the other file stayed");

        let earlier = save(&root, "20261218-090000-000", b"RIFF").unwrap();
        assert!(earlier.exists(), "a clock set back still keeps the new dump");
        assert!(!root.join(format!("stfu-{}.wav", ids[2])).exists(), "the oldest other one went instead");
        let _ = std::fs::remove_dir_all(&root);
    }
}
