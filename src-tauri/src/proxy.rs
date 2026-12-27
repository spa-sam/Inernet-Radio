// Local CORS audio proxy: resolves redirects/playlists, opens the upstream
// stream, strips ICY metadata blocks while forwarding clean audio to the
// <audio> element, and emits live track titles to the frontend.

use serde::Serialize;
use std::time::Duration;
use tauri::Emitter;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;

use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::{MediaSourceStream, ReadOnlySource};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

use crate::metadata::{parse_url, IcyDemux, IcyEvent, LiveMetadata};

// Output format for the PCM path: fixed 48 kHz stereo f32 little-endian, so the
// frontend AudioWorklet always sees one rate/layout regardless of the source.
const PCM_OUT_RATE: u32 = 48_000;

// Stall detection for an upstream that keeps the socket open but stops sending:
// it produces no bytes and no error, so an unbounded copy loop would wait
// forever (the <audio> element only reports `waiting`, never `error`, so the
// frontend's auto-reconnect is never triggered).
//
// Two separate budgets, because the read loop is NOT a pure upstream observer:
// it blocks in write_all() while the consumer catches up (the webview buffers
// tens of seconds of audio, and the decoder channel is bounded). That
// backpressure propagates to the upstream via the TCP window, so on a perfectly
// healthy stream the gap between two successful reads is routinely far longer
// than the stream's bitrate would suggest. A short budget here therefore kills
// live connections — which it did: every drop restarted playback, wiping the
// track title before the next ICY metadata block could arrive.
//
// FIRST_BYTE covers the handshake, where the consumer has not begun draining
// yet and a silent server means a dead stream. STALL is deliberately generous
// so only a genuinely dead connection trips it.
const UPSTREAM_FIRST_BYTE_TIMEOUT: Duration = Duration::from_secs(12);
const UPSTREAM_STALL_TIMEOUT: Duration = Duration::from_secs(120);

// The budget for the next read: tight until the stream has proven itself, then
// generous for the rest of the connection. Shared with the recording path,
// where an on-access virus scanner can stall the file write in the same way.
pub(crate) fn read_budget(started: bool) -> Duration {
    if started {
        UPSTREAM_STALL_TIMEOUT
    } else {
        UPSTREAM_FIRST_BYTE_TIMEOUT
    }
}

// Local proxy server state: the bound port and a per-launch access token.
// The token is required on every /stream request so that only this app's
// frontend (which fetched it via get_proxy_port) can drive the proxy — other
// local processes cannot use it as an open relay to internal hosts.
pub(crate) struct ProxyState {
    pub(crate) port: u16,
    pub(crate) token: String,
}

// Returned to the frontend so it can build authorized proxy URLs.
#[derive(Serialize, Clone)]
pub(crate) struct ProxyInfo {
    pub(crate) port: u16,
    pub(crate) token: String,
}

// Generate a 128-bit hex token straight from the OS CSPRNG. (This used to be
// derived from two std RandomState hashers, which share one thread-local seed
// and so were neither independent nor documented as cryptographic.)
fn random_token() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("OS random source unavailable");
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

// Longest HTTP status / header line accepted from an upstream (or from the
// local client), and the most header lines. `read_line` alone has no bound, so
// a hostile server could stream an endless "header" and grow memory until the
// handshake timeout fires.
const MAX_HEADER_LINE: usize = 16 * 1024;
const MAX_HEADER_LINES: usize = 100;

// read_line with an upper bound on the line length.
async fn read_line_limited<R>(reader: &mut R, buf: &mut String) -> std::io::Result<usize>
where
    R: AsyncBufRead + Unpin,
{
    let n = (&mut *reader)
        .take(MAX_HEADER_LINE as u64)
        .read_line(buf)
        .await?;
    if n >= MAX_HEADER_LINE && !buf.ends_with('\n') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "header line too long",
        ));
    }
    Ok(n)
}

// Whether `host` is an address a *redirect* (or a playlist entry) must not lead
// to: loopback, unspecified, link-local (which includes the 169.254.169.254
// cloud-metadata address) and IPv6 equivalents. A station URL the user chose
// may well be on their LAN, but a remote server bouncing us to a local service
// is an SSRF attempt. Hostnames whose last label is not alphabetic are also
// refused: the system resolver reads `2130706433` or `0x7f.1` as 127.0.0.1.
fn is_forbidden_redirect_host(host: &str) -> bool {
    use std::net::IpAddr;
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() || host.starts_with('[') {
        return true;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => {
                v4.is_loopback() || v4.is_unspecified() || v4.is_link_local() || v4.is_broadcast()
            }
            IpAddr::V6(v6) => {
                v6.is_loopback() || v6.is_unspecified() || (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        };
    }
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    // A real hostname ends in a label with at least one letter ("com", "fm").
    !host
        .rsplit('.')
        .next()
        .map(|last| last.chars().any(|c| c.is_ascii_alphabetic()))
        .unwrap_or(false)
}

// A boxed async stream — either a plain TCP or a TLS connection.
pub(crate) trait AsyncStream:
    tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send
{
}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> AsyncStream for T {}

// Send the proxy response headers to the audio client (CORS-enabled)
async fn write_proxy_headers(client: &mut TcpStream, content_type: &str) -> std::io::Result<()> {
    let headers = format!(
        "HTTP/1.1 200 OK\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Access-Control-Allow-Headers: *\r\n\
         Access-Control-Allow-Methods: GET, OPTIONS\r\n\
         Content-Type: {}\r\n\
         Cache-Control: no-cache\r\n\
         Connection: close\r\n\
         \r\n",
        content_type
    );
    client.write_all(headers.as_bytes()).await
}

// Whether an I/O error is just the client closing the connection
// (e.g. the user switched stations) rather than a real failure.
fn is_disconnect(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::UnexpectedEof
    )
}

