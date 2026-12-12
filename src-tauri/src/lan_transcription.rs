//! LAN transcription server and remote OpenAI-compatible STT client.
//!
//! Lets a fast machine (e.g. a Windows PC with an RTX GPU already running Handy)
//! expose its loaded local transcription model over the LAN via an OpenAI-compatible
//! `POST /v1/audio/transcriptions` endpoint, and lets a slower machine (e.g. an
//! Intel MacBook) offload dictation transcription to that server.

use crate::managers::transcription::{Transcription, TranscriptionManager};
use crate::settings::{self, get_settings, AppSettings};
use anyhow::{anyhow, Context, Result};
use hound::{SampleFormat, WavReader, WavSpec, WavWriter};
use log::{debug, error, info, warn};
use serde::{Deserialize, Serialize};
use specta::Type;
use std::collections::HashMap;
use std::io::Cursor;
use std::net::UdpSocket;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Manager};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

const MAX_REQUEST_BODY_BYTES: usize = 100 * 1024 * 1024; // 100 MiB
const MAX_HEADER_BYTES: usize = 64 * 1024; // 64 KiB
const REMOTE_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REMOTE_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const TARGET_SAMPLE_RATE: u32 = 16_000;

#[derive(Clone, Debug, Serialize, Deserialize, Type)]
pub struct LanServerStatus {
    pub enabled: bool,
    pub running: bool,
    pub port: u16,
    pub addresses: Vec<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Type)]
pub struct RemoteConnectionStatus {
    pub ok: bool,
    pub message: String,
    pub model: Option<String>,
}

struct LanServerRuntime {
    shutdown_tx: Option<watch::Sender<bool>>,
    running_port: Option<u16>,
    last_error: Option<String>,
}

pub struct LanServerManager {
    runtime: Mutex<LanServerRuntime>,
}

impl LanServerManager {
    pub fn new() -> Self {
        Self {
            runtime: Mutex::new(LanServerRuntime {
                shutdown_tx: None,
                running_port: None,
                last_error: None,
            }),
        }
    }

    /// Synchronize the running TCP listener with the persisted LAN server settings.
    pub fn reconcile(&self, app: &AppHandle) {
        let settings = get_settings(app);
        let desired_enabled = settings.lan_server_enabled;
        let desired_port = settings.lan_server_port;

        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());

        if !desired_enabled {
            if let Some(tx) = rt.shutdown_tx.take() {
                let _ = tx.send(true);
                info!("Stopped LAN transcription server");
            }
            rt.running_port = None;
            rt.last_error = None;
            return;
        }

        if rt.running_port == Some(desired_port) && rt.shutdown_tx.is_some() {
            return;
        }

        // Stop any previous listener before rebinding on a new port.
        if let Some(tx) = rt.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        rt.running_port = None;
        rt.last_error = None;

        let bind_addr = format!("0.0.0.0:{desired_port}");
        let std_listener = match std::net::TcpListener::bind(&bind_addr) {
            Ok(listener) => {
                if let Err(e) = listener.set_nonblocking(true) {
                    let msg = format!("Failed to configure LAN server socket: {e}");
                    error!("{msg}");
                    rt.last_error = Some(msg);
                    return;
                }
                listener
            }
            Err(e) => {
                let msg = format!("Failed to bind LAN server on {bind_addr}: {e}");
                error!("{msg}");
                rt.last_error = Some(msg);
                return;
            }
        };

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        rt.shutdown_tx = Some(shutdown_tx);
        rt.running_port = Some(desired_port);
        rt.last_error = None;
        drop(rt);

        let app_clone = app.clone();
        info!("LAN transcription server listening on http://{bind_addr}");

