//! Loads a clean-up model that runs on this machine before a take needs it.
//!
//! Ollama unloads a model after five idle minutes. On an RTX 3090 the next take then waited
//! 7 to 18 s for `llama3.2:3b` to load, against 0.4 to 1.7 s when it was still loaded. Speech to
//! text needs none of this: whisper.cpp's server loads its model once, at startup, and keeps it.
//!
//! `Press` loads the model the moment the hotkey goes down, so it loads while you speak. `Always`
//! also asks Ollama to keep it for `KEEP`, and asks again every `REFRESH`: it never unloads while
//! stfu runs on that profile, and unloads by itself once stfu quits or the profile changes.

use crate::config::{is_local_url, Config, WarmMode};
use crate::llm::{self, Style};
use crate::SharedConfig;
use anyhow::{anyhow, Result};
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tokio::sync::Notify;

const KEEP: &str = "10m";
const REFRESH: Duration = Duration::from_secs(4 * 60);

static WARMING: AtomicBool = AtomicBool::new(false);

/// True when the profile in use cleans up with a model on this machine and warming is on.
pub fn wanted(cfg: &Config) -> bool {
    cfg.warm != WarmMode::Off && cfg.llm().enabled && is_local_url(&cfg.llm().base_url)
}

/// Loads the model and caches the system prompt a take of this style is sent. A warm-up that is
/// already running covers this one, so presses in quick succession send one.
pub async fn warm(client: &reqwest::Client, cfg: &Config, style: Style) {
    if !wanted(cfg) || WARMING.swap(true, Ordering::SeqCst) {
        return;
    }
    let _busy = Busy;
    let started = Instant::now();
    if cfg.warm == WarmMode::Always {
        if let Err(e) = keep_loaded(client, cfg).await {
            log::debug!("no Ollama keep-alive (not Ollama, or not running): {e:#}");
        }
    }
    match llm::prime(client, cfg, style).await {
        Ok(()) => log::info!("clean-up model warm in {:?}", started.elapsed()),
        Err(e) => log::warn!("could not warm the clean-up model: {e:#}"),
    }
}

struct Busy;

impl Drop for Busy {
    fn drop(&mut self) {
        WARMING.store(false, Ordering::SeqCst);
    }
}

/// Ollama's own API sets how long a model stays loaded; its OpenAI-compatible one has no field
/// for it. A request without one leaves a loaded model's time as it is, so the takes in between
/// do not shorten it.
async fn keep_loaded(client: &reqwest::Client, cfg: &Config) -> Result<()> {
    let url = format!("{}/api/chat", ollama_root(&cfg.llm().base_url));
    let body = json!({"model": cfg.llm().model, "messages": [], "keep_alive": KEEP});
    let resp = client.post(&url).json(&body).timeout(Duration::from_secs(120)).send().await?;
    if !resp.status().is_success() {
        return Err(anyhow!("{url}: HTTP {}", resp.status()));
    }
    Ok(())
}

fn ollama_root(base_url: &str) -> &str {
    let base = base_url.trim_end_matches('/');
    base.strip_suffix("/v1").unwrap_or(base)
}

fn nudged() -> &'static Notify {
    static NUDGE: OnceLock<Notify> = OnceLock::new();
    NUDGE.get_or_init(Notify::new)
}

/// The config changed: the keeper looks again now instead of at its next refresh.
pub fn nudge() {
    nudged().notify_one();
}

