// Stream recording: write upstream audio to disk, optionally splitting into one
// file per track using the ICY StreamTitle, plus the start/stop/is_recording
// commands and the recording-progress event.

use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::Emitter;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufWriter};
use tokio::time::timeout;

use crate::metadata::{IcyDemux, IcyEvent};
use crate::proxy::{open_audio_stream, read_budget, OpenedStream};

// Recording progress pushed to the frontend roughly once per second so the UI
// can show elapsed time and the growing file size.
#[derive(Serialize, Clone)]
struct RecordingProgress {
    seconds: u64,
    bytes: u64,
}

// Emitted when a recording cannot start or dies early. start_recording returns
// as soon as the task is spawned, so without this the UI would keep showing a
// REC indicator for a recording that never wrote a byte.
#[derive(Serialize, Clone)]
struct RecordingError {
    message: String,
}

fn emit_recording_error(app: &tauri::AppHandle, message: impl Into<String>) {
    let message = message.into();
    eprintln!("[rec] {}", message);
    let _ = app.emit("recording-error", RecordingError { message });
}

// Tracks the currently active recording. The stop flag is shared with the
// recording task: setting it to true (via stop_recording or natural stream
// end) terminates the write loop. `is_recording` treats a set flag as "done".
#[derive(Default)]
pub(crate) struct RecordingState {
    stop: Mutex<Option<Arc<AtomicBool>>>,
}

// File extensions a recording may be written to. The frontend picks one from
// the codec; anything else (.exe, .lnk, .bat, a startup script …) is refused so
// a compromised webview cannot use "record" as an arbitrary-file-write
// primitive with attacker-chosen stream bytes.
const RECORDING_EXTENSIONS: [&str; 4] = ["mp3", "aac", "ogg", "flac"];

fn validate_record_path(path: &str) -> Result<(), String> {
    let p = std::path::Path::new(path);
    if !p.is_absolute() {
        return Err("recording path must be absolute".into());
    }
    let ok = p
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| RECORDING_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false);
    if ok {
        Ok(())
    } else {
        Err("recordings must use an audio file extension (mp3, aac, ogg, flac)".into())
    }
}

// Replace characters that are invalid in file names (Windows-safe) and clamp
// the length so a long track title cannot produce an unusable path.
fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.').trim();
    if trimmed.is_empty() {
        "track".to_string()
    } else {
        trimmed.chars().take(120).collect()
    }
}

// Build the path for one recording segment, derived from the base path the user
// chose. The first (pre-metadata) segment has no title. Example:
//   base "C:\rec\Jazz.mp3", index 2, title "Artist - Song"
//   -> "C:\rec\Jazz - 02 - Artist - Song.mp3"
fn segment_path(base: &std::path::Path, index: usize, title: Option<&str>) -> std::path::PathBuf {
    let dir = base.parent().unwrap_or_else(|| std::path::Path::new("."));
    let stem = base.file_stem().and_then(|s| s.to_str()).unwrap_or("rec");
    let ext = base.extension().and_then(|s| s.to_str()).unwrap_or("mp3");
    let name = match title {
        Some(t) => format!("{} - {:02} - {}.{}", stem, index, sanitize_filename(t), ext),
        None => format!("{} - {:02}.{}", stem, index, ext),
    };
    dir.join(name)
}

// How often a dropped connection is reopened before the recording is closed.
// The count starts over once a connection delivers audio again.
const MAX_RECONNECTS: u32 = 5;
const RECONNECT_DELAY: Duration = Duration::from_secs(2);

// Why one upstream connection stopped feeding the recording.
enum LegEnd {
    // The user pressed stop.
    Stopped,
    // A body of known length was read to its end; reopening would repeat it.
    Finished,
    // The connection failed or was lost: worth another attempt.
    Dropped(String),
    // Retrying cannot help (disk error, unsupported stream).
    Failed(String),
}

// The output side of a recording. Outlives a single connection, so a reconnect
// continues the same file.
struct Recorder {
    base: PathBuf,
    file: Option<BufWriter<tokio::fs::File>>,
    index: usize,
    last_title: String,
    started: Instant,
    last_sec: u64,
    total: u64,
}

