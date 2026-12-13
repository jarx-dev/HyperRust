//! A local MP4. FFmpeg reads live PCM from the same microphone as
//! dictation. Closing stdin ends the shorter stream and finalizes the MP4.
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use hyperrust_core::{audio::TARGET_RATE, tr};
use tauri::{AppHandle, Manager};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{sleep, timeout};

use crate::controller::CtlMsg;
use crate::overlay::{self, OverlayState};
use crate::state::AppState;

mod subtitles;
#[cfg(any(windows, test))]
mod trail;

#[derive(Debug)]
pub enum Stop {
    TooEarly,
    Failed,
    Save,
    Cancel,
    Microphone,
}

pub struct Session(Option<oneshot::Sender<Stop>>);

impl Session {
    pub fn stop(&mut self, reason: Stop) {
        if let Some(tx) = self.0.take() {
            crate::hotkey::set_recording(false);
            let _ = tx.send(reason);
        }
    }
}

fn encoder() -> Result<PathBuf, String> {
    // Never implicitly search the working directory for an executable.
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("ffmpeg.exe"))
        .find(|path| path.is_file())
        .ok_or_else(|| {
            tr!(
                "Install FFmpeg on PATH and restart HyperRust",
                "Dodaj FFmpeg do PATH i uruchom HyperRust ponownie"
            )
        })
}

fn encode(cmd: &mut Command, output: std::fs::File) {
    cmd.args([
        "-f",
        "s16le",
        "-ar",
        &TARGET_RATE.to_string(),
        "-ac",
        "1",
        "-probesize",
        "32",
        "-analyzeduration",
        "0",
        "-i",
        "pipe:0",
        "-map",
        "0:v:0",
        "-map",
        "1:a:0",
        "-shortest",
        // The default 10 s buffer would keep capturing the desktop after Stop.
        "-shortest_buf_duration",
        "0.25",
        "-abort_on",
        "empty_output_stream",
        "-vf",
        "scale=w='min(iw,1920)':h='min(ih,1080)':force_original_aspect_ratio=decrease:force_divisible_by=2",
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-tune",
        "zerolatency",
        "-crf",
        "23",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-b:a",
        "64k",
        "-g",
        "15",
        "-movflags",
        "+frag_keyframe+empty_moov+default_base_moof",
        "-f",
        "mp4",
        "pipe:1",
    ])
    .stdout(output)
    .stderr(Stdio::piped())
    .stdin(Stdio::piped())
    .kill_on_drop(true);
}

fn reserve(dir: &Path, stem: &str) -> std::io::Result<(PathBuf, std::fs::File)> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("{stem}.mp4"));
    let file = create_output(&path)?;
    Ok((path, file))
}

fn create_output(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES};
        // Keep the file private and prevent renames until capture is over.
        options
            .share_mode(0)
            .access_mode(FILE_GENERIC_WRITE | FILE_READ_ATTRIBUTES | DELETE);
    }
    options.open(path)
}

#[cfg(windows)]
fn discard_file(file: &std::fs::File, _path: &Path) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileDispositionInfo, SetFileInformationByHandle, FILE_DISPOSITION_INFO,
    };
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: the live exclusive handle owns the file and info has the
    // exact layout and size expected by FileDispositionInfo.
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            std::ptr::from_ref(&info).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn discard_file(_: &std::fs::File, path: &Path) -> std::io::Result<()> {
    std::fs::remove_file(path)
}

// FFmpeg reports the first input after opening and probing the desktop,
// before reading pipe:0. Consume diagnostics without persisting any of them.
async fn video_ready(stderr: impl tokio::io::AsyncRead + Unpin) -> bool {
    let mut reader = tokio::io::BufReader::new(stderr);
    let mut line = Vec::new();
    loop {
        line.clear();
        if !matches!(reader.read_until(b'\n', &mut line).await, Ok(1..)) {
            return false;
        }
        if line.starts_with(b"Input #0,") {
            return true;
        }
    }
}

async fn pump(
    mut samples: mpsc::UnboundedReceiver<Vec<i16>>,
    mut pipe: impl tokio::io::AsyncWrite + Unpin,
    subtitles: bool,
) -> Result<Option<Vec<i16>>, Stop> {
    let mut bytes = Vec::new();
    let mut narration = subtitles.then(Vec::new);
    while let Some(pcm) = timeout(Duration::from_secs(5), samples.recv())
        .await
        .map_err(|_| Stop::Microphone)?
    {
        bytes.clear();
        bytes.extend(pcm.iter().flat_map(|s| s.to_le_bytes()));
        if !matches!(
            timeout(Duration::from_secs(5), pipe.write_all(&bytes)).await,
            Ok(Ok(()))
        ) {
            return Err(Stop::Failed);
        }
        if let Some(audio) = &mut narration {
            audio.extend_from_slice(&pcm);
        }
    }
    Ok(narration)
}

