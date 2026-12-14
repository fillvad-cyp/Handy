//! macOS Touch Bar bidirectional audio-reactive OLED bridge (BarOS IPC v0.2/v0.3).
//!
//! Streams live state (`recording` / `transcribing` / `processing` / `hidden`),
//! recording `started_at`, 16-bin FFT audio levels, live partial streaming text,
//! and post-dictation preview strips to BarOS over `/tmp/touchbar-os.sock` (or
//! `$BAROS_SOCK`). Receives reverse `handy_action` events (`stop`, `cancel`,
//! `copy`, `undo`, ...) on a zero-idle-CPU background `libc::poll` thread.
//!
//! Whenever BarOS is reachable, Handy NEVER presents its standalone ObjC modal
//! Touch Bar (and explicitly dismisses it if fallback was previously active).
//! Whenever BarOS is not running, Handy falls back automatically to its native
//! standalone ObjC Touch Bar (`src-tauri/objc/touchbar.m`) with a 2-second
//! negative-probe backoff.

#[cfg(any(target_os = "macos", test))]
use std::fmt::Write as _;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum TouchBarState {
    Hidden = 0,
    Recording = 1,
    Transcribing = 2,
    Processing = 3,
}

#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Debug, PartialEq, Eq)]
enum HandyAction {
    Stop,
    Cancel,
    Copy,
    Undo,
    Preset(String),
    Style(String),
    Rewrite,
    Other {
        action: String,
        value: Option<String>,
    },
}

#[cfg(any(target_os = "macos", test))]
fn state_name(state: TouchBarState) -> &'static str {
    match state {
        TouchBarState::Hidden => "hidden",
        TouchBarState::Recording => "recording",
        TouchBarState::Transcribing => "transcribing",
        TouchBarState::Processing => "processing",
    }
}

#[cfg(any(target_os = "macos", test))]
fn append_json_escaped(buf: &mut String, input: &str) {
    for ch in input.chars() {
        match ch {
            '"' => buf.push_str("\\\""),
            '\\' => buf.push_str("\\\\"),
            '\n' => buf.push_str("\\n"),
            '\r' => buf.push_str("\\r"),
            '\t' => buf.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(buf, "\\u{:04x}", c as u32);
            }
            c => buf.push(c),
        }
    }
}

/// Normalizes multi-line/whitespace text into a clean single-line snippet,
/// keeping the beginning up to `max_chars` Unicode scalar values (for
/// post-dictation preview strips).
#[cfg(any(target_os = "macos", test))]
fn sanitize_single_line_head(input: &str, max_chars: usize) -> String {
    let mut normalized = String::new();
    let mut prev_space = false;
    let mut count = 0usize;
    let mut truncated = false;

    for ch in input.trim().chars() {
        let out_ch = if ch.is_whitespace() {
            if prev_space {
                continue;
            }
            prev_space = true;
            ' '
        } else {
            prev_space = false;
            ch
        };

        if count >= max_chars {
            truncated = true;
            break;
        }
        normalized.push(out_ch);
        count += 1;
    }

    if truncated {
        let trimmed_end = normalized.trim_end();
        let mut result = trimmed_end.to_string();
        result.push('…');
        result
    } else {
        normalized
    }
}

/// Normalizes multi-line/whitespace text into a clean single-line snippet,
/// keeping the latest `max_chars` Unicode scalar values (for live partial
/// streaming display on the Touch Bar).
#[cfg(any(target_os = "macos", test))]
fn sanitize_single_line_tail(input: &str, max_chars: usize) -> String {
    let mut normalized = String::new();
    let mut prev_space = false;
    for ch in input.trim().chars() {
        if ch.is_whitespace() {
            if !prev_space {
                normalized.push(' ');
                prev_space = true;
            }
        } else {
            normalized.push(ch);
            prev_space = false;
        }
    }

    let total_chars = normalized.chars().count();
    if total_chars <= max_chars {
        return normalized;
    }

    let skip = total_chars - max_chars;
    let start_byte = normalized
        .char_indices()
        .nth(skip)
        .map(|(idx, _)| idx)
        .unwrap_or(0);
    let tail = normalized[start_byte..].trim_start();
    let mut out = String::with_capacity(tail.len() + 3);
    out.push('…');
    out.push_str(tail);
    out
}

