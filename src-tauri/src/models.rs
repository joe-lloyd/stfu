//! Speech models that run on this machine, shared by dictation (local_stt.rs) and meeting
//! transcripts (meeting.rs): where they live, downloading them, checking them, deleting them.

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

/// A model file in transcribe.cpp's GGUF format, pinned to a commit and a checksum.
pub struct ModelFile {
    pub name: &'static str,
    pub file: &'static str,
    pub url: &'static str,
    pub sha256: &'static str,
    pub bytes: u64,
}

impl ModelFile {
    pub fn path(&self) -> Result<PathBuf> {
        Ok(dir()?.join(self.file))
    }

    /// The download's size in megabytes, rounded, as Settings and the README give it.
    pub fn mb(&self) -> u64 {
        (self.bytes + 500_000) / 1_000_000
    }

    pub fn ready(&self) -> bool {
        self.path().map(|p| p.exists()).unwrap_or(false)
    }

    pub fn downloading(&self) -> bool {
        DOWNLOADING.lock().unwrap().contains(&self.file)
    }

    /// Downloads the model, checks it against its SHA-256, and only then moves it into place, so a
    /// cut-off or corrupted download is never loaded.
    pub async fn download(&'static self, mut progress: impl FnMut(u64, u64)) -> Result<()> {
        {
            let mut busy = DOWNLOADING.lock().unwrap();
            if busy.contains(&self.file) {
                bail!("the model is already downloading");
            }
            busy.push(self.file);
        }
        // Cleared however the download ends, including when its future is dropped.
        struct Done(&'static str);
        impl Drop for Done {
            fn drop(&mut self) {
                DOWNLOADING.lock().unwrap().retain(|f| *f != self.0);
            }
        }
        let _done = Done(self.file);
        self.fetch(&mut progress).await
    }

    async fn fetch(&self, progress: &mut impl FnMut(u64, u64)) -> Result<()> {
        let dir = dir()?;
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let part = dir.join(format!("{}.part", self.file));
        // No overall timeout, since a slow line may need minutes, but a stalled one fails.
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(30))
            .build()?;
        let mut resp = client
            .get(self.url)
            .send()
            .await
            .context("downloading the speech model")?
            .error_for_status()
            .context("downloading the speech model")?;
        let total = resp.content_length().unwrap_or(self.bytes);
        let mut file = std::fs::File::create(&part).with_context(|| format!("creating {}", part.display()))?;
        let mut sha = Sha256::new();
        let mut done = 0u64;
        while let Some(bytes) = resp.chunk().await.context("downloading the speech model")? {
            file.write_all(&bytes).with_context(|| format!("writing {}", part.display()))?;
            sha.update(&bytes);
            done += bytes.len() as u64;
            progress(done, total);
        }
        file.sync_all()?;
        drop(file);
        let got = hex(&sha.finalize());
        if got != self.sha256 {
            let _ = std::fs::remove_file(&part);
            bail!("the download was corrupted (checksum {got}); try again");
        }
        // A new file renamed over the path, never written in place: a loaded model is
        // memory-mapped from it. (Windows refuses to delete or replace a mapped file, which is why
        // a model is always unloaded before it is deleted.)
        std::fs::rename(&part, self.path()?).context("moving the model into place")?;
        log::info!("speech model downloaded and verified: {}", self.file);
        Ok(())
    }

    pub fn delete(&self) -> Result<()> {
        let path = self.path()?;
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("deleting {}", path.display()))
            }
            _ => Ok(()),
        }
    }
}

/// Files being downloaded right now, by name.
static DOWNLOADING: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

/// With the app's other large local data, not the config: on Windows that keeps half a gigabyte
/// out of the roaming profile, on Linux out of `~/.config`. On macOS both are Application Support.
fn dir() -> Result<PathBuf> {
    Ok(dirs::data_local_dir().context("no local data directory on this platform")?.join("stfu").join("models"))
}

/// The SHA-256 of `data`, in lower-case hex like the pinned checksums.
#[cfg(test)]
pub(crate) fn sha256(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

fn hex(digest: &[u8]) -> String {
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_a_known_digest() {
        assert_eq!(sha256(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        // Fed in pieces, as a download is.
        let mut sha = Sha256::new();
        sha.update(b"a");
        sha.update(b"bc");
        assert_eq!(hex(&sha.finalize()), sha256(b"abc"));
    }

    /// Models downloaded before they moved to the local data folder are still found on macOS.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_models_stay_where_they_were_on_macos() {
        let old = crate::config::Config::path().unwrap().with_file_name("models");
        assert_eq!(dir().unwrap(), old);
    }
}
