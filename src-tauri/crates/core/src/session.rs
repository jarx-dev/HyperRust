//! One dictation, minus the OS: audio chunks in, transcript (and optional
//! post-processed text) out. Shared by the app and the headless smoke test.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::Client;
use tokio::sync::{mpsc, oneshot};

use crate::audio::{contains_speech, TARGET_RATE};
use crate::catalog;
use crate::config::{LlmBackend, LlmSettings, SttSettings};
use crate::dictionary::DictionaryEntry;
use crate::error::{Error, Result};
use crate::http::{Probe, ANSWER_OVERDUE, SILENCE};
use crate::llm::{self, CliKind, LlmOutput};
use crate::modes::Mode;
use crate::stt::offline::{self, OfflineModel};
use crate::stt::{self, live, SttProviderKind, SttRequest};

#[derive(Debug)]
pub struct SttOutcome {
    pub text: String,
    /// The transcript came from the streaming session (no batch fallback).
    pub streamed: bool,
    /// The provider failed and the offline model recognized the recording.
    pub offline: bool,
    /// Only after the speech provider gave no answer. See [`Self::skips_llm`].
    ai_check: Option<AiCheck>,
    /// Why streaming was abandoned for a batch request, or the cloud for the
    /// offline model.
    pub fallback_reason: Option<String>,
    pub audio_samples: usize,
    pub connected_at: Option<Instant>,
    /// USD the provider reported for a batch request (OpenRouter does).
    pub cost_usd: Option<f64>,
    /// Position in the keys given to [`transcribe`] of the key that worked.
    pub key_index: usize,
}

/// Asks on while the offline model works, so the answer is up to date when the
/// transcript is ready.
#[derive(Debug)]
struct AiCheck {
    probe: Probe,
    failure: Instant,
    grace: Duration,
}

impl SttOutcome {
    /// Whether to skip post-processing, because the AI cannot be reached either.
    pub async fn skips_llm(&self) -> bool {
        match &self.ai_check {
            Some(c) => c.probe.gone_after(c.failure, c.grace).await,
            None => false,
        }
    }
}

/// Extra time, on top of the final-transcript timeout, for flushing the audio
/// backlog to the socket after the key release.
const LIVE_FLUSH_GRACE: Duration = Duration::from_secs(3);

/// A stream still not connected this long after the key release is given up
/// when an offline model can take over.
const OFFLINE_CONNECT_WAIT: Duration = Duration::from_secs(3);

/// Aborts the streaming task when dropped, so a cancelled dictation (Escape,
/// a too-short tap, a newer recording) also stops sending audio upstream.
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct LiveStream {
    task: AbortOnDrop<Result<String>>,
    /// Still to come: the stream was not connected at the key release.
    connecting: Option<oneshot::Receiver<Instant>>,
    /// Set when it connects after all.
    connected: Arc<AtomicBool>,
}

/// Whether the speech provider can still be reached after the key release.
struct Link {
    probe: Probe,
    /// The stream connected at some point.
    connected: Arc<AtomicBool>,
    /// The whole recording is being sent by a link that was alive: if it is
    /// slow, that holds up the probe's answers too.
    uploading: AtomicBool,
    samples: usize,
}

impl Link {
    /// A connected stream outweighs a probe that never got an answer.
    fn trusted(&self) -> bool {
        self.probe.answered().is_some() || !self.connected.load(Ordering::Relaxed)
    }

    fn gone(&self) -> bool {
        let uploading = self.uploading.load(Ordering::Relaxed);
        self.trusted() && self.probe.silent(if uploading { patience(self.samples) } else { SILENCE })
    }