/// Runs `Always` mode for as long as the app runs: warm at launch, after every config change,
/// and every `REFRESH`.
pub fn spawn_keeper(cfg: SharedConfig) {
    let spawned = std::thread::Builder::new().name("warm".into()).spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime");
        let client = reqwest::Client::new();
        rt.block_on(async move {
            loop {
                let snapshot = cfg.read().unwrap().clone();
                if snapshot.warm == WarmMode::Always {
                    warm(&client, &snapshot, crate::take_style(&snapshot, false)).await;
                }
                let _ = tokio::time::timeout(REFRESH, nudged().notified()).await;
            }
        });
    });
    if let Err(e) = spawned {
        log::error!("could not start the warm-up thread: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    fn local(warm: WarmMode) -> Config {
        let mut cfg = Config::default();
        cfg.warm = warm;
        cfg.active_profile = "Local (offline)".into();
        cfg
    }

    #[test]
    fn only_models_on_this_machine_are_warmed() {
        assert!(wanted(&local(WarmMode::Press)));
        assert!(wanted(&local(WarmMode::Always)));
        assert!(!wanted(&local(WarmMode::Off)));
        let mut off = local(WarmMode::Always);
        off.profiles.iter_mut().for_each(|p| p.llm.enabled = false);
        assert!(!wanted(&off), "no clean-up, nothing to load");
        let mut cloud = Config::default();
        cloud.warm = WarmMode::Always;
        assert!(!wanted(&cloud), "a cloud model would only cost tokens");
    }

    /// Stands in for Ollama: answers every request with one cleaned reply and hands back each
    /// request's path and JSON body.
    fn fake_ollama(replies: usize) -> (String, mpsc::Receiver<(String, serde_json::Value)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}/v1", listener.local_addr().unwrap().port());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(replies) {
                let mut stream = stream.unwrap();
                let (path, body) = read_request(&mut stream);
                let reply = json!({"choices": [{"message": {"content":
                    "{\"original\": \"x\", \"cleaned\": \"Please send the quarterly report to finance today.\"}"}}]})
                .to_string();
                let head = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", reply.len());
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(reply.as_bytes()).unwrap();
                tx.send((path, body)).unwrap();
            }
        });
        (url, rx)
    }

    fn read_request(stream: &mut std::net::TcpStream) -> (String, serde_json::Value) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let head_end = loop {
            let n = stream.read(&mut chunk).unwrap();
            buf.extend_from_slice(&chunk[..n]);
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
        let length: usize = head
            .lines()
            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap()))
            .unwrap_or(0);
        while buf.len() < head_end + length {
            let n = stream.read(&mut chunk).unwrap();
            buf.extend_from_slice(&chunk[..n]);
        }
        let path = head.split_whitespace().nth(1).unwrap().to_string();
        (path, serde_json::from_slice(&buf[head_end..head_end + length]).unwrap())
    }

    #[test]
    fn keeping_warm_loads_the_model_and_caches_the_prompt_the_take_is_sent() {
        let (url, requests) = fake_ollama(3);
        let mut cfg = local(WarmMode::Always);
        cfg.profiles.iter_mut().for_each(|p| p.llm.base_url = url.clone());
        let client = reqwest::Client::new();
        let rt = tokio::runtime::Runtime::new().unwrap();

        rt.block_on(warm(&client, &cfg, Style::Clean));
        let cleaned = rt.block_on(llm::cleanup(&client, &cfg, "um please send the quarterly report to finance today"));

        let (load_path, load) = requests.recv().unwrap();
        let (prime_path, prime) = requests.recv().unwrap();
        let (take_path, take) = requests.recv().unwrap();
        assert_eq!(load_path, "/api/chat");
        assert_eq!(load, json!({"model": "llama3.2:3b", "messages": [], "keep_alive": "10m"}));
        assert_eq!((prime_path.as_str(), take_path.as_str()), ("/v1/chat/completions", "/v1/chat/completions"));
        assert_eq!(prime["max_tokens"], 1);
        assert_eq!(prime["messages"].as_array().unwrap().len(), 1);
        assert_eq!(prime["messages"][0], take["messages"][0], "the take reuses the cached system prompt");
        assert_eq!(cleaned.unwrap(), "Please send the quarterly report to finance today.");
    }

    /// Against the Ollama in the real config: a take with the model unloaded, then the same take
    /// after a warm-up, and how long Ollama keeps the model after a keep-loaded warm-up and after
    /// the take that follows it. `cargo test live_warm -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_warm() {
        let mut cfg = Config::load().expect("config");
        let take = "um so can you go ahead and add the new music to the sounds page and uh update the \
            sound page as well and then let me know when it's done so I can test it tonight";
        let client = reqwest::Client::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let root = ollama_root(&cfg.llm().base_url).to_string();
        let model = cfg.llm().model.clone();
        let loaded = || -> Option<String> {
            let ps: serde_json::Value = rt.block_on(async {
                client.get(format!("{root}/api/ps")).send().await.unwrap().json().await.unwrap()
            });
            ps["models"].as_array()?.iter().find(|m| m["name"] == model.as_str()).map(|m| m["expires_at"].to_string())
        };
        let unload = || {
            rt.block_on(client.post(format!("{root}/api/generate")).json(&json!({"model": model, "keep_alive": 0})).send()).unwrap();
            while loaded().is_some() {
                std::thread::sleep(Duration::from_millis(200));
            }
        };
        let timed = |label: &str, cfg: &Config| {
            let t = Instant::now();
            let out = rt.block_on(llm::cleanup(&client, cfg, take));
            println!("{label}: {} ms -> {}", t.elapsed().as_millis(), out.map_or_else(|e| format!("ERROR {e:#}"), |o| o));
        };

        unload();
        timed("take, model unloaded", &cfg);
        unload();
        cfg.warm = WarmMode::Press;
        let t = Instant::now();
        rt.block_on(warm(&client, &cfg, Style::Clean));
        println!("warm-up on press: {} ms", t.elapsed().as_millis());
        timed("take after warm-up", &cfg);
        cfg.warm = WarmMode::Always;
        rt.block_on(warm(&client, &cfg, Style::Clean));
        println!("now {:?}; kept until {:?} after a keep-loaded warm-up", chrono::Utc::now(), loaded());
        timed("next take", &cfg);
        println!("kept until {:?} after that take", loaded());
    }
}