// Parse the numeric status code from an HTTP/ICY status line
fn parse_status_code(status_line: &str) -> u16 {
    status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(200)
}

// Resolve a redirect Location (absolute or relative) against the base URL
fn resolve_location(base: &str, location: &str) -> String {
    if location.starts_with("http://") || location.starts_with("https://") {
        return location.to_string();
    }
    if let Some((host, port, _, is_ssl)) = parse_url(base) {
        let scheme = if is_ssl { "https" } else { "http" };
        let default_port = if is_ssl { 443 } else { 80 };
        let port_part = if port == default_port {
            String::new()
        } else {
            format!(":{}", port)
        };
        if location.starts_with('/') {
            format!("{}://{}{}{}", scheme, host, port_part, location)
        } else {
            format!("{}://{}{}/{}", scheme, host, port_part, location)
        }
    } else {
        location.to_string()
    }
}

// Detect a .pls / .m3u playlist response (HLS .m3u8 is excluded — not playable)
fn is_playlist(content_type: &str, url: &str) -> bool {
    let ct = content_type.to_lowercase();
    let path = url.split(['?', '#']).next().unwrap_or(url).to_lowercase();
    if path.ends_with(".m3u8") {
        return false;
    }
    path.ends_with(".pls")
        || path.ends_with(".m3u")
        || ct.contains("scpls")
        || ct.contains("pls+xml")
        || ct.contains("x-mpegurl")
        || ct.contains("audio/mpegurl")
}

// Extract the first real stream URL from a .pls / .m3u playlist body
fn first_stream_url(body: &str) -> Option<String> {
    for raw in body.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        // PLS entry: FileN=http://...
        if let Some(eq) = line.find('=') {
            let (key, value) = line.split_at(eq);
            if key.trim().to_lowercase().starts_with("file") {
                let value = value[1..].trim();
                if value.starts_with("http") && !value.to_lowercase().ends_with(".m3u8") {
                    return Some(value.to_string());
                }
            }
        }
        // M3U entry: a bare URL line
        if (line.starts_with("http://") || line.starts_with("https://"))
            && !line.to_lowercase().ends_with(".m3u8")
        {
            return Some(line.to_string());
        }
    }
    None
}

// Establish a TLS stream, validating the certificate first. Many radio servers
// have expired or hostname-mismatched certificates, so on a validation failure
// we retry once with validation disabled. The failed handshake consumes the
// socket, so a fresh TCP connection is opened for the fallback. The relaxation
// is logged, and strict validation is still enforced for well-behaved servers.
// Returns the stream plus a flag that is true when the certificate could not be
// validated and the insecure fallback was used (surfaced to the UI as an
// "unverified connection" warning).
async fn connect_tls(
    addr: &str,
    host: &str,
) -> Result<(Box<dyn AsyncStream>, bool), Box<dyn std::error::Error + Send + Sync>> {
    let tcp = timeout(Duration::from_secs(8), TcpStream::connect(addr)).await??;
    let strict = tokio_native_tls::TlsConnector::from(native_tls::TlsConnector::new()?);
    match timeout(Duration::from_secs(8), strict.connect(host, tcp)).await? {
        Ok(tls) => Ok((Box::new(tls), false)),
        Err(e) => {
            eprintln!(
                "[tls] certificate validation failed for {} ({}); retrying without validation",
                host, e
            );
            let tcp = timeout(Duration::from_secs(8), TcpStream::connect(addr)).await??;
            let insecure = native_tls::TlsConnector::builder()
                .danger_accept_invalid_certs(true)
                .danger_accept_invalid_hostnames(true)
                .build()?;
            let insecure = tokio_native_tls::TlsConnector::from(insecure);
            let tls = timeout(Duration::from_secs(8), insecure.connect(host, tcp)).await??;
            Ok((Box::new(tls), true))
        }
    }
}