pub async fn start(app: &AppHandle) -> Result<Session, String> {
    let state = app.state::<AppState>();
    let settings = state.settings();
    let subtitles = settings.screen_subtitles.then(|| {
        let mut stt = settings.stt;
        stt.dictionary.clear();
        stt
    });
    let busy = state
        .try_begin_dictation()
        .ok_or_else(|| tr!("Update in progress", "Trwa aktualizacja"))?;
    let mut cmd = Command::new(encoder()?);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    cmd.args([
        "-nostdin",
        "-hide_banner",
        "-nostats",
        "-loglevel",
        "info",
        "-probesize",
        "32",
        "-f",
        "gdigrab",
        "-framerate",
        "15",
        "-i",
        "desktop",
    ]);
    let (audio, mut samples) = mpsc::unbounded_channel();
    state
        .recorder
        .start(audio, false)
        .await
        .map_err(|e| tr!("Microphone: {e}", "Mikrofon: {e}"))?;
    let dir = crate::paths::recordings_dir();
    let stem = chrono::Local::now().format("HyperRust-%Y%m%d-%H%M%S-%f").to_string();
    let (path, output) = reserve(&dir, &stem).map_err(|e| {
        state.recorder.stop();
        tr!("Recordings folder: {e}", "Folder nagrań: {e}")
    })?;
    let id = overlay::claim(
        app,
        OverlayState::Processing {
            stage: tr!("Starting screen capture", "Uruchamianie nagrania"),
        },
    );
    let spawned = output.try_clone().and_then(|writer| {
        encode(&mut cmd, writer);
        cmd.spawn()
    });
    drop(cmd);
    let mut child = spawned.map_err(|e| {
        state.recorder.stop();
        let _ = discard_file(&output, &path);
        tr!("FFmpeg: {e}", "FFmpeg: {e}")
    })?;
    let mut diagnostics = child.stderr.take().expect("piped stderr");
    let pipe = child.stdin.take().expect("piped stdin");
    let (tx, mut rx) = oneshot::channel();
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        let startup = tokio::select! {
            biased;
            stop = &mut rx => Err(stop.unwrap_or(Stop::Cancel)),
            ready = timeout(Duration::from_secs(10), video_ready(&mut diagnostics)) =>
                if matches!(ready, Ok(true)) { Ok(()) } else { Err(Stop::Failed) },
        };
        let drain = tokio::spawn(async move {
            let _ = tokio::io::copy(&mut diagnostics, &mut tokio::io::sink()).await;
        });
        // Skip microphone samples queued while FFmpeg was launching.
        while samples.try_recv().is_ok() {}
        let audio = pump(samples, pipe, subtitles.is_some());
        tokio::pin!(audio);
        #[cfg(windows)]
        let mut trail_finished = None;
        let reason = match startup {
            Ok(()) => {
                // Drop the stop sender on every exit, then wait for the trail
                // window and click listener to close before ending the session.
                #[cfg(windows)]
                let (ready, listener) = oneshot::channel();
                #[cfg(windows)]
                let _trail = state.settings().screen_cursor_trail.then(move || trail::start(ready)).map(|(stop, finished)| {
                    trail_finished = Some(finished);
                    stop
                });
                let meter = async {
                    // Await hook installation alongside audio, cancellation and
                    // encoder exit. A failed or slow effect cannot block capture.
                    #[cfg(windows)]
                    let _ = timeout(Duration::from_millis(500), listener).await;
                    overlay::set_for(
                        &app,
                        id,
                        OverlayState::Recording {
                            mode: tr!("Screen + mic · Stop", "Ekran + mikrofon · Stop"),
                            lang: state.settings().ui_language,
                            switchable: false,
                        },
                    );
                    let mut tick = tokio::time::interval(Duration::from_millis(80));
                    loop {
                        tick.tick().await;
                        overlay::level(&app, state.recorder.level());
                    }
                };
                tokio::select! {
                    biased;
                    stop = rx => stop.unwrap_or(Stop::Cancel),
                    _ = child.wait() => Stop::Failed,
                    result = &mut audio => result.err().unwrap_or(Stop::Microphone),
                    _ = sleep(Duration::from_secs(300)) => Stop::Save,
                    _ = meter => unreachable!(),
                }
            }
            Err(Stop::Save) => Stop::TooEarly,
            Err(reason) => reason,
        };
        crate::hotkey::set_recording(false);
        state.recorder.stop();
        let result = match reason {
            Stop::Save => {
                overlay::set_for(
                    &app,
                    id,
                    OverlayState::Processing {
                        stage: tr!("Saving MP4", "Zapisywanie MP4"),
                    },
                );
                // Keep the in-flight write and every queued sample. Dropping
                // the sender above ends the pump and closes stdin at EOF.
                let finish = async {
                    let narration = audio.await.map_err(|_| encode_error())?;
                    let status = child.wait().await.map_err(|_| encode_error())?;
                    if !status.success() {
                        tracing::warn!("Błąd kodowania MP4: {status}");
                        return Err(encode_error());
                    }
                    Ok(narration)
                };
                timeout(Duration::from_secs(15), finish)
                    .await
                    .unwrap_or_else(|_| Err(encode_error()))
            }
            Stop::TooEarly => Err(tr!(
                "Stopped before capture started. No video saved.",
                "Zatrzymano przed rozpoczęciem nagrania. Nie zapisano filmu."
            )),
            Stop::Cancel => Err(String::new()),
            Stop::Microphone => Err(tr!("Microphone disconnected", "Odłączono mikrofon")),
            Stop::Failed => Err(encode_error()),
        };
        drain.abort();
        if result.is_err() {
            // Cancellation must stop desktop capture independently of GDI.
            let _ = child.kill().await;
        }
        #[cfg(windows)]
        if let Some(finished) = trail_finished {
            let _ = finished.await;
        }
        match result {
            Ok(narration) => {
                let show = || std::process::Command::new("explorer.exe")
                    .arg("/select,")
                    .arg(&path)
                    .spawn()
                    .is_ok();
                let subtitles = subtitles.filter(|_| state.settings.read().expect("settings lock").screen_subtitles);
                if let (Some(stt), Some(pcm)) = (subtitles, narration) {
                    // Release the microphone and the dictation shortcut while the
                    // busy guard still prevents an update interrupting the SRT.
                    let _ = state.ctl.send(CtlMsg::SubtitlesStarted);
                    overlay::set_for(&app, id, OverlayState::Processing {
                        stage: tr!("MP4 saved · Creating SRT", "MP4 zapisany · Tworzenie SRT"),
                    });
                    // The exclusive Windows handle keeps the movie and its name
                    // together until its sidecar is complete.
                    let result = subtitles::save(&state, &stt, &pcm, &path).await;
                    drop(output);
                    drop(busy);
                    // Explorer would redirect a concurrent dictation's paste.
                    let idle = state.is_idle(0);
                    let shown = idle && show();
                    let status = match result {
                        Ok(()) if !idle => OverlayState::Done {
                            message: tr!("MP4 and SRT in Recordings", "MP4 i SRT w Recordings"),
                        },
                        Ok(()) if shown => OverlayState::Done {
                            message: tr!("MP4 and SRT saved", "Zapisano MP4 i SRT"),
                        },
                        Ok(()) => OverlayState::Error {
                            message: format!("MP4 + SRT · {}", dir.display()),
                        },
                        Err(message) => {
                            tracing::warn!("Napisy SRT: {message}");
                            OverlayState::Error {
                                message: tr!("MP4 saved · SRT: {message}", "Zapisano MP4 · SRT: {message}"),
                            }
                        },
                    };
                    let _ = state.ctl.send(CtlMsg::SubtitlesFinished(id, status));
                    return;
                }
                drop(output);
                let message = tr!("MP4 saved", "Zapisano MP4");
                let status = if show() {
                    OverlayState::Done { message }
                } else {
                    OverlayState::Error {
                        message: format!("{message} · {}", dir.display()),
                    }
                };
                overlay::set_for(&app, id, status);
            }
            Err(mut message) => {
                // Keep recoverable fragments on a failed save. Only delete
                // our own file on explicit discard or if nothing was written.
                if matches!(reason, Stop::Cancel | Stop::TooEarly) || output.metadata().is_ok_and(|m| m.len() == 0) {
                    if let Err(e) = discard_file(&output, &path) {
                        if e.kind() != std::io::ErrorKind::NotFound {
                            message = tr!("Could not remove MP4: {e}", "Nie udało się usunąć MP4: {e}");
                        }
                    }
                } else {
                    message.push_str(&tr!(" Partial MP4 in Recordings.", " Niepełny MP4 w Recordings."));
                }
                drop(output);
                if message.is_empty() {
                    overlay::hide_for(&app, id);
                } else {
                    overlay::set_for(&app, id, OverlayState::Error { message });
                }
            }
        }
        drop(busy);
        let _ = state.ctl.send(CtlMsg::ScreenFinished);
    });
    Ok(Session(Some(tx)))
}