        tauri::async_runtime::spawn(async move {
            let listener = match TcpListener::from_std(std_listener) {
                Ok(l) => l,
                Err(e) => {
                    error!("Failed to adopt LAN server listener into Tokio: {e}");
                    if let Some(mgr) = app_clone.try_state::<Arc<LanServerManager>>() {
                        let mut rt = mgr.runtime.lock().unwrap_or_else(|e| e.into_inner());
                        rt.running_port = None;
                        rt.shutdown_tx = None;
                        rt.last_error = Some(e.to_string());
                    }
                    return;
                }
            };

            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            debug!("LAN transcription server accept loop exiting");
                            break;
                        }
                    }
                    accept_res = listener.accept() => {
                        match accept_res {
                            Ok((stream, peer)) => {
                                debug!("LAN server accepted connection from {peer}");
                                let app_for_conn = app_clone.clone();
                                tauri::async_runtime::spawn(async move {
                                    if let Err(e) = handle_connection(stream, &app_for_conn).await {
                                        debug!("LAN server connection from {peer} ended: {e}");
                                    }
                                });
                            }
                            Err(e) => {
                                warn!("LAN server accept error: {e}");
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                        }
                    }
                }
            }
        });
    }

    pub fn stop(&self) {
        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = rt.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        rt.running_port = None;
    }

    pub fn status(&self, app: &AppHandle) -> LanServerStatus {
        let settings = get_settings(app);
        let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        let port = rt.running_port.unwrap_or(settings.lan_server_port);
        let running = rt.running_port.is_some();
        let addresses = detect_lan_ipv4_addresses()
            .into_iter()
            .map(|ip| format!("http://{ip}:{port}"))
            .collect();

        LanServerStatus {
            enabled: settings.lan_server_enabled,
            running,
            port,
            addresses,
            error: rt.last_error.clone(),
        }
    }
}

/// Detect the machine's primary LAN IPv4 address using a non-sending UDP connect.
fn detect_lan_ipv4_addresses() -> Vec<String> {
    let mut addrs = Vec::new();
    for probe in ["1.1.1.1:80", "192.168.1.1:80", "10.0.0.1:80"] {
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
            if sock.connect(probe).is_ok() {
                if let Ok(local) = sock.local_addr() {
                    let ip = local.ip().to_string();
                    if !local.ip().is_loopback() && !addrs.contains(&ip) {
                        addrs.push(ip);
                    }
                }
            }
        }
    }
    if addrs.is_empty() {
        addrs.push("127.0.0.1".to_string());
    }
    addrs
}

/// Encode 16 kHz mono f32 audio samples into WAV bytes (16-bit PCM).
pub fn encode_wav_bytes(samples: &[f32]) -> Result<Vec<u8>> {
    let spec = WavSpec {
        channels: 1,
        sample_rate: TARGET_SAMPLE_RATE,
        bits_per_sample: 16,
        sample_format: SampleFormat::Int,
    };
    let mut cursor = Cursor::new(Vec::with_capacity(samples.len() * 2 + 44));
    {
        let mut writer = WavWriter::new(&mut cursor, spec)?;
        for &sample in samples {
            let clamped = sample.clamp(-1.0, 1.0);
            let sample_i16 = (clamped * i16::MAX as f32) as i16;
            writer.write_sample(sample_i16)?;
        }
        writer.finalize()?;
    }
    Ok(cursor.into_inner())
}

/// Decode WAV bytes (16-bit int or 32-bit float, mono or multi-channel) into
/// 16 kHz mono normalized `f32` samples.
pub fn decode_wav_bytes(bytes: &[u8]) -> Result<Vec<f32>> {
    let reader = WavReader::new(Cursor::new(bytes)).context("Invalid WAV payload")?;
    let spec = reader.spec();
    let channels = spec.channels.max(1) as usize;

    let raw: Vec<f32> = match (spec.sample_format, spec.bits_per_sample) {
        (SampleFormat::Float, 32) => reader
            .into_samples::<f32>()
            .collect::<std::result::Result<Vec<_>, _>>()?,
        (SampleFormat::Int, 16) => reader
            .into_samples::<i16>()
            .map(|s| s.map(|v| v as f32 / i16::MAX as f32))
            .collect::<std::result::Result<Vec<_>, _>>()?,
        (SampleFormat::Int, 32) => reader
            .into_samples::<i32>()
            .map(|s| s.map(|v| v as f32 / i32::MAX as f32))
            .collect::<std::result::Result<Vec<_>, _>>()?,
        (fmt, bits) => {
            return Err(anyhow!(
                "Unsupported WAV format: {:?} {} bits (expected 16-bit PCM or 32-bit float)",
                fmt,
                bits
            ));
        }
    };

    let mono: Vec<f32> = if channels == 1 {
        raw
    } else {
        raw.chunks(channels)
            .map(|frame| frame.iter().sum::<f32>() / frame.len() as f32)
            .collect()
    };

    if spec.sample_rate == TARGET_SAMPLE_RATE || mono.is_empty() {
        return Ok(mono);
    }

    // Simple linear resampling for arbitrary sample rates sent by third-party clients.
    let ratio = spec.sample_rate as f64 / TARGET_SAMPLE_RATE as f64;
    let out_len = ((mono.len() as f64) / ratio).round().max(1.0) as usize;
    let mut resampled = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let src_pos = i as f64 * ratio;
        let idx = src_pos.floor() as usize;
        let frac = (src_pos - idx as f64) as f32;
        let s0 = mono[idx.min(mono.len() - 1)];
        let s1 = mono[(idx + 1).min(mono.len() - 1)];
        resampled.push(s0 + (s1 - s0) * frac);
    }
    Ok(resampled)
}