// What open_audio_stream hands back.
pub(crate) struct OpenedStream {
    // Positioned at the start of the audio body.
    pub(crate) reader: BufReader<Box<dyn AsyncStream>>,
    pub(crate) content_type: String,
    // Bytes of audio between ICY metadata blocks, when `want_meta` is set and
    // the server supports it.
    pub(crate) metaint: Option<usize>,
    // True when any TLS hop fell back to skipping certificate validation.
    pub(crate) insecure: bool,
    // True when the server announced a Content-Length: the body is a file with
    // an end, not a live stream.
    pub(crate) finite: bool,
}

// Open an audio stream, following HTTP redirects and resolving playlists.
pub(crate) async fn open_audio_stream(
    url: &str,
    hops: u8,
    raw: bool,
    want_meta: bool,
) -> Result<OpenedStream, Box<dyn std::error::Error + Send + Sync>> {
    if hops >= 5 {
        return Err("too many redirects".into());
    }

    let (host, port, path, is_ssl) = parse_url(url).ok_or("invalid url")?;
    // The first hop is the station URL the user chose (LAN streams are fine);
    // every later hop was handed to us by a remote server.
    if hops > 0 && is_forbidden_redirect_host(&host) {
        return Err("redirect to a local address is not allowed".into());
    }
    let addr = format!("{}:{}", host, port);

    // `insecure` is set when this hop's TLS handshake skipped cert validation;
    // it is OR-ed with any inner hop so a redirect chain reports the warning if
    // any link in it was unverified.
    let (mut stream, insecure): (Box<dyn AsyncStream>, bool) = if is_ssl {
        connect_tls(&addr, &host).await?
    } else {
        let tcp = timeout(Duration::from_secs(8), TcpStream::connect(&addr)).await??;
        (Box::new(tcp), false)
    };

    // Optionally ask for ICY metadata. When requested, the interleaved metadata
    // blocks are stripped back out by pipe_with_icy before the bytes reach the
    // <audio> element, so playback stays clean while we read the track title.
    let request = if want_meta {
        format!(
            "GET {} HTTP/1.0\r\n\
             Host: {}\r\n\
             User-Agent: Mozilla/5.0 TauriRadio/1.0\r\n\
             Icy-MetaData: 1\r\n\
             Connection: close\r\n\
             \r\n",
            path, host
        )
    } else {
        format!(
            "GET {} HTTP/1.0\r\n\
             Host: {}\r\n\
             User-Agent: Mozilla/5.0 TauriRadio/1.0\r\n\
             Connection: close\r\n\
             \r\n",
            path, host
        )
    };
    stream.write_all(request.as_bytes()).await?;

    let mut reader = BufReader::new(stream);

    // Read the status line and headers, bounded by a timeout
    let headers = timeout(Duration::from_secs(8), async {
        let mut status_line = String::new();
        read_line_limited(&mut reader, &mut status_line).await?;
        let status = parse_status_code(&status_line);

        let mut content_type = String::new();
        let mut location = String::new();
        let mut metaint: Option<usize> = None;
        let mut finite = false;
        for _ in 0..MAX_HEADER_LINES {
            let mut line = String::new();
            if read_line_limited(&mut reader, &mut line).await? == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                break;
            }
            if let Some(idx) = trimmed.find(':') {
                let name = trimmed[..idx].to_lowercase();
                let value = trimmed[idx + 1..].trim();
                match name.as_str() {
                    "content-type" => content_type = value.to_string(),
                    "location" => location = value.to_string(),
                    "content-length" => finite = value.parse::<u64>().is_ok(),
                    // Bounded: an absurd metaint means the demuxer would count
                    // toward a boundary it never reaches, so no track title
                    // would ever appear. Treat such a stream as plain audio.
                    "icy-metaint" => metaint = crate::metadata::parse_metaint(value),
                    _ => {}
                }
            }
        }
        Ok::<_, std::io::Error>((status, content_type, location, metaint, finite))
    })
    .await
    .map_err(|_| "timeout reading response headers")??;
    let (status, content_type, location, metaint, finite) = headers;

    // Follow HTTP redirects
    if (300..400).contains(&status) && !location.is_empty() {
        let next = resolve_location(url, &location);
        let mut inner = Box::pin(open_audio_stream(&next, hops + 1, raw, want_meta)).await?;
        inner.insecure |= insecure;
        return Ok(inner);
    }

    // Anything else but a success carries an error page, not audio. Passing it
    // on would hand HTML to the player (or write it into a recording).
    if !(200..300).contains(&status) {
        return Err(format!("server returned HTTP {}", status).into());
    }

    // Resolve .pls / .m3u playlists to the underlying stream URL.
    // Skipped in raw mode so HLS manifests reach hls.js untouched.
    if !raw && is_playlist(&content_type, url) {
        let body = timeout(Duration::from_secs(5), async {
            let mut buf = vec![0u8; 8192];
            let n = reader.read(&mut buf).await?;
            buf.truncate(n);
            Ok::<_, std::io::Error>(buf)
        })
        .await
        .map_err(|_| "timeout reading playlist")??;

        let body_text = String::from_utf8_lossy(&body);
        let stream_url = first_stream_url(&body_text).ok_or("playlist has no stream url")?;
        let mut inner = Box::pin(open_audio_stream(&stream_url, hops + 1, raw, want_meta)).await?;
        inner.insecure |= insecure;
        return Ok(inner);
    }

    let content_type = if content_type.is_empty() {
        String::from("audio/mpeg")
    } else {
        content_type
    };
    Ok(OpenedStream {
        reader,
        content_type,
        metaint,
        insecure,
        finite,
    })
}