fn encode_error() -> String {
    tr!(
        "MP4 failed. Check disk space and FFmpeg (gdigrab, libx264, AAC).",
        "Błąd MP4. Sprawdź miejsce na dysku i FFmpeg (gdigrab, libx264, AAC)."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discard_removes_only_the_reserved_recording() {
        let dir = std::env::temp_dir();
        let stem = format!("hyperrust-discard-{}", std::process::id());
        let (path, file) = reserve(&dir, &stem).unwrap();
        assert_eq!(file.metadata().unwrap().len(), 0);
        #[cfg(windows)]
        assert!(std::fs::rename(&path, path.with_extension("moved")).is_err());
        discard_file(&file, &path).unwrap();
        drop(file);
        assert!(!path.exists());
    }

    #[test]
    fn existing_movie_is_never_replaced() {
        let dir = std::env::temp_dir();
        let stem = format!("hyperrust-collision-{}", std::process::id());
        let (path, mut file) = reserve(&dir, &stem).unwrap();
        std::io::Write::write_all(&mut file, b"saved").unwrap();
        drop(file);
        assert!(reserve(&dir, &stem).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"saved");
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn default_recording_keeps_no_transcription_buffer() {
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(vec![1, 2, 3]).unwrap();
        drop(tx);
        assert!(pump(rx, tokio::io::sink(), false).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn save_drains_pending_write_and_last_sample() {
        use tokio::io::AsyncReadExt;
        let (tx, rx) = mpsc::unbounded_channel();
        let (pipe, mut reader) = tokio::io::duplex(1);
        let write = pump(rx, pipe, true);
        tokio::pin!(write);
        tx.send(vec![1, 2]).unwrap();
        assert!(timeout(Duration::from_millis(10), &mut write).await.is_err());
        tx.send(vec![0x1234]).unwrap();
        drop(tx);
        let mut bytes = vec![];
        let (result, received) = tokio::join!(write, reader.read_to_end(&mut bytes));
        assert_eq!(result.unwrap(), Some(vec![1, 2, 0x1234]));
        assert_eq!(received.unwrap(), 6);
        assert_eq!(bytes, [1, 0, 2, 0, 0x34, 0x12]);
    }

    #[tokio::test]
    #[ignore = "requires ffmpeg with libx264 and ffprobe"]
    async fn microphone_eof_finishes_live_video() {
        let (output, file) = reserve(&std::env::temp_dir(), &format!("hyperrust-test-{}", std::process::id())).unwrap();
        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-nostdin",
            "-loglevel",
            "info",
            "-hide_banner",
            "-nostats",
            "-re",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=480x270:rate=15",
        ]);
        encode(&mut cmd, file);
        let mut child = cmd.spawn().unwrap();
        drop(cmd);
        assert!(
            timeout(Duration::from_secs(5), video_ready(child.stderr.as_mut().unwrap()))
                .await
                .unwrap()
        );
        let mut pipe = child.stdin.take().unwrap();
        for i in 0..20 {
            let pcm: Vec<u8> = (0..TARGET_RATE / 10)
                .flat_map(|x| (if (x + i) % 40 < 20 { 1000i16 } else { -1000i16 }).to_le_bytes())
                .collect();
            pipe.write_all(&pcm).await.unwrap();
            sleep(Duration::from_millis(100)).await;
        }
        drop(pipe);
        assert!(timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success());
        let probe = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_name,duration",
                "-of",
                "json",
            ])
            .arg(&output)
            .output()
            .await
            .unwrap();
        std::fs::remove_file(output).unwrap();
        let info: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        let streams = info["streams"].as_array().unwrap();
        assert_eq!(streams[0]["codec_name"], "h264");
        assert_eq!(streams[1]["codec_name"], "aac");
        for stream in streams {
            let seconds = stream["duration"].as_str().unwrap().parse::<f64>().unwrap();
            assert!((1.8..2.3).contains(&seconds), "{info}");
        }
    }
}