impl Recorder {
    fn new(base: PathBuf) -> Self {
        Recorder {
            base,
            file: None,
            index: 1,
            last_title: String::new(),
            started: Instant::now(),
            last_sec: u64::MAX,
            total: 0,
        }
    }

    // Close the current file, if any, and continue in `path`.
    async fn open(&mut self, path: &Path) -> Result<(), String> {
        self.flush().await?;
        // Buffered so each network chunk (often much smaller than the 16 KiB
        // scratch buffer) doesn't turn into its own dispatch to tokio's blocking
        // file-IO thread pool; writes now coalesce into 64 KiB flushes.
        let file = tokio::fs::File::create(path)
            .await
            .map_err(|e| format!("Cannot create {}: {}", path.display(), e))?;
        self.file = Some(BufWriter::with_capacity(64 * 1024, file));
        Ok(())
    }

    async fn write(&mut self, data: &[u8], on_progress: ProgressFn<'_>) -> Result<(), String> {
        if let Some(file) = self.file.as_mut() {
            file.write_all(data)
                .await
                .map_err(|e| format!("Write failed: {}", e))?;
        }
        self.total += data.len() as u64;
        // Report at most once per elapsed second.
        let secs = self.started.elapsed().as_secs();
        if secs != self.last_sec {
            self.last_sec = secs;
            on_progress(secs, self.total);
        }
        Ok(())
    }

    async fn flush(&mut self) -> Result<(), String> {
        match self.file.as_mut() {
            Some(file) => file
                .flush()
                .await
                .map_err(|e| format!("Write failed: {}", e)),
            None => Ok(()),
        }
    }
}

// Called with (elapsed seconds, bytes written).
type ProgressFn<'a> = &'a (dyn Fn(u64, u64) + Send + Sync);

// Whether a response is an HLS manifest: a text playlist of short segments
// rather than audio, so its bytes must not be saved as a recording.
fn is_hls_manifest(content_type: &str, head: &[u8]) -> bool {
    let head = head.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(head);
    content_type.to_ascii_lowercase().contains("mpegurl") || head.starts_with(b"#EXTM3U")
}

// Record from one upstream connection until it ends. With `split` and ICY
// metadata, a new file is started each time the StreamTitle changes; the
// interleaved metadata blocks are consumed here and never written to disk.
async fn record_connection(
    rec: &mut Recorder,
    url: &str,
    split: bool,
    stop: &AtomicBool,
    on_progress: ProgressFn<'_>,
) -> LegEnd {
    // The insecure-TLS flag is surfaced only on the playback path, not while
    // recording, so it is ignored here.
    let OpenedStream {
        mut reader,
        content_type,
        metaint,
        finite,
        ..
    } = match open_audio_stream(url, 0, false, split).await {
        Ok(opened) => opened,
        Err(e) => return LegEnd::Dropped(format!("Cannot open stream: {}", e)),
    };

    let is_hls = match timeout(read_budget(false), reader.fill_buf()).await {
        Ok(Ok(head)) => is_hls_manifest(&content_type, head),
        Ok(Err(e)) => return LegEnd::Dropped(format!("Stream read failed: {}", e)),
        Err(_) => return LegEnd::Dropped("Stream produced no data".into()),
    };
    if is_hls {
        return LegEnd::Failed("HLS streams cannot be recorded".into());
    }

    // No ICY metadata available: fall back to a single continuous file.
    let metaint = metaint.filter(|_| split);
    if rec.file.is_none() {
        let path = if metaint.is_some() {
            segment_path(&rec.base, rec.index, None)
        } else {
            rec.base.clone()
        };
        if let Err(e) = rec.open(&path).await {
            return LegEnd::Failed(e);
        }
    }

    let mut demux = metaint.map(IcyDemux::new);
    let mut buf = vec![0u8; 16384];
    let mut started = false;
    loop {
        if stop.load(Ordering::Relaxed) {
            return LegEnd::Stopped;
        }
        let step = async {
            match demux.as_mut() {
                Some(demux) => demux.pull(&mut reader, &mut buf).await,
                None => reader.read(&mut buf).await.map(|n| match n {
                    0 => IcyEvent::End,
                    n => IcyEvent::Audio(n),
                }),
            }
        };
        // Guards against a stalled connection; the budget widens once bytes
        // land, since from then on a slow disk can hold up the loop too.
        let event = match timeout(read_budget(started), step).await {
            Ok(Ok(event)) => event,
            Ok(Err(e)) => return LegEnd::Dropped(format!("Stream read failed: {}", e)),
            Err(_) => return LegEnd::Dropped("Stream stalled".into()),
        };
        match event {
            IcyEvent::Audio(n) => {
                started = true;
                if let Err(e) = rec.write(&buf[..n], on_progress).await {
                    return LegEnd::Failed(e);
                }
            }
            // A reconnect repeats the current title; only a new one starts a file.
            IcyEvent::Title(Some(title)) if title != rec.last_title => {
                rec.index += 1;
                let path = segment_path(&rec.base, rec.index, Some(&title));
                rec.last_title = title;
                if let Err(e) = rec.open(&path).await {
                    return LegEnd::Failed(e);
                }
            }
            IcyEvent::Title(_) => {}
            IcyEvent::End if finite => return LegEnd::Finished,
            IcyEvent::End => return LegEnd::Dropped("Stream ended".into()),
        }
    }
}