// Copy an ICY stream to the client while stripping the interleaved metadata
// blocks and emitting the parsed track title to the frontend. Audio bytes are
// forwarded verbatim; only the metadata segments (one length byte + payload
// every `metaint` bytes) are consumed here so the <audio> element sees clean
// audio. Returns when the stream ends or the client disconnects.
async fn pipe_with_icy<R, W>(
    mut reader: R,
    mut writer: W,
    metaint: usize,
    app: tauri::AppHandle,
    url: String,
) -> std::io::Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; 16384];
    let mut demux = IcyDemux::new(metaint);
    let mut started = false;
    loop {
        // A stalled upstream must end the stream rather than hang: the client
        // then sees the connection close and reconnects. The budget widens once
        // audio is flowing, because from then on this loop spends most of its
        // time in write_all() waiting for the player, not on the upstream.
        let event = match timeout(read_budget(started), demux.pull(&mut reader, &mut buf)).await {
            Ok(r) => r?,
            Err(_) => {
                eprintln!("[proxy] upstream stalled for {}", url);
                break;
            }
        };
        match event {
            IcyEvent::Audio(n) => {
                started = true;
                writer.write_all(&buf[..n]).await?
            }
            IcyEvent::Title(Some(title)) => {
                let _ = app.emit(
                    "stream-metadata",
                    LiveMetadata {
                        url: url.clone(),
                        title,
                    },
                );
            }
            IcyEvent::Title(None) => {}
            IcyEvent::End => break,
        }
    }
    Ok(())
}

// Copy a non-ICY upstream to the client, bounded by the stall timeout. Replaces
// a plain tokio::io::copy, which would wait indefinitely on a silent server.
async fn pipe_plain<R, W>(mut reader: R, mut writer: W, url: &str) -> std::io::Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; 16384];
    let mut started = false;
    loop {
        match timeout(read_budget(started), reader.read(&mut buf)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => {
                started = true;
                writer.write_all(&buf[..n]).await?
            }
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                eprintln!("[proxy] upstream stalled for {}", url);
                break;
            }
        }
    }
    Ok(())
}

// A blocking std::io::Read backed by an async mpsc of byte chunks. Lets the
// synchronous symphonia decoder pull from the async network reader: the reader
// task pushes chunks; this Read blocks on `blocking_recv` (run inside
// spawn_blocking, never on an async worker). Wrapped in a Mutex so the type is
// Sync, as symphonia's MediaSource requires.
struct ChannelReader {
    inner: std::sync::Mutex<ChannelReaderInner>,
}
struct ChannelReaderInner {
    rx: mpsc::Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
}
impl ChannelReader {
    fn new(rx: mpsc::Receiver<Vec<u8>>) -> Self {
        ChannelReader {
            inner: std::sync::Mutex::new(ChannelReaderInner {
                rx,
                buf: Vec::new(),
                pos: 0,
            }),
        }
    }
}
impl std::io::Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let mut g = self.inner.lock().unwrap();
        loop {
            if g.pos < g.buf.len() {
                let start = g.pos;
                let n = (g.buf.len() - start).min(out.len());
                out[..n].copy_from_slice(&g.buf[start..start + n]);
                g.pos += n;
                return Ok(n);
            }
            match g.rx.blocking_recv() {
                Some(chunk) => {
                    g.buf = chunk;
                    g.pos = 0;
                }
                None => return Ok(0), // upstream ended
            }
        }
    }
}

// Map an upstream Content-Type to a container/codec extension hint for symphonia.
fn ext_from_content_type(ct: &str) -> Option<&'static str> {
    let c = ct.to_lowercase();
    if c.contains("mpeg") || c.contains("mp3") {
        Some("mp3")
    } else if c.contains("aac") || c.contains("aacp") {
        Some("aac")
    } else if c.contains("mp4") || c.contains("m4a") {
        Some("mp4")
    } else if c.contains("ogg") || c.contains("opus") || c.contains("vorbis") {
        Some("ogg")
    } else if c.contains("flac") {
        Some("flac")
    } else if c.contains("wav") {
        Some("wav")
    } else {
        None
    }
}

// Stateful linear resampler: interleaved stereo f32 at `in_rate` -> 48 kHz.
// Keeps the last input frame and fractional phase across calls so packet
// boundaries don't click. 48 kHz input passes through untouched.
struct Resampler {
    in_rate: u32,
    frac: f64,
    prev: [f32; 2],
    primed: bool,
}
impl Resampler {
    fn new(in_rate: u32) -> Self {
        Resampler {
            in_rate,
            frac: 0.0,
            prev: [0.0, 0.0],
            primed: false,
        }
    }