/// Normalize a user-provided server URL to a full transcriptions endpoint URL.
pub fn normalize_transcriptions_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    let with_scheme = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };

    if with_scheme.ends_with("/audio/transcriptions") || with_scheme.ends_with("/inference") {
        with_scheme
    } else if with_scheme.ends_with("/v1") {
        format!("{with_scheme}/audio/transcriptions")
    } else {
        format!("{with_scheme}/v1/audio/transcriptions")
    }
}

/// Derive a health/models check base URL from a user-provided server URL.
fn normalize_base_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    let with_scheme = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    with_scheme
        .trim_end_matches("/v1/audio/transcriptions")
        .trim_end_matches("/audio/transcriptions")
        .trim_end_matches("/inference")
        .trim_end_matches("/v1")
        .trim_end_matches('/')
        .to_string()
}

pub fn is_remote_transcription_active(settings: &AppSettings) -> bool {
    settings.remote_transcription_enabled && !settings.remote_transcription_url.trim().is_empty()
}

/// Send recorded 16 kHz mono samples to the configured remote OpenAI-compatible STT server.
pub async fn transcribe_remote(
    settings: &AppSettings,
    samples: &[f32],
) -> Result<Transcription> {
    if samples.is_empty() {
        return Ok(Transcription {
            text: String::new(),
            language: None,
        });
    }

    let endpoint = normalize_transcriptions_url(&settings.remote_transcription_url);
    if endpoint.is_empty() {
        return Err(anyhow!("Remote transcription server URL is empty"));
    }

    let wav_bytes = encode_wav_bytes(samples).context("Failed to encode WAV for remote upload")?;
    let model = if settings.remote_transcription_model.trim().is_empty() {
        "whisper-1".to_string()
    } else {
        settings.remote_transcription_model.trim().to_string()
    };

    let file_part = reqwest::multipart::Part::bytes(wav_bytes)
        .file_name("audio.wav")
        .mime_str("audio/wav")?;

    let mut form = reqwest::multipart::Form::new()
        .part("file", file_part)
        .text("model", model)
        .text("response_format", "json");

    let lang = settings.selected_language.trim();
    if !lang.is_empty() && lang != "auto" {
        form = form.text("language", lang.to_string());
    }

    let client = reqwest::Client::builder()
        .connect_timeout(REMOTE_CONNECT_TIMEOUT)
        .timeout(REMOTE_REQUEST_TIMEOUT)
        .build()?;

    let mut req = client.post(&endpoint).multipart(form);
    let api_key = settings.remote_transcription_api_key.trim();
    if !api_key.is_empty() {
        req = req.bearer_auth(api_key);
    }

    debug!("Sending {} samples to remote STT server {}", samples.len(), endpoint);
    let resp = req
        .send()
        .await
        .with_context(|| format!("Could not reach remote transcription server ({endpoint})"))?;

    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        let preview = body.chars().take(300).collect::<String>();
        return Err(anyhow!(
            "Remote server returned HTTP {}: {}",
            status.as_u16(),
            preview
        ));
    }

    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&body) {
        let text = json
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        let language = json
            .get("language")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(|s| crate::language_detection::LanguageDecision {
                language: Some(s.trim().to_string()),
                source: crate::language_detection::LanguageSource::Model,
            });
        return Ok(Transcription { text, language });
    }

    Ok(Transcription {
        text: body.trim().to_string(),
        language: None,
    })
}

// ============================================================================
// HTTP/1.1 LAN Server Implementation
// ============================================================================