#[cfg(any(target_os = "macos", test))]
fn format_state_payload(
    buf: &mut String,
    state: TouchBarState,
    started_at: Option<f64>,
    post_preview: Option<&str>,
) {
    buf.clear();
    buf.push_str(r#"{"type":"handy","state":""#);
    buf.push_str(state_name(state));
    buf.push('"');

    if state == TouchBarState::Recording {
        if let Some(ts) = started_at.filter(|ts| ts.is_finite() && *ts > 0.0) {
            let _ = write!(buf, ",\"started_at\":{ts:.3}");
        }
    }

    if state == TouchBarState::Hidden {
        if let Some(preview) = post_preview.map(str::trim).filter(|s| !s.is_empty()) {
            buf.push_str(r#","post_preview":""#);
            append_json_escaped(buf, preview);
            buf.push('"');
        }
    }

    buf.push_str("}\n");
}

#[cfg(any(target_os = "macos", test))]
fn format_levels_payload(buf: &mut String, levels: &[f32]) {
    buf.clear();
    buf.push_str(r#"{"type":"handy","state":"recording","levels":["#);
    for i in 0..16 {
        if i > 0 {
            buf.push(',');
        }
        let raw = levels.get(i).copied().unwrap_or(0.0);
        let val = if raw.is_finite() {
            raw.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let _ = write!(buf, "{val:.3}");
    }
    buf.push_str("]}\n");
}

#[cfg(any(target_os = "macos", test))]
fn format_partial_payload(buf: &mut String, partial: &str) {
    buf.clear();
    buf.push_str(r#"{"type":"handy","partial":""#);
    append_json_escaped(buf, partial);
    buf.push_str("\"}\n");
}

/// Minimal zero-dependency cursor for parsing top-level string fields from a
/// single NDJSON object line without being confused by nested objects or
/// key-like substrings inside string values.
#[cfg(any(target_os = "macos", test))]
struct JsonCursor<'a> {
    src: &'a str,
    pos: usize,
}

#[cfg(any(target_os = "macos", test))]
impl<'a> JsonCursor<'a> {
    fn new(src: &'a str) -> Self {
        Self { src, pos: 0 }
    }

    fn peek(&self) -> Option<char> {
        self.src[self.pos..].chars().next()
    }

    fn next_char(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '\n' | '\r')) {
            self.next_char();
        }
    }

    fn parse_hex4(&mut self) -> Option<u16> {
        let mut val = 0u16;
        for _ in 0..4 {
            let digit = self.next_char()?.to_digit(16)? as u16;
            val = (val << 4) | digit;
        }
        Some(val)
    }

    fn parse_string(&mut self) -> Option<String> {
        if self.next_char()? != '"' {
            return None;
        }
        let mut out = String::new();
        while let Some(ch) = self.next_char() {
            match ch {
                '"' => return Some(out),
                '\\' => match self.next_char()? {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'b' => out.push('\u{0008}'),
                    'f' => out.push('\u{000C}'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let first = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&first) {
                            let saved = self.pos;
                            if self.next_char() == Some('\\') && self.next_char() == Some('u') {
                                if let Some(second) = self.parse_hex4() {
                                    if (0xDC00..=0xDFFF).contains(&second) {
                                        let combined = 0x10000
                                            + (((u32::from(first) - 0xD800) << 10)
                                                | (u32::from(second) - 0xDC00));
                                        out.push(
                                            char::from_u32(combined)
                                                .unwrap_or(char::REPLACEMENT_CHARACTER),
                                        );
                                        continue;
                                    }
                                }
                            }
                            self.pos = saved;
                            out.push(char::REPLACEMENT_CHARACTER);
                        } else {
                            out.push(
                                char::from_u32(u32::from(first))
                                    .unwrap_or(char::REPLACEMENT_CHARACTER),
                            );
                        }
                    }
                    _ => return None,
                },
                c => out.push(c),
            }
        }
        None
    }

    fn skip_value(&mut self, depth: usize) -> Option<()> {
        if depth > 32 {
            return None;
        }
        self.skip_ws();
        match self.peek()? {
            '"' => {
                self.parse_string()?;
                Some(())
            }
            '{' => {
                self.next_char();
                self.skip_ws();
                if self.peek() == Some('}') {
                    self.next_char();
                    return Some(());
                }
                loop {
                    self.skip_ws();
                    self.parse_string()?;
                    self.skip_ws();
                    if self.next_char()? != ':' {
                        return None;
                    }
                    self.skip_value(depth + 1)?;
                    self.skip_ws();
                    match self.next_char()? {
                        ',' => continue,
                        '}' => return Some(()),
                        _ => return None,
                    }
                }
            }
            '[' => {
                self.next_char();
                self.skip_ws();
                if self.peek() == Some(']') {
                    self.next_char();
                    return Some(());
                }
                loop {
                    self.skip_value(depth + 1)?;
                    self.skip_ws();
                    match self.next_char()? {
                        ',' => continue,
                        ']' => return Some(()),
                        _ => return None,
                    }
                }
            }
            _ => {
                let start = self.pos;
                while let Some(ch) = self.peek() {
                    if matches!(ch, ',' | '}' | ']' | ' ' | '\t' | '\n' | '\r') {
                        break;
                    }
                    self.next_char();
                }
                (self.pos > start).then_some(())
            }
        }
    }
}

#[cfg(any(target_os = "macos", test))]
fn parse_handy_action_line(line: &str) -> Option<HandyAction> {
    let mut cursor = JsonCursor::new(line);
    cursor.skip_ws();
    if cursor.next_char()? != '{' {
        return None;
    }

    let mut event: Option<String> = None;
    let mut action: Option<String> = None;
    let mut value: Option<String> = None;

    cursor.skip_ws();
    if cursor.peek() == Some('}') {
        return None;
    }

    loop {
        cursor.skip_ws();
        let key = cursor.parse_string()?;
        cursor.skip_ws();
        if cursor.next_char()? != ':' {
            return None;
        }
        cursor.skip_ws();

        let string_val = if cursor.peek() == Some('"') {
            Some(cursor.parse_string()?)
        } else {
            cursor.skip_value(1)?;
            None
        };

        if let Some(val) = string_val {
            match key.as_str() {
                "event" => event = Some(val),
                "action" => action = Some(val),
                "value" => value = Some(val),
                _ => {}
            }
        }

        cursor.skip_ws();
        match cursor.next_char()? {
            ',' => continue,
            '}' => break,
            _ => return None,
        }
    }

    if event.as_deref() != Some("handy_action") {
        return None;
    }
    let action = action?;
    match action.as_str() {
        "stop" => Some(HandyAction::Stop),
        "cancel" => Some(HandyAction::Cancel),
        "copy" => Some(HandyAction::Copy),
        "undo" => Some(HandyAction::Undo),
        "preset" => Some(HandyAction::Preset(value.unwrap_or_default())),
        "style" => Some(HandyAction::Style(value.unwrap_or_default())),
        "rewrite" => Some(HandyAction::Rewrite),
        _ => Some(HandyAction::Other { action, value }),
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{
        format_levels_payload, format_partial_payload, format_state_payload,
        parse_handy_action_line, sanitize_single_line_head, sanitize_single_line_tail, HandyAction,
        TouchBarState,
    };
    use std::io::{ErrorKind, Read as _, Write as _};
    use std::net::Shutdown;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::sync::{Mutex, OnceLock, RwLock};
    use std::thread;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    use tauri::AppHandle;
    use tauri_plugin_clipboard_manager::ClipboardExt as _;

    const DEFAULT_BAROS_SOCK: &str = "/tmp/touchbar-os.sock";
    const PROBE_BACKOFF: Duration = Duration::from_secs(2);
    const POST_PREVIEW_GUARD: Duration = Duration::from_secs(6);
    const MAX_RX_LINE_BYTES: usize = 16_384;
    const MAX_PREVIEW_CHARS: usize = 240;

    unsafe extern "C" {
        fn handy_touchbar_set_state(state: i32);
        fn handy_touchbar_update_levels(levels: *const f32, len: usize);
    }

    static APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();

    pub fn init(app_handle: AppHandle) {
        let _ = APP_HANDLE.set(app_handle);
    }

    fn app_handle() -> Option<&'static AppHandle> {
        APP_HANDLE.get()
    }

    fn last_transcript() -> &'static RwLock<Option<String>> {
        static LAST_TRANSCRIPT: OnceLock<RwLock<Option<String>>> = OnceLock::new();
        LAST_TRANSCRIPT.get_or_init(|| RwLock::new(None))
    }

    fn socket_path() -> String {
        std::env::var("BAROS_SOCK")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_BAROS_SOCK.to_string())
    }

    fn write_clipboard_via_pbcopy(text: &str) -> bool {
        use std::process::{Command, Stdio};

        let Ok(mut child) = Command::new("/usr/bin/pbcopy")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return false;
        };
        if let Some(mut stdin) = child.stdin.take() {
            if stdin.write_all(text.as_bytes()).is_err() {
                let _ = child.wait();
                return false;
            }
        }
        child.wait().is_ok_and(|status| status.success())
    }

    fn copy_last_transcript_to_clipboard(app: &AppHandle) {
        let cached = last_transcript().read().ok().and_then(|g| g.clone());
        if let Some(text) = cached.filter(|t| !t.trim().is_empty()) {
            match app.clipboard().write_text(text.as_str()) {
                Ok(()) => {
                    log::info!("Copied last completed transcript to clipboard via BarOS action");
                    return;
                }
                Err(err) => {
                    log::warn!(
                        "Clipboard plugin write failed during BarOS copy ({err}); falling back to pbcopy"
                    );
                    if write_clipboard_via_pbcopy(&text) {
                        log::info!("Copied last completed transcript via pbcopy fallback");
                        return;
                    }
                    log::error!("Failed to copy last transcript via pbcopy fallback");
                    return;
                }
            }
        }

        // Fall back to Handy's history-backed copy if no recent dictation was cached in memory.
        crate::tray::copy_last_transcript(app);
    }

    fn clear_post_preview_guard() {
        if let Ok(mut guard) = bridge().lock() {
            guard.post_preview_until = None;
        }
    }

    fn handle_baros_action(action: HandyAction) {
        match action {
            HandyAction::Cancel => {
                clear_post_preview_guard();
                if let Some(app) = app_handle() {
                    log::info!("BarOS Touch Bar requested cancel");
                    crate::utils::cancel_current_operation(app);
                } else {
                    log::warn!("BarOS requested cancel before touchbar::init() was called");
                }
            }
            HandyAction::Stop => {
                if let Some(app) = app_handle() {
                    log::info!("BarOS Touch Bar requested stop");
                    crate::actions::stop_active_recording(app);
                } else {
                    log::warn!("BarOS requested stop before touchbar::init() was called");
                }
            }
            HandyAction::Copy => {
                clear_post_preview_guard();
                if let Some(app) = app_handle() {
                    copy_last_transcript_to_clipboard(app);
                } else {
                    log::warn!("BarOS requested copy before touchbar::init() was called");
                }
            }
            HandyAction::Undo => {
                clear_post_preview_guard();
                log::info!("BarOS Touch Bar triggered undo on last dictation");
            }
            HandyAction::Preset(preset) => {
                log::debug!("BarOS Touch Bar switched Handy preset to '{preset}'");
            }
            HandyAction::Style(style) => {
                log::debug!("BarOS Touch Bar switched Handy display style to '{style}'");
            }
            HandyAction::Rewrite => {
                log::debug!("BarOS Touch Bar requested rewrite");
            }
            HandyAction::Other { action, value } => {
                if action == "dismiss" {
                    clear_post_preview_guard();
                }
                log::debug!("BarOS Touch Bar action '{action}' (value={value:?})");
            }
        }
    }

    /// Background reader thread using kernel `libc::poll(..., -1)` on the
    /// cloned non-blocking `UnixStream`. Keeps `O_NONBLOCK` untouched on the
    /// shared open file description so the audio-thread writer can NEVER block,
    /// while sleeping in the kernel at 0.0% idle CPU until BarOS pushes a
    /// `handy_action` line or closes the socket.
    fn spawn_action_reader(mut reader: UnixStream, conn_id: u64) {
        let _ = thread::Builder::new()
            .name("baros-ipc-rx".into())
            .spawn(move || {
                let fd = reader.as_raw_fd();
                let mut rx_buf: Vec<u8> = Vec::with_capacity(512);
                let mut chunk = [0u8; 512];

                loop {
                    let mut pfd = libc::pollfd {
                        fd,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    // SAFETY: `pfd` points to a single initialized `libc::pollfd`.
                    let ready = unsafe { libc::poll(&mut pfd, 1, -1) };
                    if ready < 0 {
                        if std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    }
                    if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
                        break;
                    }

                    let mut eof = false;
                    loop {
                        match reader.read(&mut chunk) {
                            Ok(0) => {
                                eof = true;
                                break;
                            }
                            Ok(n) => {
                                rx_buf.extend_from_slice(&chunk[..n]);
                                while let Some(nl) = rx_buf.iter().position(|&b| b == b'\n') {
                                    let line_bytes: Vec<u8> = rx_buf.drain(..=nl).collect();
                                    if let Ok(text) = std::str::from_utf8(&line_bytes) {
                                        let trimmed = text.trim();
                                        if let Some(action) = parse_handy_action_line(trimmed) {
                                            handle_baros_action(action);
                                        }
                                    }
                                }
                                if rx_buf.len() > MAX_RX_LINE_BYTES {
                                    rx_buf.clear();
                                }
                            }
                            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                            Err(_) => {
                                eof = true;
                                break;
                            }
                        }
                    }

                    if eof || (pfd.revents & libc::POLLHUP) != 0 {
                        break;
                    }
                }

                // Clear the dead socket if this reader still owns the active connection.
                if let Ok(mut guard) = bridge().lock() {
                    if guard.conn_id == conn_id {
                        guard.stream = None;
                        if guard.state == TouchBarState::Hidden {
                            // Allow immediate reconnect on the next session (e.g. BarOS restarted).
                            guard.last_probe = None;
                        } else {
                            // BarOS exited mid-session: seamlessly activate standalone fallback.
                            guard.last_probe = Some(Instant::now());
                            if !guard.fallback_active {
                                guard.fallback_active = true;
                                let active_state = guard.state as i32;
                                // SAFETY: dispatches AppKit presentation onto the main queue.
                                unsafe {
                                    handy_touchbar_set_state(active_state);
                                }
                            }
                        }
                    }
                }
            });
    }

    struct BarOsBridge {
        stream: Option<UnixStream>,
        conn_id: u64,
        last_probe: Option<Instant>,
        state: TouchBarState,
        recording_started_at: Option<f64>,
        post_preview_until: Option<Instant>,
        last_partial: Option<String>,
        fallback_active: bool,
        line_buf: String,
    }

    impl BarOsBridge {
        fn new() -> Self {
            Self {
                stream: None,
                conn_id: 0,
                last_probe: None,
                state: TouchBarState::Hidden,
                recording_started_at: None,
                post_preview_until: None,
                last_partial: None,
                fallback_active: false,
                line_buf: String::with_capacity(512),
            }
        }

        fn disconnect(&mut self) {
            if let Some(stream) = self.stream.take() {
                // Wake the background `libc::poll` reader immediately so it exits cleanly.
                let _ = stream.shutdown(Shutdown::Both);
            }
            self.last_probe = Some(Instant::now());
        }

        fn ensure_connected(&mut self) -> bool {
            if self.stream.is_some() {
                return true;
            }
            if let Some(last) = self.last_probe {
                if last.elapsed() < PROBE_BACKOFF {
                    return false;
                }
            }
            self.last_probe = Some(Instant::now());

            let path = socket_path();
            if !Path::new(&path).exists() {
                return false;
            }

            let Ok(mut stream) = UnixStream::connect(&path) else {
                return false;
            };

            // Prevent SIGPIPE even if a native framework alters process signal disposition.
            let one: libc::c_int = 1;
            // SAFETY: `stream` owns a valid Unix socket fd and `one` is an initialized `c_int`.
            unsafe {
                let _ = libc::setsockopt(
                    stream.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_NOSIGPIPE,
                    (&one as *const libc::c_int).cast(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                );
            }

            if stream.set_nonblocking(true).is_err() {
                return false;
            }

            // Subscribe immediately so reverse `handy_action` events arrive right away.
            match stream.write_all(b"{\"type\":\"subscribe\",\"events\":[\"handy\"]}\n") {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(_) => return false,
            }

            self.conn_id = self.conn_id.wrapping_add(1).max(1);
            let conn_id = self.conn_id;
            if let Ok(reader) = stream.try_clone() {
                spawn_action_reader(reader, conn_id);
            }
            self.stream = Some(stream);
            true
        }

        /// Writes `self.line_buf` non-blockingly.
        /// Returns `true` if BarOS owns the Touch Bar (sent, or cleanly dropped
        /// before any bytes were written under transient backpressure), or `false`
        /// if the connection is unavailable/broken and Handy should fall back.
        fn write_line_buf(&mut self) -> bool {
            let Some(stream) = self.stream.as_mut() else {
                return false;
            };
            let bytes = self.line_buf.as_bytes();
            if bytes.is_empty() {
                return true;
            }

            let mut written = 0usize;
            while written < bytes.len() {
                match stream.write(&bytes[written..]) {
                    Ok(0) => {
                        self.disconnect();
                        return false;
                    }
                    Ok(n) => {
                        written += n;
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        if written == 0 {
                            // Drop this single frame rather than blocking the audio thread.
                            return true;
                        }
                        // Partial write would corrupt NDJSON framing: reset cleanly.
                        self.disconnect();
                        return false;
                    }
                    Err(_) => {
                        self.disconnect();
                        return false;
                    }
                }
            }
            true
        }

        fn dismiss_fallback_if_needed(&mut self) {
            if self.fallback_active {
                self.fallback_active = false;
                // SAFETY: dispatches AppKit Touch Bar dismissal onto the main queue.
                unsafe {
                    handy_touchbar_set_state(TouchBarState::Hidden as i32);
                }
            }
        }
    }

    fn bridge() -> &'static Mutex<BarOsBridge> {
        static BRIDGE: OnceLock<Mutex<BarOsBridge>> = OnceLock::new();
        BRIDGE.get_or_init(|| Mutex::new(BarOsBridge::new()))
    }

    fn set_state_with_preview(state: TouchBarState, post_preview: Option<&str>) {
        let Ok(mut guard) = bridge().lock() else {
            return;
        };
        let b = &mut *guard;

        // `actions.rs` sends `set_completed_preview` (Hidden + post_preview) right
        // before calling `hide_recording_overlay` (which calls `set_state(Hidden)`).
        // Skip the redundant bare Hidden packet so BarOS keeps its 5.5s post-dictation
        // action strip alive.
        if state == TouchBarState::Hidden
            && post_preview.is_none()
            && b.state == TouchBarState::Hidden
            && b.post_preview_until
                .is_some_and(|until| Instant::now() < until)
        {
            b.dismiss_fallback_if_needed();
            return;
        }

        let prev_state = b.state;
        b.state = state;
        match state {
            TouchBarState::Recording => {
                b.post_preview_until = None;
                if prev_state != TouchBarState::Recording || b.recording_started_at.is_none() {
                    b.recording_started_at = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .ok()
                        .map(|d| d.as_secs_f64());
                    b.last_partial = None;
                }
            }
            TouchBarState::Transcribing | TouchBarState::Processing => {
                b.post_preview_until = None;
                b.recording_started_at = None;
            }
            TouchBarState::Hidden => {
                b.recording_started_at = None;
                b.last_partial = None;
                if post_preview.is_none() {
                    b.post_preview_until = None;
                }
            }
        }

        let had_existing_stream = b.stream.is_some();
        if b.ensure_connected() {
            format_state_payload(
                &mut b.line_buf,
                state,
                b.recording_started_at,
                post_preview,
            );
            if b.write_line_buf() {
                b.dismiss_fallback_if_needed();
                if state == TouchBarState::Hidden && post_preview.is_some() {
                    b.post_preview_until = Some(Instant::now() + POST_PREVIEW_GUARD);
                }
                return;
            }

            // If an already-open socket died while idle (e.g. BarOS restarted),
            // retry connecting once before ever falling back to the standalone bar.
            if had_existing_stream {
                b.last_probe = None;
                if b.ensure_connected() {
                    format_state_payload(
                        &mut b.line_buf,
                        state,
                        b.recording_started_at,
                        post_preview,
                    );
                    if b.write_line_buf() {
                        b.dismiss_fallback_if_needed();
                        if state == TouchBarState::Hidden && post_preview.is_some() {
                            b.post_preview_until = Some(Instant::now() + POST_PREVIEW_GUARD);
                        }
                        return;
                    }
                }
            }
        }

        // BarOS unavailable: fall back to Handy's standalone ObjC Touch Bar.
        b.post_preview_until = None;
        b.fallback_active = state != TouchBarState::Hidden;
        // SAFETY: `handy_touchbar_set_state` dispatches AppKit Touch Bar presentation
        // onto the main queue and accepts all `TouchBarState` discriminant values.
        unsafe {
            handy_touchbar_set_state(state as i32);
        }
    }

    pub fn set_state(state: TouchBarState) {
        set_state_with_preview(state, None);
    }

    pub fn set_partial_text(text: &str) {
        let sanitized = sanitize_single_line_tail(text, MAX_PREVIEW_CHARS);
        if sanitized.is_empty() {
            return;
        }
        let Ok(mut guard) = bridge().lock() else {
            return;
        };
        if guard.state == TouchBarState::Hidden || !guard.ensure_connected() {
            return;
        }
        if guard.last_partial.as_deref() == Some(sanitized.as_str()) {
            return;
        }
        guard.last_partial = Some(sanitized.clone());
        format_partial_payload(&mut guard.line_buf, &sanitized);
        let _ = guard.write_line_buf();
    }

    pub fn set_completed_preview(text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            set_state_with_preview(TouchBarState::Hidden, None);
            return;
        }

        // Store the full untruncated transcript so BarOS's Copy button copies everything.
        if let Ok(mut last) = last_transcript().write() {
            *last = Some(trimmed.to_string());
        }

        let preview = sanitize_single_line_head(trimmed, MAX_PREVIEW_CHARS);
        set_state_with_preview(TouchBarState::Hidden, Some(&preview));
    }

    pub fn update_levels(levels: &[f32]) {
        if levels.is_empty() {
            return;
        }
        // NEVER block the audio capture callback thread.
        let Ok(mut guard) = bridge().try_lock() else {
            return;
        };

        if guard.state == TouchBarState::Recording && guard.stream.is_some() {
            format_levels_payload(&mut guard.line_buf, levels);
            if guard.write_line_buf() {
                return;
            }

            // BarOS exited mid-recording: seamlessly activate standalone fallback.
            guard.fallback_active = true;
            // SAFETY: dispatches AppKit presentation onto the main queue.
            unsafe {
                handy_touchbar_set_state(TouchBarState::Recording as i32);
            }
        }

        if guard.fallback_active {
            // SAFETY: `levels` is a valid slice of `levels.len()` f32 elements and
            // `handy_touchbar_update_levels` copies them synchronously under a lock.
            unsafe {
                handy_touchbar_update_levels(levels.as_ptr(), levels.len());
            }
        }
    }
}

