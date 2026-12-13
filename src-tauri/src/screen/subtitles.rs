//! Build captions only from PCM successfully written to the movie. No video,
//! dictation history, prompt or post-processing is involved.
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;
use std::time::Duration;

use hyperrust_core::audio::{contains_speech, rms_dbfs, TARGET_RATE};
use hyperrust_core::config::SttSettings;
use hyperrust_core::stt::{self, elevenlabs::ElevenLabsBatch, SttProviderKind, SttRequest};
use hyperrust_core::{session, tr, Error, Result};
use serde::Deserialize;

use crate::state::AppState;

const RATE: usize = TARGET_RATE as usize;

fn timestamp(ms: u64) -> String {
    format!(
        "{:02}:{:02}:{:02},{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

#[derive(Default)]
struct Captions {
    data: String,
    count: usize,
    last_end: u64,
}

impl Captions {
    fn push(&mut self, start: u64, end: u64, text: &str) {
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let start = start.max(self.last_end);
        if text.is_empty() || end <= start {
            return;
        }
        self.count += 1;
        self.last_end = end;
        let _ = write!(
            self.data,
            "{}\r\n{} --> {}\r\n{text}\r\n\r\n",
            self.count,
            timestamp(start),
            timestamp(end)
        );
    }

    fn finish(self) -> Result<String> {
        if self.count == 0 {
            Err(Error::NoSpeech)
        } else {
            Ok(self.data)
        }
    }
}

#[derive(Deserialize)]
struct Transcript {
    words: Vec<Word>,
}

#[derive(Deserialize)]
struct Word {
    text: String,
    start: Option<f64>,
    end: Option<f64>,
}

fn timed_words(body: &[u8], duration: u64) -> Result<String> {
    let transcript: Transcript =
        serde_json::from_slice(body).map_err(|_| Error::InvalidResponse("words".into()))?;
    let mut captions = Captions::default();
    let mut line = String::new();
    let (mut start, mut end) = (0, 0);
    for word in transcript.words {
        let text = word.text.trim();
        if text.is_empty() {
            continue;
        }
        let (Some(a), Some(b)) = (word.start, word.end) else {
            return Err(Error::InvalidResponse("timestamps".into()));
        };
        if a < 0.0 || b < a {
            return Err(Error::InvalidResponse("timestamps".into()));
        }
        let a = (a * 1000.0).round() as u64;
        let b = ((b * 1000.0).round() as u64).min(duration);
        if !line.is_empty()
            && !text.chars().all(|c| ".,!?:;".contains(c))
            && (a > end + 650
                || b > start + 5500
                || line.chars().count() + text.chars().count() > 84)
        {
            captions.push(start, end, &line);
            line.clear();
        }
        if line.is_empty() {
            start = a;
        } else if !text.starts_with(['.', ',', '!', '?', ':', ';']) {
            line.push(' ');
        }
        line.push_str(text);
        end = end.max(b);
    }
    captions.push(start, end, &line);
    captions.finish()
}

// For batch models returning only text, use actual audio offsets. Prefer
// pauses, falling back to the quietest 20 ms frame near the length limit.
fn phrases(pcm: &[i16]) -> Vec<std::ops::Range<usize>> {
    const FRAME: usize = RATE / 50;
    let levels: Vec<_> = pcm.chunks(FRAME).map(rms_dbfs).collect();
    if levels.is_empty() {
        return Vec::new();
    }
    // Match contains_speech's floor without reordering the timeline.
    let mut sorted = levels.clone();
    let (_, floor, _) = sorted.select_nth_unstable_by(levels.len() / 10, f32::total_cmp);
    let threshold = (*floor + 10.0).max(-50.0);
    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    let mut i = 0;
    while i < levels.len() {
        if levels[i] <= threshold {
            i += 1;
            continue;
        }
        let first = i;
        let mut last = i;
        while i < levels.len() && i < first + 400 {
            if levels[i] > threshold {
                last = i;
            }
            i += 1;
            if i - last > 25 {
                break;
            }
        }
        if i == first + 400 && i < levels.len() {
            i = (first + 250..i)
                .min_by(|&a, &b| levels[a].total_cmp(&levels[b]))
                .unwrap()
                + 1;
            last = last.min(i - 1);
        }
        let range = first * FRAME..((last + 1) * FRAME).min(pcm.len());
        if range.len() >= RATE * 3 / 10 {
            ranges.push(range);
        } else if let Some(prev) = ranges.last_mut().filter(|prev| {
            range.start - prev.end < 25 * FRAME && range.end - prev.start <= 10 * RATE
        }) {
            // A forced split can leave a fraction of a word after a quiet frame.
            prev.end = range.end;
        }
    }
    if ranges.len() <= 60 {
        return ranges;
    }
    // Consecutive groups together span >10 s, hence at most 60 in 5 min.
    let mut groups: Vec<std::ops::Range<usize>> = Vec::new();
    for range in ranges {
        if let Some(prev) = groups
            .last_mut()
            .filter(|r| range.end - r.start <= 10 * RATE)
        {
            prev.end = range.end;
        } else {
            groups.push(range);
        }
    }
    groups
}

async fn transcribe(state: &AppState, settings: &SttSettings, pcm: &[i16]) -> Result<String> {
    let provider = settings.provider;
    let (ids, keys) = crate::controller::stt_keys(state, provider);
    let key = keys.first().ok_or(Error::MissingKey(provider.label()))?;
    if !contains_speech(pcm, TARGET_RATE) {
        return Err(Error::NoSpeech);
    }
    if provider == SttProviderKind::ElevenLabs {
        let request = SttRequest {
            pcm,
            model: settings.batch_model(),
            language: settings.language(),
            keyterms: &[],
        };
        for (index, key) in keys.iter().enumerate() {
            if !enabled(state, settings) || state.secrets.get(ids[index]).as_ref() != Some(key) {
                return Err(Error::Cancelled);
            }
            let spec = ElevenLabsBatch::timed(&request, key);
            let (status, body) = stt::execute(&state.http, spec, Duration::from_secs(90)).await?;
            if (200..300).contains(&status) {
                return timed_words(&body, pcm.len() as u64 * 1000 / RATE as u64);
            }
            let err = Error::from_status(status, &String::from_utf8_lossy(&body));
            if !err.key_unusable() || index + 1 == keys.len() {
                return Err(err);
            }
        }
    }
    let mut captions = Captions::default();
    let id = ids[0];
    let clip = |range: Option<std::ops::Range<usize>>| async move {
        let Some(range) = range else { return Ok(None) };
        if !enabled(state, settings) || state.secrets.get(id).as_ref() != Some(key) {
            return Err(Error::Cancelled);
        }
        match session::transcribe_once(&state.http, settings, key, &pcm[range.clone()]).await {
            Ok((text, _)) => Ok(Some((range, text))),
            Err(Error::NoSpeech) => Ok(None),
            Err(e) => Err(e),
        }
    };
    for pair in phrases(pcm).chunks(2) {
        let (a, b) = tokio::try_join!(clip(pair.first().cloned()), clip(pair.get(1).cloned()))?;
        for (range, text) in [a, b].into_iter().flatten() {
            captions.push(
                range.start as u64 * 1000 / RATE as u64,
                range.end as u64 * 1000 / RATE as u64,
                &text,
            );
        }
    }
    captions.finish()
}

fn enabled(state: &AppState, settings: &SttSettings) -> bool {
    let current = state.settings.read().expect("settings lock");
    current.screen_subtitles
        && current.stt.provider == settings.provider
        && current.stt.batch_model() == settings.batch_model()
}

fn write(path: &Path, text: &str) -> std::io::Result<()> {
    let mut file = super::create_output(path)?;
    if let Err(e) = file
        .write_all(text.as_bytes())
        .and_then(|_| file.sync_all())
    {
        let _ = super::discard_file(&file, path);
        return Err(e);
    }
    Ok(())
}

pub(super) async fn save(
    state: &AppState,
    settings: &SttSettings,
    pcm: &[i16],
    video: &Path,
) -> std::result::Result<(), String> {
    if !enabled(state, settings) {
        return Err(tr!("settings changed", "zmieniono ustawienia"));
    }
    let path = video.with_extension("srt");
    if path.exists() {
        return Err(tr!("file already exists", "plik już istnieje"));
    }
    let result =
        tokio::time::timeout(Duration::from_secs(120), transcribe(state, settings, pcm)).await;
    let text = match result {
        Ok(Ok(text)) => text,
        Ok(Err(Error::MissingKey(provider))) => {
            return Err(tr!("no {provider} key", "brak klucza {provider}"))
        }
        Ok(Err(Error::NoSpeech)) => return Err(tr!("no speech", "brak mowy")),
        Ok(Err(Error::Cancelled)) => return Err(tr!("cancelled", "anulowano")),
        Ok(Err(Error::Network(_))) => return Err(tr!("network error", "błąd sieci")),
        Ok(Err(Error::RateLimited { .. })) => return Err(tr!("rate limit", "limit zapytań")),
        Ok(Err(Error::QuotaExceeded { .. })) => return Err(tr!("out of credits", "brak środków")),
        Ok(Err(Error::InvalidResponse(_))) => {
            return Err(tr!("invalid response", "błędna odpowiedź"))
        }
        Err(_) | Ok(Err(Error::Timeout(_))) => return Err(tr!("timeout", "przekroczono czas")),
        Ok(Err(_)) => return Err(tr!("check provider and key", "sprawdź dostawcę i klucz")),
    };
    if !enabled(state, settings) {
        return Err(tr!("settings changed", "zmieniono ustawienia"));
    }
    write(&path, &text).map_err(|_| tr!("write failed", "błąd zapisu"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_timing_keeps_pauses_and_clips_at_the_end_of_the_movie() {
        let body = r#"{"words":[
          {"text":"Tu","start":0.25,"end":0.45},
          {"text":" ","start":0.45,"end":0.5},
          {"text":"klikam.","start":0.5,"end":1.125},
          {"text":"Błąd","start":62.01,"end":63.9},
          {"text":"!","start":63.9,"end":64.2}
        ]}"#;
        assert_eq!(timed_words(body.as_bytes(), 64000).unwrap(),
            "1\r\n00:00:00,250 --> 00:00:01,125\r\nTu klikam.\r\n\r\n2\r\n00:01:02,010 --> 00:01:04,000\r\nBłąd!\r\n\r\n");
        assert!(timed_words(br#"{"words":[]}"#, 1000).is_err());
        assert!(timed_words(br#"{"words":[{"text":"missing"}]}"#, 1000).is_err());
        for (start, end) in [(2.0, 1.8), (-0.1, 0.5)] {
            let body = serde_json::json!({"words":[{"text":"one","start":0,"end":0.4},{"text":"two","start":start,"end":end}]});
            assert!(matches!(timed_words(body.to_string().as_bytes(), 3000), Err(Error::InvalidResponse(_))));
        }
    }

    #[test]
    fn short_tail_after_forced_split_stays_with_its_phrase() {
        let frame = RATE / 50;
        for (quiet, tail) in [(0, 10), (500, 1)] {
            let end = (400 + tail) * frame;
            let mut audio = vec![2000; end];
            audio[399 * frame..400 * frame].fill(quiet);
            audio.resize(end + RATE, 0);
            assert_eq!(phrases(&audio), vec![0..end]);
        }
    }

    #[test]
    fn five_minutes_of_repeated_bursts_have_bounded_cost() {
        let mut audio = vec![0; RATE * 300];
        for interval in audio.chunks_mut(RATE * 6 / 10) {
            interval[..RATE / 10].fill(2000);
        }
        assert!(phrases(&audio).is_empty());
        for interval in audio.chunks_mut(RATE) {
            interval[..RATE / 2].fill(2000);
        }
        let groups = phrases(&audio);
        assert!(!groups.is_empty() && groups.len() <= 60);
        assert!(groups.iter().all(|g| g.len() <= RATE * 10));
        for second in 0..300 {
            assert!(groups.iter().any(|g| g.contains(&(second * RATE))));
        }
    }

    #[test]
    fn punctuation_stays_with_a_full_caption() {
        let line = "a".repeat(84);
        let body = serde_json::json!({"words":[{"text":line,"start":0,"end":5.5},{"text":"!","start":5.5,"end":5.6}]});
        assert!(timed_words(body.to_string().as_bytes(), 6000)
            .unwrap()
            .contains(&format!("{line}!")));
    }

    #[test]
    fn phrase_offsets_ignore_leading_and_intermediate_silence() {
        for background in [0, 300] {
            let mut audio = vec![background; RATE * 5];
            assert!(phrases(&audio).is_empty());
            audio[RATE..2 * RATE].fill(2000);
            audio[3 * RATE..4 * RATE].fill(2000);
            assert_eq!(phrases(&audio), vec![RATE..2 * RATE, 3 * RATE..4 * RATE]);
        }
        let mut continuous = vec![2000; RATE * 18];
        continuous.resize(RATE * 21, 0);
        let spans = phrases(&continuous);
        assert!(spans.iter().all(|r| r.len() <= RATE * 8));
        assert_eq!(
            spans.iter().map(|r| r.len()).sum::<usize>(),
            RATE * 18
        );
    }

    #[test]
    #[ignore = "requires ffprobe"]
    fn ffprobe_reads_caption_offsets() {
        let body = br#"{"words":[{"text":"One","start":0.25,"end":1.125},{"text":"Two","start":2.5,"end":4}]}"#;
        let path = std::env::temp_dir().join(format!("hyperrust-probe-{}.srt", std::process::id()));
        write(&path, &timed_words(body, 4000).unwrap()).unwrap();
        let probe = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "packet=pts_time,duration_time",
                "-of",
                "json",
            ])
            .arg(&path)
            .output()
            .unwrap();
        std::fs::remove_file(path).unwrap();
        let info: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        assert_eq!(info["packets"][0]["pts_time"], "0.250000");
        assert_eq!(info["packets"][0]["duration_time"], "0.875000");
        assert_eq!(info["packets"][1]["pts_time"], "2.500000");
        assert_eq!(info["packets"][1]["duration_time"], "1.500000");
    }

    #[test]
    fn utf8_sidecar_never_replaces_an_existing_file() {
        let dir = std::env::temp_dir();
        let stem = format!("hyperrust-subtitles-{}", std::process::id());
        let (video, file) = super::super::reserve(&dir, &stem).unwrap();
        drop(file);
        let path = video.with_extension("srt");
        let mut captions = Captions::default();
        captions.push(1000, 2000, "Żółty\n\nprzycisk");
        let text = captions.finish().unwrap();
        write(&path, &text).unwrap();
        assert!(write(&path, "other").is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "1\r\n00:00:01,000 --> 00:00:02,000\r\nŻółty przycisk\r\n\r\n"
        );
        assert!(video.exists());
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(video).unwrap();
    }
}