struct HttpRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn read_http_request(stream: &mut TcpStream) -> Result<HttpRequest> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 8192];

    let header_end = loop {
        let n = tokio::time::timeout(Duration::from_secs(30), stream.read(&mut chunk))
            .await
            .map_err(|_| anyhow!("Timed out reading HTTP headers"))??;
        if n == 0 {
            return Err(anyhow!("Connection closed before headers completed"));
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err(anyhow!("HTTP headers exceed maximum size"));
        }
    };

    let header_bytes = &buf[..header_end];
    let header_str = std::str::from_utf8(header_bytes).context("Invalid UTF-8 in HTTP headers")?;
    let mut lines = header_str.split("\r\n");
    let request_line = lines.next().ok_or_else(|| anyhow!("Empty HTTP request"))?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| anyhow!("Missing HTTP method"))?
        .to_string();
    let raw_target = parts
        .next()
        .ok_or_else(|| anyhow!("Missing HTTP path"))?;
    let path = raw_target
        .split('?')
        .next()
        .unwrap_or(raw_target)
        .to_string();

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }

    if headers
        .get("expect")
        .is_some_and(|v| v.to_ascii_lowercase().contains("100-continue"))
    {
        stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await?;
        stream.flush().await?;
    }

    let content_length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);

    if content_length > MAX_REQUEST_BODY_BYTES {
        return Err(anyhow!("Request body exceeds 100 MiB limit"));
    }

    let body_start = header_end + 4;
    let mut body = Vec::with_capacity(content_length);
    if buf.len() > body_start {
        let take = (buf.len() - body_start).min(content_length);
        body.extend_from_slice(&buf[body_start..body_start + take]);
    }

    while body.len() < content_length {
        let remaining = content_length - body.len();
        let to_read = remaining.min(chunk.len());
        let n = tokio::time::timeout(Duration::from_secs(60), stream.read(&mut chunk[..to_read]))
            .await
            .map_err(|_| anyhow!("Timed out reading HTTP body"))??;
        if n == 0 {
            return Err(anyhow!("Connection closed before body completed"));
        }
        body.extend_from_slice(&chunk[..n]);
    }

    Ok(HttpRequest {
        method,
        path,
        headers,
        body,
    })
}