// Sleep for `delay`, giving up early (false) when the user stops recording.
async fn wait_unless_stopped(delay: Duration, stop: &AtomicBool) -> bool {
    let until = Instant::now() + delay;
    while Instant::now() < until {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100).min(delay)).await;
    }
    !stop.load(Ordering::Relaxed)
}

// Record `url` until the user stops, the stream ends for good, or an error.
// Dropped connections are reopened and continue the same recording.
async fn record(
    url: &str,
    base: PathBuf,
    split: bool,
    stop: &AtomicBool,
    retry_delay: Duration,
    on_progress: ProgressFn<'_>,
) -> Result<(), String> {
    let mut rec = Recorder::new(base);
    let mut failures = 0u32;
    let result = loop {
        let before = rec.total;
        match record_connection(&mut rec, url, split, stop, on_progress).await {
            LegEnd::Stopped | LegEnd::Finished => break Ok(()),
            LegEnd::Failed(message) => break Err(message),
            LegEnd::Dropped(reason) => {
                // Never got any audio: report it instead of retrying.
                if rec.total == 0 {
                    break Err(reason);
                }
                if rec.total > before {
                    failures = 0;
                }
                if failures >= MAX_RECONNECTS {
                    break Ok(());
                }
                failures += 1;
                eprintln!("[rec] {}; reconnecting ({})", reason, failures);
                if !wait_unless_stopped(retry_delay, stop).await {
                    break Ok(());
                }
            }
        }
    };
    let flushed = rec.flush().await;
    result?;
    flushed?;
    if rec.total == 0 {
        return Err("Stream produced no data".into());
    }
    Ok(())
}

// The recording task: runs the recording and tells the frontend how it went.
async fn record_stream(
    app: tauri::AppHandle,
    url: String,
    path: String,
    stop: Arc<AtomicBool>,
    split: bool,
) {
    let on_progress = |seconds: u64, bytes: u64| {
        let _ = app.emit("recording-progress", RecordingProgress { seconds, bytes });
    };
    let result = record(
        &url,
        PathBuf::from(path),
        split,
        &stop,
        RECONNECT_DELAY,
        &on_progress,
    )
    .await;
    // Mark the recording as finished so is_recording() reports false.
    let stopped_by_user = stop.swap(true, Ordering::Relaxed);
    match result {
        Err(message) => emit_recording_error(&app, message),
        // Ended by itself: without this event the REC indicator would stay on.
        Ok(()) if !stopped_by_user => {
            let _ = app.emit("recording-ended", ());
        }
        Ok(()) => {}
    }
}

#[tauri::command]
pub(crate) fn start_recording(
    app: tauri::AppHandle,
    state: tauri::State<'_, RecordingState>,
    url: String,
    path: String,
    split: bool,
) -> Result<(), String> {
    validate_record_path(&path)?;
    let mut guard = state.stop.lock().map_err(|_| "lock poisoned")?;
    if let Some(flag) = guard.as_ref() {
        if !flag.load(Ordering::Relaxed) {
            return Err("already recording".into());
        }
    }
    let flag = Arc::new(AtomicBool::new(false));
    *guard = Some(flag.clone());
    tauri::async_runtime::spawn(record_stream(app, url, path, flag, split));
    Ok(())
}

