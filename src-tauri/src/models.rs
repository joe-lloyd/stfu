//! Speech models that run on this machine, shared by dictation (local_stt.rs) and meeting
//! transcripts (meeting.rs): where they live, downloading them, checking them, deleting them.

use anyhow::{bail, Context, Result};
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

    pub fn ready(&self) -> bool {
        self.path().map(|p| p.exists()).unwrap_or(false)
    }

    pub fn downloading(&self) -> bool {
        DOWNLOADING.lock().unwrap().contains(&self.file)
    }

    /// Downloads the model next to the config, checks it against its SHA-256, and only then moves
    /// it into place, so a cut-off or corrupted download is never loaded.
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
        let got = sha.finish();
        if got != self.sha256 {
            let _ = std::fs::remove_file(&part);
            bail!("the download was corrupted (checksum {got}); try again");
        }
        // A new file renamed over the path, never written in place: a loaded model is
        // memory-mapped from it.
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

fn dir() -> Result<PathBuf> {
    Ok(crate::config::Config::path()?.with_file_name("models"))
}

/// SHA-256 from CommonCrypto, which ships with macOS.
#[repr(C)]
pub(crate) struct Sha256([u32; 26]); // CC_SHA256_CTX

extern "C" {
    fn CC_SHA256_Init(ctx: *mut Sha256) -> i32;
    fn CC_SHA256_Update(ctx: *mut Sha256, data: *const u8, len: u32) -> i32;
    fn CC_SHA256_Final(md: *mut u8, ctx: *mut Sha256) -> i32;
}

impl Sha256 {
    pub(crate) fn new() -> Self {
        let mut ctx = Sha256([0; 26]);
        unsafe { CC_SHA256_Init(&mut ctx) };
        ctx
    }

    pub(crate) fn update(&mut self, data: &[u8]) {
        for part in data.chunks(u32::MAX as usize) {
            unsafe { CC_SHA256_Update(self, part.as_ptr(), part.len() as u32) };
        }
    }

    pub(crate) fn finish(mut self) -> String {
        let mut md = [0u8; 32];
        unsafe { CC_SHA256_Final(md.as_mut_ptr(), &mut self) };
        md.iter().map(|b| format!("{b:02x}")).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_a_known_digest() {
        let mut sha = Sha256::new();
        sha.update(b"abc");
        assert_eq!(sha.finish(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