async fn write_json_response(
    stream: &mut TcpStream,
    status_code: u16,
    reason: &str,
    payload: &serde_json::Value,
) -> Result<()> {
    let body = serde_json::to_vec(payload)?;
    let header = format!(
        "HTTP/1.1 {status_code} {reason}\r\n\
         Content-Type: application/json; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(&body).await?;
    stream.flush().await?;
    Ok(())
}

async fn handle_connection(mut stream: TcpStream, app: &AppHandle) -> Result<()> {
    let req = match read_http_request(&mut stream).await {
        Ok(req) => req,
        Err(e) => {
            let _ = write_json_response(
                &mut stream,
                400,
                "Bad Request",
                &serde_json::json!({ "error": { "message": e.to_string() } }),
            )
            .await;
            return Err(e);
        }
    };

    let settings = get_settings(app);
    let expected_key = settings.lan_server_api_key.trim();
    if !expected_key.is_empty() {
        let authorized = req
            .headers
            .get("authorization")
            .and_then(|v| v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer ")))
            .is_some_and(|token| token.trim() == expected_key);
        if !authorized {
            write_json_response(
                &mut stream,
                401,
                "Unauthorized",
                &serde_json::json!({ "error": { "message": "Invalid or missing API key" } }),
            )
            .await?;
            return Ok(());
        }
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/health") | ("GET", "/") => {
            let tm = app.state::<Arc<TranscriptionManager>>();
            let model = tm
                .get_current_model()
                .unwrap_or_else(|| settings.selected_model.clone());
            let loaded = tm.is_model_loaded();
            write_json_response(
                &mut stream,
                200,
                "OK",
                &serde_json::json!({
                    "status": "ok",
                    "app": "Handy",
                    "model": model,
                    "loaded": loaded,
                }),
            )
            .await?;
        }
        ("GET", "/v1/models") => {
            let tm = app.state::<Arc<TranscriptionManager>>();
            let model_id = tm
                .get_current_model()
                .filter(|m| !m.is_empty())
                .or_else(|| {
                    (!settings.selected_model.is_empty()).then_some(settings.selected_model.clone())
                })
                .unwrap_or_else(|| "whisper-1".to_string());
            write_json_response(
                &mut stream,
                200,
                "OK",
                &serde_json::json!({
                    "object": "list",
                    "data": [
                        {
                            "id": model_id,
                            "object": "model",
                            "owned_by": "handy"
                        }
                    ]
                }),
            )
            .await?;
        }
        ("POST", "/v1/audio/transcriptions") | ("POST", "/inference") => {
            let content_type = req
                .headers
                .get("content-type")
                .map(String::as_str)
                .unwrap_or("");

            let (audio_bytes, language) = if content_type
                .to_ascii_lowercase()
                .starts_with("multipart/form-data")
            {
                let Some(boundary) = extract_multipart_boundary(content_type) else {
                    write_json_response(
                        &mut stream,
                        400,
                        "Bad Request",
                        &serde_json::json!({ "error": { "message": "Missing multipart boundary" } }),
                    )
                    .await?;
                    return Ok(());
                };
                match parse_multipart_audio(&req.body, &boundary) {
                    Ok(parsed) => parsed,
                    Err(e) => {
                        write_json_response(
                            &mut stream,
                            400,
                            "Bad Request",
                            &serde_json::json!({ "error": { "message": e.to_string() } }),
                        )
                        .await?;
                        return Ok(());
                    }
                }
            } else if content_type.to_ascii_lowercase().starts_with("audio/") {
                (req.body, None)
            } else {
                write_json_response(
                    &mut stream,
                    415,
                    "Unsupported Media Type",
                    &serde_json::json!({
                        "error": { "message": "Expected multipart/form-data or audio/wav" }
                    }),
                )
                .await?;
                return Ok(());
            };

            let samples = match decode_wav_bytes(&audio_bytes) {
                Ok(samples) => samples,
                Err(e) => {
                    write_json_response(
                        &mut stream,
                        400,
                        "Bad Request",
                        &serde_json::json!({ "error": { "message": e.to_string() } }),
                    )
                    .await?;
                    return Ok(());
                }
            };

            let tm = Arc::clone(&app.state::<Arc<TranscriptionManager>>());
            let result = tokio::task::spawn_blocking(move || {
                tm.transcribe_for_lan(samples, language.as_deref())
            })
            .await;

            match result {
                Ok(Ok(transcription)) => {
                    write_json_response(
                        &mut stream,
                        200,
                        "OK",
                        &serde_json::json!({
                            "text": transcription.text,
                            "language": transcription.language.as_ref().and_then(|d| d.language.as_deref()),
                        }),
                    )
                    .await?;
                }
                Ok(Err(e)) => {
                    error!("LAN server transcription failed: {e}");
                    write_json_response(
                        &mut stream,
                        500,
                        "Internal Server Error",
                        &serde_json::json!({ "error": { "message": e.to_string() } }),
                    )
                    .await?;
                }
                Err(e) => {
                    error!("LAN server transcription task panicked: {e}");
                    write_json_response(
                        &mut stream,
                        500,
                        "Internal Server Error",
                        &serde_json::json!({ "error": { "message": "Internal transcription error" } }),
                    )
                    .await?;
                }
            }
        }
        _ => {
            write_json_response(
                &mut stream,
                404,
                "Not Found",
                &serde_json::json!({ "error": { "message": "Endpoint not found" } }),
            )
            .await?;
        }
    }

    Ok(())
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn extract_multipart_boundary(content_type: &str) -> Option<String> {
    for param in content_type.split(';').skip(1) {
        let trimmed = param.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim().eq_ignore_ascii_case("boundary") {
                let boundary = v.trim().trim_matches('"');
                if !boundary.is_empty() {
                    return Some(boundary.to_string());
                }
            }
        }
    }
    None
}

fn extract_field_name(disposition: &str) -> Option<String> {
    for part in disposition.split(';').skip(1) {
        let trimmed = part.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim().eq_ignore_ascii_case("name") {
                return Some(v.trim().trim_matches('"').to_string());
            }
        }
    }
    None
}

