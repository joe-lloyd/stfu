use crate::config::{Config, LocalStt};
use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use std::time::Duration;

#[derive(Deserialize)]
struct TranscriptionResponse {
    text: String,
}

/// Which HTTP shape a transcription server speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SttApi {
    /// `/audio/transcriptions` with a `model` field: OpenAI, Groq, Speaches, LocalAI.
    OpenAi,
    /// whisper.cpp's own server: `/inference`, no `model` field, one model per process.
    WhisperCpp,
}

pub fn api_for(value: Option<&str>) -> SttApi {
    match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("whispercpp") | Some("whisper.cpp") | Some("inference") => SttApi::WhisperCpp,
        _ => SttApi::OpenAi,
    }
}

/// Where a take's transcript came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    /// The model inside stfu (see local_stt.rs).
    Local,
    /// The profile's speech-to-text server.
    Server,
}

impl Engine {
    pub fn name(self) -> &'static str {
        match self {
            Engine::Local => HERE,
            Engine::Server => "the server",
        }
    }
}

/// What the machine stfu runs on is called, as in "transcribed on this Mac" (src/here.ts too).
pub const HERE: &str = if cfg!(target_os = "macos") {
    "this Mac"
} else if cfg!(target_os = "windows") {
    "this PC"
} else {
    "this computer"
};

/// A take's transcript, and what it took to get it.
pub struct Heard {
    pub text: String,
    /// The engine's own reply, for the history.
    pub response: serde_json::Value,
    pub engine: Engine,
    /// Why the other engine was tried first and gave up, when it did.
    pub fell_back: Option<String>,
}

/// The order to try the engines in. The model inside stfu only takes part once it is downloaded,
/// and the server only when it has a key (or needs none); either may be all there is.
pub fn plan(mode: LocalStt, local_ready: bool, server_usable: bool) -> Vec<Engine> {
    let local = mode != LocalStt::Off && local_ready;
    let order: &[Engine] = match mode {
        LocalStt::First => &[Engine::Local, Engine::Server],
        LocalStt::Backup | LocalStt::Off => &[Engine::Server, Engine::Local],
    };
    order
        .iter()
        .copied()
        .filter(|e| match e {
            Engine::Local => local,
            Engine::Server => server_usable,
        })
        .collect()
}

/// Transcribes a take with whichever engine works: one failing (a rate limit, no network, a model
/// still downloading) hands the take to the other, so speech is only lost when both fail.
pub async fn transcribe_take(client: &reqwest::Client, cfg: &Config, wav: Vec<u8>) -> Result<Heard> {
    let order = plan(cfg.local_stt, local_ready(), cfg.stt_key().is_some());
    if order.is_empty() {
        // Nothing can transcribe. With no key, a model still on its way is the reason to give: a
        // first launch needs no key, so its first takes may beat the download.
        if cfg.local_stt.wanted() && crate::local_stt::cpu_supported() {
            bail!("the speech model is not downloaded yet (Settings shows its progress), and there is no speech-to-text key to use a server meanwhile");
        }
        // Otherwise the server's own error says what is missing.
        return transcribe_full(client, cfg, wav)
            .await
            .map(|(text, response)| Heard { text, response, engine: Engine::Server, fell_back: None });
    }
    let mut failed: Vec<String> = Vec::new();
    for engine in order {
        let attempt = match engine {
            Engine::Local => transcribe_local(cfg, wav.clone()).await,
            Engine::Server => transcribe_full(client, cfg, wav.clone()).await,
        };
        match attempt {
            Ok((text, response)) => {
                let fell_back = (!failed.is_empty()).then(|| failed.join("; "));
                if let Some(why) = &fell_back {
                    log::warn!("speech-to-text fell back to {}: {why}", engine.name());
                }
                return Ok(Heard { text, response, engine, fell_back });
            }
            Err(e) => {
                log::warn!("speech-to-text on {} failed: {e:#}", engine.name());
                failed.push(format!("{}: {e:#}", engine.name()));
            }
        }
    }
    Err(anyhow!("{}", failed.join("; ")))
}