    // index space: 0 = prev frame, k>=1 = input frame (k-1)
    fn sample_at(&self, input: &[f32], n: usize, idx: i64) -> (f32, f32) {
        if idx <= 0 {
            (self.prev[0], self.prev[1])
        } else {
            let k = (idx - 1) as usize;
            let k = k.min(n - 1);
            (input[k * 2], input[k * 2 + 1])
        }
    }

    // Writes into `out` (cleared first) instead of returning a fresh Vec, so
    // the caller can reuse one scratch buffer across the life of the decode
    // loop rather than allocating on every packet (~38/sec for MP3).
    fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        out.clear();
        let n = input.len() / 2;
        if n == 0 {
            return;
        }
        if self.in_rate == PCM_OUT_RATE {
            self.prev = [input[(n - 1) * 2], input[(n - 1) * 2 + 1]];
            out.extend_from_slice(input);
            return;
        }
        if !self.primed {
            self.prev = [input[0], input[1]];
            self.primed = true;
        }
        let step = self.in_rate as f64 / PCM_OUT_RATE as f64;
        let mut pos = self.frac;
        while pos < n as f64 {
            let i = pos.floor() as i64;
            let f = (pos - i as f64) as f32;
            let (al, ar) = self.sample_at(input, n, i);
            let (bl, br) = self.sample_at(input, n, i + 1);
            out.push(al + (bl - al) * f);
            out.push(ar + (br - ar) * f);
            pos += step;
        }
        self.prev = [input[(n - 1) * 2], input[(n - 1) * 2 + 1]];
        self.frac = (pos - n as f64).max(0.0);
    }
}

// Synchronous decode loop (runs in spawn_blocking): pull encoded bytes from
// `bytes_rx`, decode with symphonia, convert to stereo, resample to 48 kHz, and
// push interleaved f32 little-endian PCM to `pcm_tx`. Returns when the stream
// ends, the client drops (send fails), or decoding errors fatally.
fn decode_to_pcm(
    bytes_rx: mpsc::Receiver<Vec<u8>>,
    content_type: String,
    pcm_tx: mpsc::Sender<Vec<u8>>,
) {
    let mss = MediaSourceStream::new(
        Box::new(ReadOnlySource::new(ChannelReader::new(bytes_rx))),
        Default::default(),
    );
    let mut hint = Hint::new();
    if let Some(ext) = ext_from_content_type(&content_type) {
        hint.with_extension(ext);
    }
    let probed = match symphonia::default::get_probe().format(
        &hint,
        mss,
        &FormatOptions::default(),
        &MetadataOptions::default(),
    ) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[pcm] probe failed: {}", e);
            return;
        }
    };
    let mut format = probed.format;
    let track = match format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
    {
        Some(t) => t.clone(),
        None => return,
    };
    let track_id = track.id;
    let mut decoder = match symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
    {
        Ok(d) => d,
        Err(e) => {
            eprintln!("[pcm] no decoder: {}", e);
            return;
        }
    };

    let mut resampler: Option<Resampler> = None;
    // Reused across iterations instead of allocating fresh per packet (~38
    // times/sec for MP3): `stereo` and `resampled` never leave this loop, so
    // clearing and refilling them is enough. `bytes` cannot be reused the same
    // way — its ownership moves into `pcm_tx` on every send — so it still
    // allocates once per packet; that leaves one allocation instead of three.
    let mut stereo: Vec<f32> = Vec::new();
    let mut resampled: Vec<f32> = Vec::new();
    // Loop ends when next_packet() returns Err (end of stream / IO error).
    while let Ok(packet) = format.next_packet() {
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(symphonia::core::errors::Error::DecodeError(_)) => continue,
            Err(_) => break,
        };

        let spec = *decoded.spec();
        let in_rate = spec.rate;
        let in_ch = spec.channels.count();
        let frames = decoded.frames();
        if frames == 0 || in_ch == 0 {
            continue;
        }

        let mut sbuf = SampleBuffer::<f32>::new(frames as u64, spec);
        sbuf.copy_interleaved_ref(decoded);
        let samples = sbuf.samples();

        // Downmix/duplicate to stereo interleaved.
        stereo.clear();
        stereo.reserve(frames * 2);
        for f in 0..frames {
            let base = f * in_ch;
            let l = samples[base];
            let r = if in_ch > 1 { samples[base + 1] } else { l };
            stereo.push(l);
            stereo.push(r);
        }

        let r = resampler.get_or_insert_with(|| Resampler::new(in_rate));
        if r.in_rate != in_rate {
            *r = Resampler::new(in_rate);
        }
        r.process(&stereo, &mut resampled);

        let mut bytes = Vec::with_capacity(resampled.len() * 4);
        for s in &resampled {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        if !bytes.is_empty() && pcm_tx.blocking_send(bytes).is_err() {
            break; // client gone
        }
    }
}