/// Binary-safe multipart/form-data parser extracting the `file` bytes and optional `language`.
fn parse_multipart_audio(body: &[u8], boundary: &str) -> Result<(Vec<u8>, Option<String>)> {
    let delimiter = format!("--{boundary}");
    let delim_bytes = delimiter.as_bytes();

    let mut audio_file: Option<Vec<u8>> = None;
    let mut language: Option<String> = None;

    let mut pos = match find_subsequence(body, delim_bytes) {
        Some(idx) => idx + delim_bytes.len(),
        None => return Err(anyhow!("Multipart boundary not found in request body")),
    };

    while pos < body.len() {
        // Closing boundary "--"
        if body[pos..].starts_with(b"--") {
            break;
        }
        // Skip leading CRLF after boundary
        if body[pos..].starts_with(b"\r\n") {
            pos += 2;
        } else if body[pos..].starts_with(b"\n") {
            pos += 1;
        }

        let Some(next_delim_rel) = find_subsequence(&body[pos..], delim_bytes) else {
            break;
        };
        let part_end = pos + next_delim_rel;
        let part = &body[pos..part_end];
        pos = part_end + delim_bytes.len();

        let (hdr_end, sep_len) = if let Some(idx) = find_subsequence(part, b"\r\n\r\n") {
            (idx, 4)
        } else if let Some(idx) = find_subsequence(part, b"\n\n") {
            (idx, 2)
        } else {
            continue;
        };

        let headers_str = std::str::from_utf8(&part[..hdr_end]).unwrap_or("");
        let mut field_name = None;
        for line in headers_str.lines() {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-disposition") {
                    field_name = extract_field_name(v);
                }
            }
        }

        // Strip trailing CRLF (or LF) that precedes the next boundary delimiter.
        let mut content = &part[hdr_end + sep_len..];
        if content.ends_with(b"\r\n") {
            content = &content[..content.len() - 2];
        } else if content.ends_with(b"\n") {
            content = &content[..content.len() - 1];
        }

        match field_name.as_deref() {
            Some("file") | Some("audio") => {
                audio_file = Some(content.to_vec());
            }
            Some("language") => {
                if let Ok(s) = std::str::from_utf8(content) {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        language = Some(trimmed.to_string());
                    }
                }
            }
            _ => {}
        }
    }

    let audio = audio_file.ok_or_else(|| anyhow!("Multipart body missing 'file' field"))?;
    Ok((audio, language))
}

// ============================================================================
// Tauri Commands
// ============================================================================