fn local_ready() -> bool {
    crate::local_stt::ready()
}

async fn transcribe_local(cfg: &Config, wav: Vec<u8>) -> Result<(String, serde_json::Value)> {
    let cfg = cfg.clone();
    let heard = tokio::task::spawn_blocking(move || crate::local_stt::transcribe(&wav, &cfg))
        .await
        .map_err(|e| anyhow!("the local speech model stopped: {e}"))??;
    Ok((heard.text, heard.response))
}

/// Sends a WAV to a transcription server: OpenAI-compatible by default, whisper.cpp's
/// `/inference` when the profile says so. Both answer with `{"text": ...}`.
pub async fn transcribe(client: &reqwest::Client, cfg: &Config, wav: Vec<u8>) -> Result<String> {
    transcribe_full(client, cfg, wav).await.map(|(text, _)| text)
}

/// Like `transcribe`, but also hands back the server's whole JSON reply for the history.
pub async fn transcribe_full(
    client: &reqwest::Client,
    cfg: &Config,
    wav: Vec<u8>,
) -> Result<(String, serde_json::Value)> {
    let key = cfg
        .stt_key()
        .context("no speech-to-text API key: set stt.api_key in config.json or STFU_STT_API_KEY")?;
    let base = cfg.stt().base_url.trim_end_matches('/');
    let api = api_for(cfg.stt().api.as_deref());
    let url = match api {
        SttApi::OpenAi => format!("{base}/audio/transcriptions"),
        SttApi::WhisperCpp => format!("{base}/inference"),
    };

    let file = reqwest::multipart::Part::bytes(wav)
        .file_name("audio.wav")
        .mime_str("audio/wav")?;
    let mut form = reqwest::multipart::Form::new()
        .part("file", file)
        .text("response_format", "json");
    // whisper.cpp serves one model per process and rejects nothing, but sending a model it does
    // not know is pointless; the OpenAI shape requires it.
    if api == SttApi::OpenAi {
        form = form.text("model", cfg.stt().model.clone());
    }
    if !cfg.stt().language.trim().is_empty() {
        form = form.text("language", cfg.stt().language.trim().to_string());
    }
    // The dictionary's words as a vocabulary hint. Both server shapes take a `prompt` field.
    if let Some(prompt) = crate::dictionary::stt_prompt(&cfg.dictionary) {
        form = form.text("prompt", prompt);
    }

    let resp = client
        .post(&url)
        .bearer_auth(key)
        .multipart(form)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .context("speech-to-text request failed")?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(anyhow!("speech-to-text HTTP {status}: {}", body.chars().take(300).collect::<String>()));
    }
    let raw: serde_json::Value =
        serde_json::from_str(&body).context("speech-to-text returned unexpected JSON")?;
    let parsed: TranscriptionResponse =
        serde_json::from_value(raw.clone()).context("speech-to-text returned unexpected JSON")?;
    Ok((parsed.text.trim().to_string(), raw))
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whispercpp_is_recognised_by_its_aliases() {
        assert_eq!(api_for(Some("whispercpp")), SttApi::WhisperCpp);
        assert_eq!(api_for(Some("whisper.cpp")), SttApi::WhisperCpp);
        assert_eq!(api_for(Some(" WhisperCpp ")), SttApi::WhisperCpp);
    }

    #[test]
    fn local_first_falls_back_to_the_server() {
        use Engine::*;
        assert_eq!(plan(LocalStt::First, true, true), [Local, Server]);
        assert_eq!(plan(LocalStt::First, true, false), [Local], "no key: the model alone");
        assert_eq!(plan(LocalStt::First, false, true), [Server], "still downloading: the server alone");
    }

    #[test]
    fn backup_tries_the_server_first() {
        use Engine::*;
        assert_eq!(plan(LocalStt::Backup, true, true), [Server, Local]);
        assert_eq!(plan(LocalStt::Backup, true, false), [Local]);
        assert_eq!(plan(LocalStt::Backup, false, true), [Server]);
    }

    #[test]
    fn off_never_uses_the_model() {
        assert_eq!(plan(LocalStt::Off, true, true), [Engine::Server]);
        assert!(plan(LocalStt::Off, true, false).is_empty());
    }

    /// A server on this machine that answers every request like Groq's free tier on its 101st
    /// take of the day. Returns its base URL.
    fn rate_limited_server() -> String {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream);
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0; length];
                let _ = reader.read_exact(&mut body);
                let reply = r#"{"error":{"message":"Rate limit reached for model `whisper-large-v3-turbo` on requests per day (RPD): Limit 100, Used 100, Requested 1."}}"#;
                let _ = write!(
                    reader.get_mut(),
                    "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
            }
        });
        url
    }

    /// The model inside stfu takes over from a rate-limited server, and is used first when it
    /// should be. Needs the model in the app folder (point HOME at a copy to keep it apart):
    /// `HOME=<dir> STFU_LOCAL_WAV=take.wav cargo test -- --ignored --nocapture rate_limited`.
    /// With `STFU_LOCAL_EXPECT` set, the transcript must also contain those words (CI checks a
    /// known recording this way on every platform, see .github/workflows/speech.yml).
    #[test]
    #[ignore]
    fn a_rate_limited_server_still_gets_the_words_out() {
        let wav = std::fs::read(std::env::var("STFU_LOCAL_WAV").expect("set STFU_LOCAL_WAV")).unwrap();
        assert!(crate::local_stt::ready(), "download the model first: {:?}", crate::local_stt::MODEL.path());
        let mut cfg = Config::default();
        cfg.active_mut().stt.base_url = rate_limited_server();
        let client = reqwest::Client::new();
        let rt = tokio::runtime::Runtime::new().unwrap();

        cfg.local_stt = LocalStt::Backup;
        let heard = rt.block_on(transcribe_take(&client, &cfg, wav.clone())).unwrap();
        println!("backup: {:?} after {:?}\n{}", heard.engine, heard.fell_back, heard.text);
        assert_eq!(heard.engine, Engine::Local);
        assert!(heard.fell_back.as_deref().is_some_and(|why| why.contains("429")), "{:?}", heard.fell_back);
        assert!(heard.text.split_whitespace().count() >= 3, "{:?}", heard.text);
        if let Ok(expect) = std::env::var("STFU_LOCAL_EXPECT") {
            let words = |s: &str| {
                s.to_lowercase()
                    .split(|c: char| !c.is_alphanumeric() && c != '\'')
                    .filter(|w| !w.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            assert!(words(&heard.text).contains(&words(&expect)), "expected {expect:?} in {:?}", heard.text);
        }

        cfg.local_stt = LocalStt::First;
        let t = std::time::Instant::now();
        let first = rt.block_on(transcribe_take(&client, &cfg, wav.clone())).unwrap();
        println!("first: {:?} in {:?}", first.engine, t.elapsed());
        assert_eq!(first.engine, Engine::Local);
        assert_eq!(first.fell_back, None, "the server is never asked");
        assert_eq!(first.text, heard.text);

        cfg.local_stt = LocalStt::Off;
        let err = rt.block_on(transcribe_take(&client, &cfg, wav)).err().expect("only the server, which refuses");
        assert!(format!("{err:#}").contains("429"), "{err:#}");
    }

    #[test]
    fn everything_else_is_the_openai_shape() {
        assert_eq!(api_for(None), SttApi::OpenAi);
        assert_eq!(api_for(Some("")), SttApi::OpenAi);
        assert_eq!(api_for(Some("openai")), SttApi::OpenAi);
    }
}