    /// Ends when the provider is out of reach.
    async fn lost(&self) {
        while !self.gone() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

fn no_answer() -> Error {
    Error::Network(crate::tr!("no answer", "brak odpowiedzi"))
}

/// After a failure that the probes did not see coming (a slow upload, a short
/// break), the AI gets this long to answer before it is skipped.
const AI_GRACE: Duration = Duration::from_millis(1_500);

/// Collect the recording from `input` (closed on key release) and transcribe
/// it, streaming while the user speaks when the provider supports it and
/// falling back to a batch request if the stream fails.
///
/// `api_keys` are accounts of the same provider, the preferred one first: it
/// streams, and when an account refuses its key or has no credits left (see
/// [`Error::key_unusable`]) the recording goes to the next one as a batch request.
///
/// When the provider fails altogether, `offline` recognizes the recording on
/// this computer, less accurately. When the provider cannot be reached at all
/// (no internet), that happens right after the key release. `ai` is the probe of
/// the post-processing endpoint, if it has an address: one on this computer or
/// in the local network works without internet too.
pub async fn transcribe(
    client: &Client,
    stt_settings: &SttSettings,
    api_keys: &[String],
    offline: Option<&OfflineModel>,
    ai: Option<Probe>,
    mut input: mpsc::UnboundedReceiver<Vec<i16>>,
    min_samples: usize,
) -> Result<SttOutcome> {
    let Some(first_key) = api_keys.first() else {
        return Err(Error::MissingKey(stt_settings.provider.label()));
    };
    let probe = offline.map(|_| Probe::start(stt_settings.provider.base_url()));
    let mut connected_rx: Option<oneshot::Receiver<Instant>> = None;
    let mut live_tx: Option<mpsc::UnboundedSender<Vec<i16>>> = None;
    let mut live_task = None;

    if stt_settings.streaming {
        if let Some(proto) = stt::live_protocol(stt_settings, first_key) {
            let (tx, rx) = mpsc::unbounded_channel();
            let (ctx, crx) = oneshot::channel();
            let opts = live::LiveOptions {
                final_timeout: Duration::from_millis(stt_settings.final_timeout_ms),
                on_connected: Some(ctx),
            };
            live_task = Some(AbortOnDrop(tokio::spawn(live::run_live(proto, rx, opts))));
            live_tx = Some(tx);
            connected_rx = Some(crx);
        }
    }

    let mut audio: Vec<i16> = Vec::with_capacity(TARGET_RATE as usize * 30);
    while let Some(chunk) = input.recv().await {
        if let Some(tx) = &live_tx {
            if tx.send(chunk.clone()).is_err() {
                live_tx = None; // the stream already failed; keep recording for batch
            }
        }
        audio.extend_from_slice(&chunk);
    }
    drop(live_tx);

    // Only a receiver still waiting for the connection may be polled again.
    let (connected_at, connecting) = match connected_rx.map(|mut rx| (rx.try_recv(), rx)) {
        Some((Ok(at), _)) => (Some(at), None),
        Some((Err(oneshot::error::TryRecvError::Empty), rx)) => (None, Some(rx)),
        _ => (None, None),
    };
    if audio.len() < min_samples || !contains_speech(&audio, TARGET_RATE) {
        return Err(Error::NoSpeech); // dropping `live_task` aborts the stream
    }

    let connected = Arc::new(AtomicBool::new(connected_at.is_some()));
    let stream = live_task.map(|task| LiveStream { task, connecting, connected: connected.clone() });
    let link = probe.map(|probe| Link { probe, connected, uploading: AtomicBool::new(false), samples: audio.len() });
    let result = match &link {
        Some(link) if link.gone() => {
            drop(stream); // nothing is sent, also if the network comes back
            Err(no_answer())
        }
        Some(link) => tokio::select! {
            biased;
            result = cloud(client, stt_settings, api_keys, stream, &audio, connected_at, Some(link)) => result,
            () = link.lost() => Err(no_answer()),
        },
        None => cloud(client, stt_settings, api_keys, stream, &audio, connected_at, None).await,
    };
    let failed = match result {
        Err(e) if !matches!(e, Error::NoSpeech) => e,
        result => return result,
    };
    let (Some(model), Some(link)) = (offline, link) else {
        return Err(failed);
    };
    tracing::warn!("{}: {failed}; rozpoznaję na komputerze ({})", stt_settings.provider.label(), offline::LABEL);
    // A refused key or missing credits say nothing about the network. An AI
    // without an address (CLI) is out of reach when the speech provider is.
    let ai_check = if matches!(failed, Error::Network(_) | Error::Timeout(_)) {
        let (failure, grace) = (Instant::now(), if link.gone() { Duration::ZERO } else { AI_GRACE });
        let probe = ai.or_else(|| link.trusted().then_some(link.probe));
        probe.map(|probe| AiCheck { probe, failure, grace })
    } else {
        None
    };
    match offline::transcribe(model, &audio, &crate::dictionary::keyterms(&stt_settings.dictionary)).await {
        Ok(text) if !text.trim().is_empty() => Ok(SttOutcome {
            text,
            streamed: false,
            offline: true,
            ai_check,
            fallback_reason: Some(failed.to_string()),
            audio_samples: audio.len(),
            connected_at,
            cost_usd: Some(0.0),
            key_index: 0,
        }),
        Ok(_) => Err(failed),
        Err(e) => {
            tracing::warn!("{e}");
            Err(failed)
        }
    }
}

/// How long a stage may take after the key release before the offline model
/// is the better answer; cloud providers normally need 0.2–1.5 s.
fn patience(samples: usize) -> Duration {
    Duration::from_secs(5) + Duration::from_millis(samples as u64 * 100 / TARGET_RATE as u64)
}

/// The stream's transcript within `limit`. With an offline model waiting
/// (`has_offline`) a stream that does not connect is given up sooner; one that
/// does gets its own time to recognize.
async fn finish_stream(mut stream: LiveStream, limit: Duration, samples: usize, has_offline: bool) -> Result<String> {
    let mut limit = limit;
    if has_offline {
        if let Some(connecting) = stream.connecting {
            match tokio::time::timeout(OFFLINE_CONNECT_WAIT, connecting).await {
                Ok(Ok(_)) => stream.connected.store(true, Ordering::Relaxed),
                // A stream that failed dropped the sender: its error is read below.
                Ok(Err(_)) => {}
                Err(_) => return Err(Error::Timeout(OFFLINE_CONNECT_WAIT)),
            }
        }
        limit = limit.min(patience(samples));
    }
    match tokio::time::timeout(limit, &mut stream.task.0).await {
        Ok(Ok(result)) => result,
        Ok(Err(e)) => Err(Error::Other(format!("zadanie strumienia: {e}"))),
        Err(_) => Err(Error::Timeout(limit)),
    }
}

/// Finish the live stream or send the recording as a batch. With an offline
/// model waiting (it has a `link`) a dead connection is given up sooner.
async fn cloud(
    client: &Client,
    stt_settings: &SttSettings,
    api_keys: &[String],
    stream: Option<LiveStream>,
    audio: &[i16],
    connected_at: Option<Instant>,
    link: Option<&Link>,
) -> Result<SttOutcome> {
    let mut fallback_reason = None;
    let mut key_index = 0;
    if let Some(stream) = stream {
        let limit = Duration::from_millis(stt_settings.final_timeout_ms) + LIVE_FLUSH_GRACE;
        match finish_stream(stream, limit, audio.len(), link.is_some()).await {
            Ok(text) if !text.trim().is_empty() => {
                return Ok(SttOutcome {
                    text: text.trim().to_string(),
                    streamed: true,
                    offline: false,
                    ai_check: None,
                    fallback_reason: None,
                    audio_samples: audio.len(),
                    connected_at,
                    cost_usd: None,
                    key_index,
                });
            }
            Ok(_) => fallback_reason = Some("pusty wynik strumienia".to_string()),
            Err(e) => {
                // The account that refused the stream would refuse the batch too.
                if e.key_unusable() && api_keys.len() > 1 {
                    key_index = 1;
                }
                fallback_reason = Some(e.to_string());
            }
        }
        tracing::warn!(
            "{}: streaming nieudany ({}), wysyłam nagranie wsadowo",
            stt_settings.provider.label(),
            fallback_reason.as_deref().unwrap_or("")
        );
    }
    if let Some(link) = link {
        if link.gone() {
            return Err(no_answer());
        }
        // Only a link known to be alive gets the longer limit.
        let alive = link.probe.answered().is_some_and(|at| at.elapsed() < ANSWER_OVERDUE);
        link.uploading.store(alive, Ordering::Relaxed);
    }

    // Only after a failed stream: a batch-only model may be slow and still fine.
    let limit = (link.is_some() && fallback_reason.is_some()).then(|| patience(audio.len()));
    let (text, cost_usd) = loop {
        let request = transcribe_once(client, stt_settings, &api_keys[key_index], audio);
        let result = match limit {
            Some(limit) => tokio::time::timeout(limit, request).await.unwrap_or(Err(Error::Timeout(limit))),
            None => request.await,
        };
        match result {
            Err(e) if e.key_unusable() && key_index + 1 < api_keys.len() => {
                tracing::warn!("{}: klucz nr {} nie działa ({e}), próbuję następnego", stt_settings.provider.label(), key_index + 1);
                key_index += 1;
            }
            result => break result?,
        }
    };
    Ok(SttOutcome {
        text,
        streamed: false,
        offline: false,
        ai_check: None,
        fallback_reason,
        audio_samples: audio.len(),
        connected_at,
        cost_usd,
        key_index,
    })
}

/// Batch transcription of a complete recording, with the billed cost when
/// the provider reports it.
pub async fn transcribe_once(
    client: &Client,
    stt_settings: &SttSettings,
    api_key: &str,
    audio: &[i16],
) -> Result<(String, Option<f64>)> {
    let provider = stt::batch_provider(stt_settings.provider);
    let audio_secs = audio.len() as u64 / TARGET_RATE as u64;
    let timeout = Duration::from_millis(stt_settings.final_timeout_ms.max(15_000)) + Duration::from_secs(audio_secs);
    let keyterms = crate::dictionary::keyterms(&stt_settings.dictionary);
    let req = SttRequest {
        pcm: audio,
        model: stt_settings.batch_model(),
        language: stt_settings.language(),
        keyterms: &keyterms,
    };
    let (text, cost) = stt::transcribe_batch(client, provider.as_ref(), &req, api_key, timeout).await?;
    if text.trim().is_empty() {
        return Err(Error::NoSpeech);
    }
    Ok((text, cost))
}

/// What the transcript cost in USD and whether that is an estimate: billed by
/// the provider when the response says, else the built-in price list times
/// the recording.
pub fn stt_cost(stt_settings: &SttSettings, outcome: &SttOutcome) -> Option<(f64, bool)> {
    if let Some(usd) = outcome.cost_usd {
        return Some((usd, false));
    }
    let model = if outcome.streamed { stt_settings.realtime_model() } else { stt_settings.batch_model() };
    let mut per_hour = catalog::stt_hourly_price(stt_settings.provider, model, outcome.streamed)?;
    // ElevenLabs keyterms: +0.05 $/h, live and batch (price list of 30.12.2026).
    if stt_settings.provider == SttProviderKind::ElevenLabs && !crate::dictionary::keyterms(&stt_settings.dictionary).is_empty() {
        per_hour += 0.05;
    }
    Some((per_hour * outcome.audio_samples as f64 / TARGET_RATE as f64 / 3600.0, true))
}

/// Human-readable name of the post-processing target, for logs.
pub fn llm_label(llm_settings: &LlmSettings) -> String {
    match llm_settings.backend {
        LlmBackend::OpenAiCompatible => format!("endpoint:{}", llm_settings.model),
        LlmBackend::OpenRouter => format!("openrouter:{}", llm_settings.openrouter_model),
        LlmBackend::ClaudeCli => format!("claude-cli:{}", llm_settings.cli_model),
        LlmBackend::CodexCli => format!("codex-cli:{}", llm_settings.cli_model),
    }
}

/// Run the mode's post-processing over a transcript, with the user's
/// dictionary appended to the system prompt.
pub async fn post_process(
    client: &Client,
    llm_settings: &LlmSettings,
    mode: &Mode,
    dictionary: &[DictionaryEntry],
    transcript: &str,
    api_key: Option<&str>,
) -> Result<LlmOutput> {
    let timeout = Duration::from_millis(llm_settings.timeout_ms);
    let base = mode.system_prompt();
    let full = format!("{base}{}", crate::dictionary::prompt_hint(dictionary));
    let system = full.as_str();
    match llm_settings.backend {
        LlmBackend::ClaudeCli => llm::complete_cli(CliKind::Claude, &llm_settings.cli_model, system, transcript, timeout).await,
        LlmBackend::CodexCli => llm::complete_cli(CliKind::Codex, &llm_settings.cli_model, system, transcript, timeout).await,
        LlmBackend::OpenAiCompatible | LlmBackend::OpenRouter => {
            let (base, model) = llm_settings.http_target().expect("http backend");
            if base.is_empty() || model.is_empty() {
                return Err(Error::Other(crate::tr!("set the post-processing endpoint address and model", "ustaw adres i model endpointu post-processingu")));
            }
            if llm_settings.backend == LlmBackend::OpenRouter && api_key.is_none_or(|k| k.trim().is_empty()) {
                return Err(Error::MissingKey("OpenRouter"));
            }
            // The built-in cleanup prompt is recognised without the dictionary part.
            let effort = llm::effective_effort(&llm_settings.reasoning_effort, model, base);
            let body = llm::chat_body(model, system, transcript, effort);
            llm::complete_http(client, base, api_key, &body, timeout).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stream that connects after `connect_ms` and answers `answer_ms` later.
    fn stream(connect_ms: u64, answer_ms: u64) -> LiveStream {
        let (tx, rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(connect_ms)).await;
            let _ = tx.send(Instant::now());
            tokio::time::sleep(Duration::from_millis(answer_ms)).await;
            Ok("tekst".to_string())
        });
        LiveStream { task: AbortOnDrop(task), connecting: Some(rx), connected: Arc::default() }
    }

    #[tokio::test(start_paused = true)]
    async fn an_offline_model_shortens_only_the_wait_for_a_dead_stream() {
        let full = Duration::from_secs(13);
        let second = TARGET_RATE as usize;
        assert_eq!(finish_stream(stream(2_800, 400), full, second, true).await.unwrap(), "tekst");
        assert!(matches!(finish_stream(stream(3_500, 0), full, second, true).await, Err(Error::Timeout(OFFLINE_CONNECT_WAIT))));
        assert!(matches!(finish_stream(stream(100, 6_000), full, second, true).await, Err(Error::Timeout(_))));
        assert!(finish_stream(stream(3_500, 6_000), full, second, false).await.is_ok());
        // A refused stream reports its own error, not a timeout.
        let (tx, rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            drop(tx);
            Err(Error::from_status(401, "bad key"))
        });
        let refused = LiveStream { task: AbortOnDrop(task), connecting: Some(rx), connected: Arc::default() };
        let connected = refused.connected.clone();
        assert!(finish_stream(refused, full, second, true).await.unwrap_err().key_unusable());
        assert!(!connected.load(Ordering::Relaxed));
        let late = stream(2_800, 400);
        let connected = late.connected.clone();
        finish_stream(late, full, second, true).await.unwrap();
        assert!(connected.load(Ordering::Relaxed));
    }

    #[test]
    fn stt_cost_prefers_the_billed_amount() {
        let stt = SttSettings { provider: SttProviderKind::ElevenLabs, ..Default::default() };
        let minute = TARGET_RATE as usize * 60;
        let mut outcome = SttOutcome {
            text: "x".into(),
            streamed: true,
            offline: false,
            ai_check: None,
            fallback_reason: None,
            audio_samples: minute,
            connected_at: None,
            cost_usd: None,
            key_index: 0,
        };
        // scribe_v3_live: 0.22 $ per hour, +0.05 $ for the default dictionary's keyterms.
        let (usd, estimated) = stt_cost(&stt, &outcome).unwrap();
        assert!((usd - 0.27 / 60.0).abs() < 1e-9 && estimated);
        let no_dictionary = SttSettings { dictionary: vec![], ..stt.clone() };
        assert!((stt_cost(&no_dictionary, &outcome).unwrap().0 - 0.22 / 60.0).abs() < 1e-9);
        outcome.cost_usd = Some(0.000975);
        assert_eq!(stt_cost(&stt, &outcome), Some((0.000975, false)));
    }
}