#[tauri::command]
pub(crate) fn stop_recording(state: tauri::State<'_, RecordingState>) {
    if let Ok(mut guard) = state.stop.lock() {
        if let Some(flag) = guard.take() {
            flag.store(true, Ordering::Relaxed);
        }
    }
}

#[tauri::command]
pub(crate) fn is_recording(state: tauri::State<'_, RecordingState>) -> bool {
    state
        .stop
        .lock()
        .map(|g| {
            g.as_ref()
                .map(|f| !f.load(Ordering::Relaxed))
                .unwrap_or(false)
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Serve the canned responses one connection at a time, record from them,
    // and return the result with the contents of the recorded file.
    fn record_canned(
        name: &str,
        responses: Vec<&'static str>,
    ) -> (Result<(), String>, Option<String>) {
        let path = std::env::temp_dir().join(format!("ir-{}-{}.mp3", std::process::id(), name));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/live", listener.local_addr().unwrap());
            tokio::spawn(async move {
                for response in responses {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut request = [0u8; 2048];
                    let _ = socket.read(&mut request).await;
                    let _ = socket.write_all(response.as_bytes()).await;
                }
            });
            let stop = AtomicBool::new(false);
            let delay = Duration::from_millis(1);
            record(&url, path.clone(), false, &stop, delay, &|_, _| {}).await
        });
        let content = std::fs::read_to_string(&path).ok();
        let _ = std::fs::remove_file(&path);
        (result, content)
    }

    #[test]
    fn a_dropped_recording_reconnects_into_the_same_file() {
        let (result, content) = record_canned(
            "reconnect",
            vec![
                "HTTP/1.0 200 OK\r\nContent-Type: audio/mpeg\r\n\r\nAAAA",
                "HTTP/1.0 200 OK\r\nContent-Length: 4\r\n\r\nBBBB",
            ],
        );
        assert_eq!(result, Ok(()));
        assert_eq!(content.as_deref(), Some("AAAABBBB"));
    }

    #[test]
    fn hls_and_error_responses_are_not_recorded() {
        let (result, content) = record_canned(
            "hls",
            vec!["HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\n\r\n#EXTM3U\nseg1.ts\n"],
        );
        assert_eq!(result, Err("HLS streams cannot be recorded".to_string()));
        assert_eq!(content, None);
        let (result, content) =
            record_canned("404", vec!["HTTP/1.0 404 Not Found\r\n\r\n<html></html>"]);
        assert!(result.is_err());
        assert_eq!(content, None);
    }

    #[test]
    fn record_path_needs_an_absolute_audio_path() {
        #[cfg(windows)]
        let (abs, other) = ("C:\\rec\\a.mp3", "C:\\rec\\a.exe");
        #[cfg(not(windows))]
        let (abs, other) = ("/tmp/rec/a.mp3", "/tmp/rec/a.exe");
        assert!(validate_record_path(abs).is_ok());
        assert!(validate_record_path(&abs.to_uppercase()).is_ok());
        assert!(validate_record_path(other).is_err());
        assert!(validate_record_path("a.mp3").is_err());
        assert!(validate_record_path("../a.mp3").is_err());
        assert!(validate_record_path("").is_err());
    }

    #[test]
    fn sanitize_filename_strips_invalid_chars() {
        assert_eq!(sanitize_filename("AC/DC: Back?"), "AC_DC_ Back_");
        assert_eq!(sanitize_filename("   "), "track");
        assert_eq!(sanitize_filename("..."), "track");
    }

    #[test]
    fn segment_path_with_and_without_title() {
        // Forward slashes are accepted as separators on both Windows and Unix.
        let base = std::path::Path::new("rec/Jazz.mp3");
        let p1 = segment_path(base, 1, None);
        assert_eq!(p1.file_name().unwrap().to_str().unwrap(), "Jazz - 01.mp3");
        let p2 = segment_path(base, 2, Some("Artist - Song"));
        assert_eq!(
            p2.file_name().unwrap().to_str().unwrap(),
            "Jazz - 02 - Artist - Song.mp3"
        );
    }
}