// Forward an upstream stream (no ICY) verbatim into the decoder channel.
async fn pump_raw_to_channel<R>(mut reader: R, tx: mpsc::Sender<Vec<u8>>)
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut buf = vec![0u8; 16384];
    let mut started = false;
    loop {
        // Bounded so a silent upstream ends the stream instead of hanging. The
        // budget widens once bytes flow: send() blocks on the bounded decoder
        // channel, so later reads legitimately wait on the consumer.
        match timeout(read_budget(started), reader.read(&mut buf)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => {
                started = true;
                if tx.send(buf[..n].to_vec()).await.is_err() {
                    break;
                }
            }
            Ok(Err(_)) => break,
            Err(_) => {
                eprintln!("[pcm] upstream stalled");
                break;
            }
        }
    }
}

// Forward an ICY stream into the decoder channel, stripping the interleaved
// metadata blocks and emitting parsed track titles to the frontend (same wire
// format as pipe_with_icy, but the audio bytes go to the decoder rather than
// straight to the client).
async fn pump_icy_to_channel<R>(
    mut reader: R,
    metaint: usize,
    app: tauri::AppHandle,
    url: String,
    tx: mpsc::Sender<Vec<u8>>,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut buf = vec![0u8; 16384];
    let mut demux = IcyDemux::new(metaint);
    let mut started = false;
    loop {
        match timeout(read_budget(started), demux.pull(&mut reader, &mut buf)).await {
            Ok(Ok(IcyEvent::Audio(n))) => {
                started = true;
                if tx.send(buf[..n].to_vec()).await.is_err() {
                    break;
                }
            }
            Ok(Ok(IcyEvent::Title(Some(title)))) => {
                let _ = app.emit(
                    "stream-metadata",
                    LiveMetadata {
                        url: url.clone(),
                        title,
                    },
                );
            }
            Ok(Ok(IcyEvent::Title(None))) => {}
            // End of stream, a read error (interrupted connection), or a
            // stalled server: stop.
            Ok(Ok(IcyEvent::End)) | Ok(Err(_)) => break,
            Err(_) => {
                eprintln!("[pcm] upstream stalled for {}", url);
                break;
            }
        }
    }
}

// Handle a /pcm request: open the upstream stream, decode it to 48 kHz stereo
// f32 PCM in the background, and stream it to the client preceded by a small
// header ("PCM1" + sample_rate u32le + channels u8). Used by the macOS path.
async fn handle_pcm_client(
    mut client_stream: TcpStream,
    target_url: String,
    app: tauri::AppHandle,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Request ICY metadata so live track titles can still be parsed: the feeder
    // strips the metadata blocks out before the audio bytes reach the decoder.
    let OpenedStream {
        reader,
        content_type,
        metaint,
        insecure,
        ..
    } = match open_audio_stream(&target_url, 0, false, true).await {
        Ok(opened) => opened,
        Err(e) => {
            eprintln!("[pcm] resolve error for {}: {:?}", target_url, e);
            let _ = client_stream
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n")
                .await;
            return Ok(());
        }
    };
    if insecure {
        let _ = app.emit("stream-insecure", target_url.clone());
    }

    // Reader task: forward clean encoded audio to the decoder via a bounded
    // channel, stripping ICY metadata (and emitting track titles) when present.
    let (bytes_tx, bytes_rx) = mpsc::channel::<Vec<u8>>(64);
    let meta_app = app.clone();
    let meta_url = target_url.clone();
    tokio::spawn(async move {
        match metaint {
            Some(mi) if mi > 0 => {
                pump_icy_to_channel(reader, mi, meta_app, meta_url, bytes_tx).await;
            }
            _ => pump_raw_to_channel(reader, bytes_tx).await,
        }
    });

    // Decoder task (blocking): encoded bytes -> PCM.
    let (pcm_tx, mut pcm_rx) = mpsc::channel::<Vec<u8>>(32);
    tokio::task::spawn_blocking(move || decode_to_pcm(bytes_rx, content_type, pcm_tx));

    // Response headers + PCM stream header.
    if let Err(e) = write_proxy_headers(&mut client_stream, "application/octet-stream").await {
        return if is_disconnect(&e) {
            Ok(())
        } else {
            Err(e.into())
        };
    }
    let mut header = Vec::with_capacity(9);
    header.extend_from_slice(b"PCM1");
    header.extend_from_slice(&PCM_OUT_RATE.to_le_bytes());
    header.push(2u8); // channels
    if client_stream.write_all(&header).await.is_err() {
        return Ok(());
    }

    while let Some(chunk) = pcm_rx.recv().await {
        if let Err(e) = client_stream.write_all(&chunk).await {
            return if is_disconnect(&e) {
                Ok(())
            } else {
                Err(e.into())
            };
        }
    }
    Ok(())
}