pub fn init(app_handle: tauri::AppHandle) {
    #[cfg(target_os = "macos")]
    macos::init(app_handle);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app_handle;
    }
}

pub fn set_state(state: TouchBarState) {
    #[cfg(target_os = "macos")]
    macos::set_state(state);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = state;
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn set_partial_text(text: &str) {
    #[cfg(target_os = "macos")]
    macos::set_partial_text(text);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = text;
    }
}

pub fn set_completed_preview(text: &str) {
    #[cfg(target_os = "macos")]
    macos::set_completed_preview(text);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = text;
    }
}

pub fn update_levels(levels: &[f32]) {
    #[cfg(target_os = "macos")]
    macos::update_levels(levels);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = levels;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_recording_payload_with_started_at() {
        let mut buf = String::new();
        format_state_payload(
            &mut buf,
            TouchBarState::Recording,
            Some(1734179400.25),
            None,
        );
        assert_eq!(
            buf,
            "{\"type\":\"handy\",\"state\":\"recording\",\"started_at\":1734179400.250}\n"
        );
    }

    #[test]
    fn formats_completed_preview_with_json_escaping() {
        let mut buf = String::new();
        format_state_payload(
            &mut buf,
            TouchBarState::Hidden,
            None,
            Some("He said \"ship\\it\"\nnow\t\x07"),
        );
        assert_eq!(
            buf,
            "{\"type\":\"handy\",\"state\":\"hidden\",\"post_preview\":\"He said \\\"ship\\\\it\\\"\\nnow\\t\\u0007\"}\n"
        );
    }

    #[test]
    fn formats_partial_text_payload() {
        let mut buf = String::new();
        format_partial_payload(&mut buf, "Ship \"Metal\" shader");
        assert_eq!(
            buf,
            "{\"type\":\"handy\",\"partial\":\"Ship \\\"Metal\\\" shader\"}\n"
        );
    }

    #[test]
    fn formats_levels_clamped_and_padded_to_16_bins() {
        let mut buf = String::new();
        format_levels_payload(&mut buf, &[f32::NAN, -0.5, 0.5, 1.8]);
        assert_eq!(
            buf,
            "{\"type\":\"handy\",\"state\":\"recording\",\"levels\":[0.000,0.000,0.500,1.000,0.000,0.000,0.000,0.000,0.000,0.000,0.000,0.000,0.000,0.000,0.000,0.000]}\n"
        );
    }

    #[test]
    fn parses_baros_handy_actions() {
        assert_eq!(
            parse_handy_action_line(r#"{"event":"handy_action","action":"stop"}"#),
            Some(HandyAction::Stop)
        );
        assert_eq!(
            parse_handy_action_line(r#"{"action":"cancel","event":"handy_action"}"#),
            Some(HandyAction::Cancel)
        );
        assert_eq!(
            parse_handy_action_line(r#"{"event":"handy_action","action":"copy","value":"hello"}"#),
            Some(HandyAction::Copy)
        );
        assert_eq!(
            parse_handy_action_line(r#"{"event":"handy_action","action":"undo"}"#),
            Some(HandyAction::Undo)
        );
        assert_eq!(
            parse_handy_action_line(r#"{"event":"handy_action","action":"preset","value":"EN"}"#),
            Some(HandyAction::Preset("EN".to_string()))
        );
        assert_eq!(
            parse_handy_action_line(r#"{"event":"handy_action","action":"style","value":"edge"}"#),
            Some(HandyAction::Style("edge".to_string()))
        );
    }

    #[test]
    fn ignores_non_handy_events_and_nested_spoofed_keys() {
        assert_eq!(
            parse_handy_action_line(r#"{"event":"layer_changed","action":"stop"}"#),
            None
        );
        assert_eq!(
            parse_handy_action_line(
                r#"{"value":"\"action\":\"cancel\"","event":"handy_action","action":"copy"}"#
            ),
            Some(HandyAction::Copy)
        );
        assert_eq!(
            parse_handy_action_line(
                r#"{"meta":{"action":"cancel"},"event":"handy_action","action":"stop","value":null}"#
            ),
            Some(HandyAction::Stop)
        );
    }

    #[test]
    fn sanitizes_head_and_tail_unicode_safely() {
        assert_eq!(
            sanitize_single_line_head("  hello\n\tworld   again ", 11),
            "hello world…"
        );
        assert_eq!(
            sanitize_single_line_tail("  hello\n\tworld   again ", 11),
            "…world again"
        );
        assert_eq!(sanitize_single_line_head("привет мир", 6), "привет…");
    }
}