#[tauri::command]
#[specta::specta]
pub fn change_remote_transcription_enabled_setting(
    app: AppHandle,
    enabled: bool,
) -> Result<(), String> {
    let mut settings = settings::get_settings(&app);
    settings.remote_transcription_enabled = enabled;
    settings::write_settings(&app, settings);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_remote_transcription_url_setting(app: AppHandle, url: String) -> Result<(), String> {
    let mut settings = settings::get_settings(&app);
    settings.remote_transcription_url = url.trim().to_string();
    settings::write_settings(&app, settings);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_remote_transcription_api_key_setting(
    app: AppHandle,
    api_key: String,
) -> Result<(), String> {
    let mut settings = settings::get_settings(&app);
    settings.remote_transcription_api_key = api_key;
    settings::write_settings(&app, settings);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_remote_transcription_model_setting(
    app: AppHandle,
    model: String,
) -> Result<(), String> {
    let mut settings = settings::get_settings(&app);
    settings.remote_transcription_model = model.trim().to_string();
    settings::write_settings(&app, settings);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_remote_transcription_fallback_local_setting(
    app: AppHandle,
    enabled: bool,
) -> Result<(), String> {
    let mut settings = settings::get_settings(&app);
    settings.remote_transcription_fallback_local = enabled;
    settings::write_settings(&app, settings);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_lan_server_enabled_setting(app: AppHandle, enabled: bool) -> Result<(), String> {
    let mut settings = settings::get_settings(&app);
    settings.lan_server_enabled = enabled;
    settings::write_settings(&app, settings);
    if let Some(mgr) = app.try_state::<Arc<LanServerManager>>() {
        mgr.reconcile(&app);
    }
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_lan_server_port_setting(app: AppHandle, port: u16) -> Result<(), String> {
    if port < 1024 {
        return Err("Port must be between 1024 and 65535".to_string());
    }
    let mut settings = settings::get_settings(&app);
    settings.lan_server_port = port;
    settings::write_settings(&app, settings);
    if let Some(mgr) = app.try_state::<Arc<LanServerManager>>() {
        mgr.reconcile(&app);
    }
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_lan_server_api_key_setting(app: AppHandle, api_key: String) -> Result<(), String> {
    let mut settings = settings::get_settings(&app);
    settings.lan_server_api_key = api_key;
    settings::write_settings(&app, settings);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn get_lan_server_status(app: AppHandle) -> LanServerStatus {
    if let Some(mgr) = app.try_state::<Arc<LanServerManager>>() {
        mgr.status(&app)
    } else {
        let settings = settings::get_settings(&app);
        LanServerStatus {
            enabled: settings.lan_server_enabled,
            running: false,
            port: settings.lan_server_port,
            addresses: Vec::new(),
            error: Some("LAN server manager not initialized".to_string()),
        }
    }
}

#[tauri::command]
#[specta::specta]
pub async fn test_remote_transcription_connection(
    url: String,
    api_key: String,
) -> Result<RemoteConnectionStatus, String> {
    let base = normalize_base_url(&url);
    if base.is_empty() {
        return Ok(RemoteConnectionStatus {
            ok: false,
            message: "Server URL is empty".to_string(),
            model: None,
        });
    }

    let client = reqwest::Client::builder()
        .connect_timeout(REMOTE_CONNECT_TIMEOUT)
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;

    // Try Handy / whisper-server `/health` first, then OpenAI `/v1/models`.
    for probe_path in ["/health", "/v1/models"] {
        let target = format!("{base}{probe_path}");
        let mut req = client.get(&target);
        if !api_key.trim().is_empty() {
            req = req.bearer_auth(api_key.trim());
        }
        match req.send().await {
            Ok(resp) if resp.status().is_success() => {
                let text = resp.text().await.unwrap_or_default();
                let model = serde_json::from_str::<serde_json::Value>(&text)
                    .ok()
                    .and_then(|json| {
                        json.get("model")
                            .and_then(|v| v.as_str())
                            .map(ToString::to_string)
                            .or_else(|| {
                                json.get("data")
                                    .and_then(|d| d.as_array())
                                    .and_then(|arr| arr.first())
                                    .and_then(|m| m.get("id"))
                                    .and_then(|id| id.as_str())
                                    .map(ToString::to_string)
                            })
                    });
                return Ok(RemoteConnectionStatus {
                    ok: true,
                    message: format!("Connected ({target})"),
                    model,
                });
            }
            Ok(resp) if resp.status().as_u16() == 401 => {
                return Ok(RemoteConnectionStatus {
                    ok: false,
                    message: "Authentication failed (HTTP 401): check API key".to_string(),
                    model: None,
                });
            }
            Ok(_) => continue,
            Err(e) => {
                return Ok(RemoteConnectionStatus {
                    ok: false,
                    message: format!("Connection failed: {e}"),
                    model: None,
                });
            }
        }
    }

    Ok(RemoteConnectionStatus {
        ok: false,
        message: format!("Server at {base} did not respond to /health or /v1/models"),
        model: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_various_server_urls() {
        assert_eq!(
            normalize_transcriptions_url("192.168.1.50:8787"),
            "http://192.168.1.50:8787/v1/audio/transcriptions"
        );
        assert_eq!(
            normalize_transcriptions_url("http://192.168.1.50:8787/"),
            "http://192.168.1.50:8787/v1/audio/transcriptions"
        );
        assert_eq!(
            normalize_transcriptions_url("http://192.168.1.50:8787/v1"),
            "http://192.168.1.50:8787/v1/audio/transcriptions"
        );
        assert_eq!(
            normalize_transcriptions_url("http://192.168.1.50:8787/v1/audio/transcriptions"),
            "http://192.168.1.50:8787/v1/audio/transcriptions"
        );
        assert_eq!(
            normalize_transcriptions_url("http://192.168.1.50:8080/inference"),
            "http://192.168.1.50:8080/inference"
        );
    }

    #[test]
    fn wav_roundtrip_preserves_samples() {
        let samples = vec![0.0f32, 0.5, -0.5, 0.99, -0.99];
        let wav = encode_wav_bytes(&samples).unwrap();
        let decoded = decode_wav_bytes(&wav).unwrap();
        assert_eq!(decoded.len(), samples.len());
        for (a, b) in samples.iter().zip(decoded.iter()) {
            assert!((a - b).abs() < 0.001, "expected {a}, got {b}");
        }
    }

    #[test]
    fn parses_multipart_audio_and_language() {
        let wav = encode_wav_bytes(&[0.1, -0.2, 0.3]).unwrap();
        let boundary = "----HandyBoundary123";
        let mut body = Vec::new();
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\nru\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(&wav);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let (parsed_audio, parsed_lang) = parse_multipart_audio(&body, boundary).unwrap();
        assert_eq!(parsed_audio, wav);
        assert_eq!(parsed_lang.as_deref(), Some("ru"));
    }
}