// Local CORS audio-proxy handler
async fn handle_proxy_client(
    mut client_stream: TcpStream,
    app: tauri::AppHandle,
    token: String,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Read only the request line from the audio client
    let mut request_line = String::new();
    {
        let mut reader = BufReader::new(&mut client_stream);
        if let Err(e) = read_line_limited(&mut reader, &mut request_line).await {
            return if is_disconnect(&e) {
                Ok(())
            } else {
                Err(e.into())
            };
        }
    }

    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 || parts[0] != "GET" {
        return Ok(());
    }

    // Two endpoints: /stream (raw bytes to <audio>) and /pcm (decoded PCM for the
    // macOS AudioWorklet path).
    let uri = parts[1];
    let (is_pcm, prefix_len) = if uri.starts_with("/pcm?url=") {
        (true, 9)
    } else if uri.starts_with("/stream?url=") {
        (false, 12)
    } else {
        client_stream
            .write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n")
            .await?;
        return Ok(());
    };

    // Split "url=<encoded>" from any extra query params (e.g. token, raw).
    // The encoded URL never contains a literal '&', so the first '&'
    // marks the start of additional parameters.
    let query = &uri[prefix_len..];
    let (encoded_url, params) = query.split_once('&').unwrap_or((query, ""));
    let raw = params.contains("raw=1");

    // Require the per-launch access token so the proxy cannot be used as an
    // open relay by other local processes.
    if !params.contains(&format!("token={}", token)) {
        client_stream
            .write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n")
            .await?;
        return Ok(());
    }

    let target_url = percent_encoding::percent_decode_str(encoded_url)
        .decode_utf8_lossy()
        .into_owned();

    // The PCM path decodes the stream to 48 kHz stereo f32 in the backend.
    if is_pcm {
        return handle_pcm_client(client_stream, target_url, app).await;
    }

    // Request ICY metadata for normal playback (not raw HLS) so the track
    // title can be parsed out of the live stream and pushed to the frontend.
    match open_audio_stream(&target_url, 0, raw, !raw).await {
        Ok(OpenedStream {
            reader: mut remote_reader,
            content_type,
            metaint,
            insecure,
            ..
        }) => {
            if insecure {
                let _ = app.emit("stream-insecure", target_url.clone());
            }
            if let Err(e) = write_proxy_headers(&mut client_stream, &content_type).await {
                return if is_disconnect(&e) {
                    Ok(())
                } else {
                    Err(e.into())
                };
            }
            let (_, mut client_write_half) = tokio::io::split(client_stream);
            // A client disconnect (e.g. switching stations) aborts the copy —
            // that is normal stream termination, not an error worth reporting.
            let result = match metaint {
                // ICY-aware copy: strip metadata blocks and emit track titles.
                Some(mi) if mi > 0 => {
                    pipe_with_icy(
                        remote_reader,
                        client_write_half,
                        mi,
                        app,
                        target_url.clone(),
                    )
                    .await
                }
                // No metadata: forward the stream verbatim.
                _ => pipe_plain(&mut remote_reader, &mut client_write_half, &target_url).await,
            };
            if let Err(e) = result {
                if !is_disconnect(&e) {
                    return Err(e.into());
                }
            }
        }
        Err(e) => {
            eprintln!("Proxy resolve error for {}: {:?}", target_url, e);
            let _ = client_stream
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n")
                .await;
        }
    }

    Ok(())
}

pub(crate) async fn start_proxy_server(app: tauri::AppHandle) -> Option<(u16, String)> {
    let listener = TcpListener::bind("127.0.0.1:0").await.ok()?;
    let port = listener.local_addr().ok()?.port();
    let token = random_token();

    let server_token = token.clone();
    tokio::spawn(async move {
        loop {
            if let Ok((client_stream, _)) = listener.accept().await {
                let app = app.clone();
                let token = server_token.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_proxy_client(client_stream, app, token).await {
                        eprintln!("Proxy client handle error: {:?}", e);
                    }
                });
            }
        }
    });

    Some((port, token))
}

#[tauri::command]
pub(crate) fn get_proxy_port(state: tauri::State<'_, ProxyState>) -> ProxyInfo {
    ProxyInfo {
        port: state.port,
        token: state.token.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_location_absolute_kept() {
        assert_eq!(
            resolve_location("http://a.com/x", "https://b.com/y"),
            "https://b.com/y"
        );
    }

    #[test]
    fn resolve_location_root_relative() {
        assert_eq!(
            resolve_location("http://a.com:8000/x", "/y/z"),
            "http://a.com:8000/y/z"
        );
    }

    #[test]
    fn resolve_location_relative_default_port_omitted() {
        assert_eq!(
            resolve_location("https://a.com/x", "y/z"),
            "https://a.com/y/z"
        );
    }

    #[test]
    fn is_playlist_detects_extensions_and_types() {
        assert!(is_playlist("", "http://a.com/list.pls"));
        assert!(is_playlist("", "http://a.com/list.m3u"));
        assert!(is_playlist("audio/x-scpls", "http://a.com/x"));
        assert!(is_playlist("application/x-mpegurl", "http://a.com/x?q=1"));
    }

    #[test]
    fn is_playlist_excludes_hls_manifest() {
        assert!(!is_playlist(
            "application/vnd.apple.mpegurl",
            "http://a.com/x.m3u8"
        ));
        assert!(!is_playlist("audio/mpeg", "http://a.com/stream"));
    }

    #[test]
    fn first_stream_url_from_pls() {
        let body = "[playlist]\nFile1=http://stream.fm/live\nTitle1=Radio\n";
        assert_eq!(
            first_stream_url(body),
            Some("http://stream.fm/live".to_string())
        );
    }

    #[test]
    fn first_stream_url_from_m3u_bare_line() {
        let body = "#EXTM3U\n#EXTINF:-1,Radio\nhttps://stream.fm/live\n";
        assert_eq!(
            first_stream_url(body),
            Some("https://stream.fm/live".to_string())
        );
    }

    #[test]
    fn first_stream_url_skips_hls() {
        let body = "File1=http://stream.fm/playlist.m3u8\n";
        assert_eq!(first_stream_url(body), None);
    }

    #[test]
    fn read_budget_widens_once_the_stream_starts() {
        // The tight budget must apply only before the first byte. Once audio
        // flows, the read loop also waits on the consumer (the webview buffers
        // tens of seconds; the decoder channel is bounded), so a short budget
        // tears down healthy streams — which killed live track titles, because
        // every teardown restarted playback before an ICY block could arrive.
        assert!(read_budget(false) < read_budget(true));
        assert!(read_budget(true) >= Duration::from_secs(60));
    }

    #[test]
    fn random_token_is_32_hex_chars_and_unique() {
        let a = random_token();
        let b = random_token();
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn redirects_to_local_addresses_are_refused() {
        for host in [
            "127.0.0.1",
            "127.1.2.3",
            "0.0.0.0",
            "169.254.169.254",
            "localhost",
            "LOCALHOST.",
            "radio.localhost",
            "::1",
            "[::1]",
            "fe80::1",
            "2130706433",
            "0x7f.0.0.1",
            "",
        ] {
            assert!(is_forbidden_redirect_host(host), "{host} should be refused");
        }
    }

    #[test]
    fn redirects_to_public_and_lan_hosts_are_allowed() {
        for host in [
            "stream.example.com",
            "radio.fm",
            "8.8.8.8",
            "192.168.1.20",
            "10.0.0.5",
        ] {
            assert!(
                !is_forbidden_redirect_host(host),
                "{host} should be allowed"
            );
        }
    }

    #[test]
    fn header_lines_are_length_bounded() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let long = vec![b'a'; MAX_HEADER_LINE * 2];
            let mut reader = BufReader::new(&long[..]);
            let mut line = String::new();
            let err = read_line_limited(&mut reader, &mut line).await.unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

            let mut ok = BufReader::new(&b"HTTP/1.0 200 OK\r\nrest"[..]);
            let mut line = String::new();
            assert_eq!(read_line_limited(&mut ok, &mut line).await.unwrap(), 17);
            assert_eq!(line, "HTTP/1.0 200 OK\r\n");
        });
    }

    // Serve one canned response on a local port and open it as a stream.
    fn open_canned(response: &'static str) -> Result<OpenedStream, String> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/live", listener.local_addr().unwrap());
            tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0u8; 2048];
                let _ = socket.read(&mut request).await;
                let _ = socket.write_all(response.as_bytes()).await;
            });
            open_audio_stream(&url, 0, false, true)
                .await
                .map_err(|e| e.to_string())
        })
    }

    #[test]
    fn error_statuses_are_not_served_as_audio() {
        let err = open_canned("HTTP/1.0 404 Not Found\r\nContent-Type: text/html\r\n\r\n<html>")
            .err()
            .expect("404 must be an error");
        assert!(err.contains("404"), "{err}");
        assert!(open_canned("ICY 503 Busy\r\n\r\n").is_err());
    }

    #[test]
    fn success_reports_stream_details() {
        let live =
            open_canned("ICY 200 OK\r\ncontent-type: audio/aac\r\nicy-metaint: 16000\r\n\r\nxx")
                .expect("200 must open");
        assert_eq!(live.content_type, "audio/aac");
        assert_eq!(live.metaint, Some(16000));
        assert!(!live.finite);
        let file =
            open_canned("HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nxx").expect("200 must open");
        assert!(file.finite);
    }

    #[test]
    fn parse_status_code_variants() {
        assert_eq!(parse_status_code("HTTP/1.1 200 OK"), 200);
        assert_eq!(parse_status_code("ICY 200 OK"), 200);
        assert_eq!(parse_status_code("HTTP/1.0 302 Found"), 302);
        // Malformed lines fall back to 200
        assert_eq!(parse_status_code("garbage"), 200);
    }
}
