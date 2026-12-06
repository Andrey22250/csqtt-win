//! VK login via system Chromium browser (CDP) with WebView2 fallback and manual URL/token import.

#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::webview::{self, Action, Options, WebCtl, WebEvent, WebViewError};

// Constants matching LaLune / focsq / Android csqtt.
pub const VK_APP_ID: i32 = 7793118;
pub const VK_CLIENT_ID: &str = "7793118";
pub const VK_OAUTH_SCOPE: i32 = 1073737727;
pub const VK_OAUTH_REDIRECT_URI: &str = "https://oauth.vk.ru/blank.html";
pub const VK_LOGIN_URL: &str = "https://vk.ru/";
pub const VK_WARMUP_URL: &str = "https://vk.com/";

/// OAuth authorization URL (desktop page flow, same as LaLune and focsq).
pub const VK_OAUTH_AUTH_URL: &str = concat!(
    "https://oauth.vk.ru/authorize",
    "?client_id=7793118",
    "&scope=1073737727",
    "&redirect_uri=https%3A%2F%2Foauth.vk.ru%2Fblank.html",
    "&display=page",
    "&response_type=token",
    "&revoke=1",
    "&v=5.199"
);

/// Kept for backwards compatibility with older references; points to desktop OAuth flow.
pub const VK_TOKEN_SCRAPER_URL: &str = VK_OAUTH_AUTH_URL;

/// Domains to inspect for login session cookies (`remixsid`).
pub const VK_COOKIE_DOMAINS: [&str; 8] = [
    "https://vk.com/",
    "https://vk.ru/",
    "https://id.vk.ru/",
    "https://id.vk.com/",
    "https://login.vk.com/",
    "https://login.vk.ru/",
    "https://m.vk.com/",
    "https://m.vk.ru/",
];

pub const AUTH_TIMEOUT: Duration = Duration::from_secs(300); // 5 minutes
pub const AUTH_TICK_INTERVAL: Duration = Duration::from_millis(500);
pub const AUTH_WARMUP_DELAY: Duration = Duration::from_secs(4);
pub const CDP_POLL_INTERVAL: Duration = Duration::from_millis(500);
pub const CDP_START_TIMEOUT: Duration = Duration::from_secs(15);
pub const MAX_SILENT_RESTARTS: usize = 2;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct VkAuthPayload {
    pub access_token: String,
    pub user_id: String,
    pub expires_in: i64,
    /// Any other field Android's VkAuthPayload carries, as (name, value).
    pub extra: Vec<(String, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VkAuthPhase {
    Login,
    Token,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UrlClassification {
    /// Target URL has access_token parameter in fragment or query.
    AccessToken(String),
    /// Host is oauth.vk.com/ru or vkhost.github.io and has payload= in fragment.
    SilentPayload(String),
    /// Target URL has error parameter in fragment or query.
    OAuthError {
        error: String,
        description: Option<String>,
    },
    /// Redirect to main feed (/feed).
    LoginFeed,
    /// Other unclassified URL.
    Other,
}

/// Percent-decodes a URL-encoded string, decoding '+' as space.
pub fn url_decode(s: &str) -> String {
    let mut bytes = Vec::with_capacity(s.len());
    let raw = s.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        match raw[i] {
            b'%' if i + 2 < raw.len() => {
                if let (Some(h1), Some(h2)) = (hex_digit(raw[i + 1]), hex_digit(raw[i + 2])) {
                    bytes.push((h1 << 4) | h2);
                    i += 3;
                } else {
                    bytes.push(b'%');
                    i += 1;
                }
            }
            b'+' => {
                bytes.push(b' ');
                i += 1;
            }
            b => {
                bytes.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Extracts the fragment (#...) from a URL without the leading '#'.
pub fn extract_fragment(url: &str) -> Option<&str> {
    url.find('#').map(|idx| &url[idx + 1..])
}

/// Extracts query parameters (?...) from a URL without the leading '?' and before any '#'.
pub fn extract_query(url: &str) -> Option<&str> {
    let q_start = url.find('?')?;
    let query_part = &url[q_start + 1..];
    if let Some(hash_pos) = query_part.find('#') {
        Some(&query_part[..hash_pos])
    } else {
        Some(query_part)
    }
}

/// Extracts the host from a URL.
pub fn extract_host(url: &str) -> Option<&str> {
    let without_scheme = if let Some(idx) = url.find("://") {
        &url[idx + 3..]
    } else {
        url
    };
    let end = without_scheme
        .find(|c| c == '/' || c == '?' || c == '#' || c == ':')
        .unwrap_or(without_scheme.len());
    let host = &without_scheme[..end];
    if host.is_empty() {
        None
    } else {
        Some(host)
    }
}

/// Extracts the path from a URL.
pub fn extract_path(url: &str) -> &str {
    let without_scheme = if let Some(idx) = url.find("://") {
        &url[idx + 3..]
    } else {
        url
    };
    if let Some(slash_idx) = without_scheme.find('/') {
        let after_slash = &without_scheme[slash_idx..];
        let end = after_slash
            .find(|c| c == '?' || c == '#')
            .unwrap_or(after_slash.len());
        &after_slash[..end]
    } else {
        "/"
    }
}

/// Parses key-value pairs separated by '&' and '=' from a fragment or query string.
pub fn parse_fragment_params(fragment: &str) -> Vec<(String, String)> {
    let mut result = Vec::new();
    for part in fragment.split('&') {
        if part.is_empty() {
            continue;
        }
        if let Some(eq) = part.find('=') {
            if eq > 0 {
                let key = url_decode(&part[..eq]);
                let val = url_decode(&part[eq + 1..]);
                result.push((key, val));
            }
        }
    }
    result
}

/// Builds a VkAuthPayload from parsed key-value parameters.
/// Fields other than token, user_id, and expires_in are preserved in `extra`.
pub fn build_payload(params: &[(String, String)]) -> Result<VkAuthPayload, String> {
    let mut token = None;
    let mut user_id = String::new();
    let mut expires_in = 0i64;
    let mut extra = Vec::new();

    for (k, v) in params {
        match k.as_str() {
            "access_token" => token = Some(v.clone()),
            "user_id" => user_id = v.clone(),
            "expires_in" => expires_in = v.parse::<i64>().unwrap_or(0),
            _ => extra.push((k.clone(), v.clone())),
        }
    }

    let token = match token {
        Some(t) if !t.is_empty() => t,
        _ => return Err("Не удалось извлечь access_token из URL".to_string()),
    };

    Ok(VkAuthPayload {
        access_token: token,
        user_id,
        expires_in,
        extra,
    })
}

/// Classifies a URL encountered during navigation or monitor ticks.
pub fn classify_url(url: &str) -> UrlClassification {
    let fragment = extract_fragment(url).unwrap_or("");
    let query = extract_query(url).unwrap_or("");

    // 1. Check access token in fragment or query
    if fragment.contains("access_token=") {
        return UrlClassification::AccessToken(fragment.to_string());
    }
    if query.contains("access_token=") {
        return UrlClassification::AccessToken(query.to_string());
    }

    // 2. Check silent payload in fragment
    if fragment.starts_with("payload=") || fragment.contains("&payload=") {
        let host = extract_host(url).unwrap_or("");
        if host == "oauth.vk.com" || host == "oauth.vk.ru" || host == "vkhost.github.io" {
            let payload_str = if let Some(p) = fragment.strip_prefix("payload=") {
                p
            } else if let Some(idx) = fragment.find("&payload=") {
                &fragment[idx + 9..]
            } else {
                fragment
            };
            let payload_json_enc = payload_str.split('&').next().unwrap_or(payload_str);
            return UrlClassification::SilentPayload(payload_json_enc.to_string());
        }
    }

    // 3. Check OAuth error in fragment or query
    if fragment.contains("error=") || query.contains("error=") {
        let target = if fragment.contains("error=") { fragment } else { query };
        let params = parse_fragment_params(target);
        let error = params
            .iter()
            .find(|(k, _)| k == "error")
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| "unknown_error".to_string());
        let description = params
            .iter()
            .find(|(k, _)| k == "error_description")
            .map(|(_, v)| v.clone());
        return UrlClassification::OAuthError { error, description };
    }

    // 4. Check login feed redirect
    let path = extract_path(url);
    if path.starts_with("/feed") {
        return UrlClassification::LoginFeed;
    }

    UrlClassification::Other
}

/// Checks whether a `payload=` fragment value indicates a VK ID `silent_token`.
pub fn is_silent_token_payload(payload_str: &str) -> bool {
    let decoded = url_decode(payload_str);
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&decoded) {
        if val.get("type").and_then(|t| t.as_str()) == Some("silent_token") {
            return true;
        }
    }
    let lower = decoded.to_ascii_lowercase();
    lower.contains("silent_token")
}

/// Parses manual user input from Variant C: either a full redirect URL
/// (`https://oauth.vk.ru/blank.html#access_token=...`), a fragment/query string
/// (`access_token=...`), or a bare VK access token (`vk1.a...`).
pub fn parse_manual_token_input(raw: &str) -> Result<VkAuthPayload, String> {
    let trimmed = raw.trim().trim_matches('"').trim_matches('\'').trim();
    if trimmed.is_empty() {
        return Err("Вставьте ссылку из браузера или токен VK".to_string());
    }

    // 1. URL or fragment/query containing access_token / error / silent_token
    if trimmed.contains("access_token=")
        || trimmed.contains("error=")
        || trimmed.contains("payload=")
        || trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
    {
        match classify_url(trimmed) {
            UrlClassification::AccessToken(fragment_or_query) => {
                let params = parse_fragment_params(&fragment_or_query);
                return build_payload(&params);
            }
            UrlClassification::SilentPayload(payload_str) if is_silent_token_payload(&payload_str) => {
                return Err(
                    "VK вернул silent_token вместо access_token. Откройте https://vk.com/ в этом же браузере, затем снова перейдите по ссылке входа и нажмите «Продолжить»."
                        .to_string(),
                );
            }
            UrlClassification::OAuthError { error, description } => {
                let msg = description.unwrap_or(error);
                return Err(format!("Ошибка авторизации VK: {msg}"));
            }
            _ => {
                if trimmed.contains("access_token=") {
                    let params = parse_fragment_params(trimmed);
                    return build_payload(&params);
                }
                return Err(
                    "В вставленной ссылке нет access_token. Дождитесь перехода на blank.html#access_token=... и скопируйте полный адрес из адресной строки."
                        .to_string(),
                );
            }
        }
    }

    // 2. Bare access token (no whitespace, reasonable length)
    if trimmed.chars().any(char::is_whitespace) {
        return Err("Токен не должен содержать пробелы. Вставьте ссылку blank.html#access_token=... целиком.".to_string());
    }
    if trimmed.len() < 20 {
        return Err("Слишком короткое значение для токена VK.".to_string());
    }
    Ok(VkAuthPayload {
        access_token: trimmed.to_string(),
        user_id: String::new(),
        expires_in: 0,
        extra: Vec::new(),
    })
}

/// Persistent profile directory for the system Chromium browser (`%LOCALAPPDATA%\csqtt-win\vk-browser-profile`).
pub fn browser_profile_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("csqtt-win").join("vk-browser-profile")
}

/// Finds an installed Chromium-based browser on Windows for CDP login.
pub fn find_chromium_browser() -> Option<(&'static str, PathBuf)> {
    let pf = std::env::var_os("ProgramFiles").map(PathBuf::from);
    let pf86 = std::env::var_os("ProgramFiles(x86)").map(PathBuf::from);
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);

    let candidates: [(&str, Option<PathBuf>, &str); 9] = [
        ("Microsoft Edge", pf86.clone(), r"Microsoft\Edge\Application\msedge.exe"),
        ("Microsoft Edge", pf.clone(), r"Microsoft\Edge\Application\msedge.exe"),
        ("Microsoft Edge", local.clone(), r"Microsoft\Edge\Application\msedge.exe"),
        ("Google Chrome", pf.clone(), r"Google\Chrome\Application\chrome.exe"),
        ("Google Chrome", pf86.clone(), r"Google\Chrome\Application\chrome.exe"),
        ("Google Chrome", local.clone(), r"Google\Chrome\Application\chrome.exe"),
        ("Brave", pf, r"BraveSoftware\Brave-Browser\Application\brave.exe"),
        ("Brave", local.clone(), r"BraveSoftware\Brave-Browser\Application\brave.exe"),
        ("Yandex Browser", local, r"Yandex\YandexBrowser\Application\browser.exe"),
    ];

    for (name, root, rel) in candidates {
        if let Some(root_path) = root {
            let full = root_path.join(rel);
            if full.is_file() {
                return Some((name, full));
            }
        }
    }
    None
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn has_exited(&mut self) -> bool {
        if let Some(child) = self.0.as_mut() {
            matches!(child.try_wait(), Ok(Some(_)))
        } else {
            true
        }
    }

    fn shutdown(&mut self) {
        if let Some(mut child) = self.0.take() {
            #[cfg(windows)]
            {
                let _ = Command::new("taskkill")
                    .args(["/PID", &child.id().to_string(), "/T", "/F"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Parses `ws://127.0.0.1:<port>/devtools/page/<id>` into `(SocketAddr, path)`.
pub fn parse_cdp_ws_url(ws_url: &str) -> Option<(SocketAddr, String)> {
    let rest = ws_url.strip_prefix("ws://")?;
    let slash = rest.find('/')?;
    let host_port = &rest[..slash];
    let path = &rest[slash..];
    let addr: SocketAddr = if host_port.starts_with("localhost:") {
        let port = host_port.strip_prefix("localhost:")?.parse::<u16>().ok()?;
        SocketAddr::from(([127, 0, 0, 1], port))
    } else {
        host_port.parse().ok()?
    };
    Some((addr, path.to_string()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdpTarget {
    pub url: String,
    pub ws_url: Option<String>,
}

/// Extracts `type == "page"` targets from a `/json/list` JSON array.
pub fn extract_cdp_page_targets(val: &serde_json::Value) -> Vec<CdpTarget> {
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter(|item| item.get("type").and_then(|v| v.as_str()) == Some("page"))
        .filter_map(|item| {
            let url = item.get("url").and_then(|v| v.as_str())?.to_string();
            let ws_url = item
                .get("webSocketDebuggerUrl")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            Some(CdpTarget { url, ws_url })
        })
        .collect()
}

fn cdp_http_get_json(port: u16, path: &str) -> Result<serde_json::Value, String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))
        .map_err(|e| format!("CDP connect: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("CDP write: {e}"))?;

    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = stream
            .read(&mut chunk)
            .map_err(|e| format!("CDP read headers: {e}"))?;
        if n == 0 {
            return Err("CDP: соединение закрыто до получения заголовков".to_string());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > 64 * 1024 {
            return Err("CDP: слишком большие HTTP-заголовки".to_string());
        }
    };

    let headers_str = String::from_utf8_lossy(&buf[..header_end]);
    let content_length = headers_str
        .lines()
        .find_map(|line| {
            let (name, val) = line.split_once(':')?;
            if name.trim().eq_ignore_ascii_case("content-length") {
                val.trim().parse::<usize>().ok()
            } else {
                None
            }
        });

    let body_start = header_end + 4;
    if let Some(len) = content_length {
        while buf.len() - body_start < len {
            let n = stream
                .read(&mut chunk)
                .map_err(|e| format!("CDP read body: {e}"))?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let body_end = (body_start + len).min(buf.len());
        serde_json::from_slice(&buf[body_start..body_end]).map_err(|e| format!("CDP JSON: {e}"))
    } else {
        let _ = stream.read_to_end(&mut buf);
        serde_json::from_slice(&buf[body_start..]).map_err(|e| format!("CDP JSON: {e}"))
    }
}

/// Sends a single CDP command over localhost RFC 6455 WebSocket.
fn cdp_ws_send_command(ws_url: &str, payload_json: &str) -> Result<(), String> {
    let (addr, path) =
        parse_cdp_ws_url(ws_url).ok_or_else(|| "Некорректный CDP WebSocket URL".to_string())?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))
        .map_err(|e| format!("CDP WS connect: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    let handshake = format!(
        "GET {path} HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n"
    );
    stream
        .write_all(handshake.as_bytes())
        .map_err(|e| format!("CDP WS handshake write: {e}"))?;

    let mut resp = [0u8; 1024];
    let n = stream
        .read(&mut resp)
        .map_err(|e| format!("CDP WS handshake read: {e}"))?;
    let header = String::from_utf8_lossy(&resp[..n]);
    if !header.starts_with("HTTP/1.1 101") {
        return Err("CDP WS handshake отклонён".to_string());
    }

    let data = payload_json.as_bytes();
    let mask = [0x37u8, 0xfa, 0x21, 0x3d];

    let mut frame = Vec::with_capacity(data.len() + 14);
    frame.push(0x81); // FIN + text opcode
    if data.len() < 126 {
        frame.push(0x80 | (data.len() as u8));
    } else if data.len() <= u16::MAX as usize {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(data.len() as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(data.len() as u64).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (i, &b) in data.iter().enumerate() {
        frame.push(b ^ mask[i % 4]);
    }

    stream
        .write_all(&frame)
        .map_err(|e| format!("CDP WS frame write: {e}"))?;
    let _ = stream.flush();
    let mut ack = [0u8; 512];
    let _ = stream.read(&mut ack);
    Ok(())
}

/// Sends a CDP `Page.navigate` command over localhost RFC 6455 WebSocket.
fn cdp_ws_navigate(ws_url: &str, target_url: &str) -> Result<(), String> {
    let payload = serde_json::json!({
        "id": 1,
        "method": "Page.navigate",
        "params": { "url": target_url }
    })
    .to_string();
    cdp_ws_send_command(ws_url, &payload)
}

fn cdp_close_browser(port: u16) {
    let Ok(version) = cdp_http_get_json(port, "/json/version") else {
        return;
    };
    let Some(ws_url) = version.get("webSocketDebuggerUrl").and_then(|v| v.as_str()) else {
        return;
    };
    let _ = cdp_ws_send_command(ws_url, r#"{"id":1,"method":"Browser.close"}"#);
}

fn wait_for_devtools_port(
    profile_dir: &Path,
    _guard: &mut ChildGuard,
    timeout: Duration,
) -> Result<u16, String> {
    let port_file = profile_dir.join("DevToolsActivePort");
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(content) = std::fs::read_to_string(&port_file) {
            if let Some(first_line) = content.lines().next() {
                if let Ok(port) = first_line.trim().parse::<u16>() {
                    if port > 0 {
                        return Ok(port);
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    Err("Браузер не открыл локальный порт отладки за 15 секунд".to_string())
}

fn is_vk_oauth_host(url: &str) -> bool {
    let Some(host) = extract_host(url) else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    lower == "vk.com"
        || lower.ends_with(".vk.com")
        || lower == "vk.ru"
        || lower.ends_with(".vk.ru")
        || lower == "vkhost.github.io"
}

fn poll_cdp_for_token(
    port: u16,
    timeout: Duration,
    poll_interval: Duration,
    warmup_delay: Duration,
    is_process_exited: &mut dyn FnMut() -> bool,
    on_step: &mut dyn FnMut(&str),
) -> Result<VkAuthPayload, String> {
    let deadline = Instant::now() + timeout;
    let mut silent_restarts = 0usize;
    let mut seen_page = false;
    let mut empty_polls = 0u8;
    let mut conn_failures = 0u8;

    while Instant::now() < deadline {
        match cdp_http_get_json(port, "/json/list") {
            Ok(json) => {
            conn_failures = 0;
            let targets = extract_cdp_page_targets(&json);
            if !targets.is_empty() {
                seen_page = true;
                empty_polls = 0;
            } else if seen_page {
                empty_polls = empty_polls.saturating_add(1);
                if empty_polls >= 3 {
                    return Err("Авторизация отменена пользователем".to_string());
                }
            }

            for target in &targets {
                if !is_vk_oauth_host(&target.url) {
                    continue;
                }
                match classify_url(&target.url) {
                    UrlClassification::AccessToken(fragment_or_query) => {
                        let params = parse_fragment_params(&fragment_or_query);
                        let payload = build_payload(&params)?;
                        on_step("Токен VK получен");
                        return Ok(payload);
                    }
                    UrlClassification::SilentPayload(payload_str)
                        if is_silent_token_payload(&payload_str) =>
                    {
                        if silent_restarts >= MAX_SILENT_RESTARTS {
                            return Err(
                                "VK повторно вернул silent_token вместо access_token. Попробуйте войти через «Свой браузер»."
                                    .to_string(),
                            );
                        }
                        silent_restarts += 1;
                        on_step("Активация сессии на vk.com и повторный запрос токена…");
                        if let Some(ws) = target.ws_url.as_deref() {
                            if let Err(e) = cdp_ws_navigate(ws, VK_WARMUP_URL) {
                                on_step(&format!("Предупреждение CDP: {e}"));
                            }
                            std::thread::sleep(warmup_delay);
                            if let Err(e) = cdp_ws_navigate(ws, VK_OAUTH_AUTH_URL) {
                                on_step(&format!("Предупреждение CDP: {e}"));
                            }
                            std::thread::sleep(warmup_delay.min(Duration::from_millis(1500)));
                        }
                        break;
                    }
                    UrlClassification::LoginFeed
                        if silent_restarts < MAX_SILENT_RESTARTS =>
                    {
                        if let Some(ws) = target.ws_url.as_deref() {
                            silent_restarts += 1;
                            on_step("Сессия VK активна, переход к получению токена…");
                            if let Err(e) = cdp_ws_navigate(ws, VK_OAUTH_AUTH_URL) {
                                on_step(&format!("Предупреждение CDP: {e}"));
                            }
                            std::thread::sleep(warmup_delay.min(Duration::from_millis(800)));
                            break;
                        }
                    }
                    UrlClassification::OAuthError { error, description } => {
                        let msg = description.unwrap_or(error);
                        return Err(format!("Ошибка авторизации VK: {msg}"));
                    }
                    _ => {}
                }
            }
            }
            Err(_) if seen_page => {
                conn_failures = conn_failures.saturating_add(1);
                if conn_failures >= 4 {
                    return Err("Авторизация отменена пользователем".to_string());
                }
            }
            Err(_) => {}
        }

        std::thread::sleep(poll_interval);
    }

    Err("Тайм-аут ожидания access_token".to_string())
}

fn login_via_system_browser(
    browser_name: &str,
    browser_exe: &Path,
    on_step: &mut dyn FnMut(&str),
) -> Result<VkAuthPayload, String> {
    let profile_dir = browser_profile_dir();
    std::fs::create_dir_all(&profile_dir)
        .map_err(|e| format!("Не удалось создать папку профиля браузера: {e}"))?;
    let _ = std::fs::remove_file(profile_dir.join("DevToolsActivePort"));

    on_step(&format!("Открытие {browser_name} для входа в VK…"));

    let mut cmd = Command::new(browser_exe);
    cmd.arg(format!("--user-data-dir={}", profile_dir.display()))
        .arg("--edge-skip-compat-layer-relaunch")
        .arg("--remote-debugging-port=0")
        .arg("--remote-allow-origins=*")
        .arg(format!("--app={VK_OAUTH_AUTH_URL}"))
        .arg("--window-size=520,740")
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-blink-features=AutomationControlled")
        .arg("--lang=ru-RU")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let child = cmd
        .spawn()
        .map_err(|e| format!("Не удалось запустить {browser_name}: {e}"))?;
    let mut guard = ChildGuard::new(child);

    let port = wait_for_devtools_port(&profile_dir, &mut guard, CDP_START_TIMEOUT)?;
    on_step("Войдите в VK в открывшемся окне браузера…");

    let result = poll_cdp_for_token(
        port,
        AUTH_TIMEOUT,
        CDP_POLL_INTERVAL,
        AUTH_WARMUP_DELAY,
        &mut || false,
        on_step,
    );
    cdp_close_browser(port);
    guard.shutdown();
    result
}

fn handle_webview_url(
    url: &str,
    ctl: &mut dyn WebCtl,
    on_step: &mut dyn FnMut(&str),
    outcome: &mut Option<Result<VkAuthPayload, String>>,
    silent_restarts: &mut usize,
    warmup_resume_at: &mut Option<Instant>,
    last_url: &mut Option<String>,
) -> Action {
    *last_url = Some(url.to_string());
    if !is_vk_oauth_host(url) {
        return Action::Continue;
    }
    match classify_url(url) {
        UrlClassification::AccessToken(fragment_or_query) => {
            let params = parse_fragment_params(&fragment_or_query);
            match build_payload(&params) {
                Ok(payload) => {
                    on_step("Токен VK получен");
                    *outcome = Some(Ok(payload));
                    Action::Finish("ok".to_string())
                }
                Err(e) => {
                    *outcome = Some(Err(e));
                    Action::Finish("error".to_string())
                }
            }
        }
        UrlClassification::SilentPayload(payload_str) if is_silent_token_payload(&payload_str) => {
            if warmup_resume_at.is_some() {
                return Action::Continue;
            }
            if *silent_restarts >= MAX_SILENT_RESTARTS {
                *outcome = Some(Err(
                    "VK повторно вернул silent_token вместо access_token. Попробуйте войти через «Свой браузер»."
                        .to_string(),
                ));
                return Action::Finish("error".to_string());
            }
            *silent_restarts += 1;
            on_step("Активация сессии на vk.com и повторный запрос токена…");
            ctl.navigate(VK_WARMUP_URL);
            *warmup_resume_at = Some(Instant::now() + AUTH_WARMUP_DELAY);
            Action::Continue
        }
        UrlClassification::OAuthError { error, description } => {
            let msg = description.unwrap_or(error);
            *outcome = Some(Err(format!("Ошибка авторизации VK: {msg}")));
            Action::Finish("error".to_string())
        }
        _ => Action::Continue,
    }
}

/// WebView2 fallback when no system Chromium browser is installed.
/// Uses the same direct `oauth.vk.ru/authorize?display=page` + `vk.com` warm-up flow as focsq.
fn login_via_webview(on_step: &mut dyn FnMut(&str)) -> Result<VkAuthPayload, String> {
    let options = Options {
        title: "Вход в VK".to_string(),
        url: VK_OAUTH_AUTH_URL.to_string(),
        width: 500,
        height: 720,
        visible: true,
        user_agent: None,
        init_scripts: Vec::new(),
        intercept_filters: Vec::new(),
        profile: "vk".to_string(),
        timeout: AUTH_TIMEOUT,
        tick: Some(AUTH_TICK_INTERVAL),
    };

    let mut outcome: Option<Result<VkAuthPayload, String>> = None;
    let mut silent_restarts = 0usize;
    let mut warmup_resume_at: Option<Instant> = None;
    let mut last_url: Option<String> = None;
    let mut failed_at: Option<Instant> = None;

    let mut handler = |event: WebEvent, ctl: &mut dyn WebCtl| -> Action {
        match event {
            WebEvent::Ready => {
                on_step("Войдите в VK в открывшемся окне…");
                Action::Continue
            }
            WebEvent::NavigationStarting { url } => {
                failed_at = None;
                handle_webview_url(
                    &url,
                    ctl,
                    on_step,
                    &mut outcome,
                    &mut silent_restarts,
                    &mut warmup_resume_at,
                    &mut last_url,
                )
            }
            WebEvent::NavigationCompleted { url, success, http_status: _ } => {
                if success {
                    failed_at = None;
                }
                let action = handle_webview_url(
                    &url,
                    ctl,
                    on_step,
                    &mut outcome,
                    &mut silent_restarts,
                    &mut warmup_resume_at,
                    &mut last_url,
                );
                if action != Action::Continue {
                    action
                } else if !success && !url.contains("blank.html") && outcome.is_none() {
                    failed_at.get_or_insert_with(Instant::now);
                    Action::Continue
                } else {
                    Action::Continue
                }
            }
            WebEvent::Tick => {
                if let Some(at) = failed_at {
                    if at.elapsed() >= Duration::from_secs(6) && outcome.is_none() {
                        outcome = Some(Err(
                            "Не удалось открыть страницу авторизации VK — проверьте интернет".to_string(),
                        ));
                        return Action::Finish("error".to_string());
                    }
                }
                if let Some(resume_at) = warmup_resume_at {
                    if Instant::now() >= resume_at {
                        warmup_resume_at = None;
                        last_url = None;
                        ctl.navigate(VK_OAUTH_AUTH_URL);
                        return Action::Continue;
                    }
                }
                let current = ctl.current_url();
                if !current.is_empty() && last_url.as_deref() != Some(&current) {
                    return handle_webview_url(
                        &current,
                        ctl,
                        on_step,
                        &mut outcome,
                        &mut silent_restarts,
                        &mut warmup_resume_at,
                        &mut last_url,
                    );
                }
                Action::Continue
            }
            WebEvent::Closed => {
                if outcome.is_none() {
                    outcome = Some(Err("Авторизация отменена пользователем".to_string()));
                }
                Action::Finish("closed".to_string())
            }
            _ => Action::Continue,
        }
    };

    match webview::run(options, &mut handler) {
        Ok(_) => outcome.unwrap_or_else(|| Err("Авторизация не завершена".to_string())),
        Err(WebViewError::Closed) => {
            outcome.unwrap_or_else(|| Err("Авторизация отменена пользователем".to_string()))
        }
        Err(WebViewError::Timeout) => Err("Тайм-аут ожидания access_token".to_string()),
        Err(WebViewError::Runtime(m)) => Err(format!("Ошибка среды WebView2: {m}")),
        Err(WebViewError::Other(m)) => outcome.unwrap_or_else(|| Err(m)),
    }
}

/// Opens VK login in a system Chromium browser (Edge/Chrome/Brave/Yandex via CDP),
/// falling back to WebView2 if none is installed.
pub fn login(on_step: &mut dyn FnMut(&str)) -> Result<VkAuthPayload, String> {
    if let Some((name, exe)) = find_chromium_browser() {
        return login_via_system_browser(name, &exe, on_step);
    }
    on_step("Системный Chromium-браузер не найден, использую WebView2…");
    login_via_webview(on_step)
}

/// Clears saved VK browser profile and legacy WebView2 VK session cookies.
pub fn clear_session() -> Result<(), String> {
    let profile_dir = browser_profile_dir();
    if profile_dir.exists() {
        let _ = std::fs::remove_dir_all(&profile_dir);
    }

    let wv_dir = std::env::var_os("LOCALAPPDATA")
        .map(|base| webview::user_data_folder(Path::new(&base), "vk"));
    if wv_dir.as_ref().is_some_and(|p| p.exists()) {
        let options = Options {
            title: String::new(),
            url: "about:blank".to_string(),
            width: 480,
            height: 720,
            visible: false,
            user_agent: None,
            init_scripts: Vec::new(),
            intercept_filters: Vec::new(),
            profile: "vk".to_string(),
            timeout: Duration::from_secs(30),
            tick: None,
        };

        let mut handler = |event: WebEvent, ctl: &mut dyn WebCtl| -> Action {
            match event {
                WebEvent::Ready => {
                    ctl.clear_cookies();
                    Action::Finish("ok".to_string())
                }
                WebEvent::Closed => Action::Finish("closed".to_string()),
                _ => Action::Continue,
            }
        };

        let _ = webview::run(options, &mut handler);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_url_decode_ascii_and_spaces() {
        assert_eq!(url_decode("hello+world"), "hello world");
        assert_eq!(url_decode("foo%20bar%21"), "foo bar!");
        assert_eq!(url_decode("a%2Fb%3Fc%26d%3De"), "a/b?c&d=e");
    }

    #[test]
    fn test_url_decode_utf8_russian() {
        // UTF-8 for "Привет мир"
        assert_eq!(
            url_decode("%D0%9F%D1%80%D0%B8%D0%B2%D0%B5%D1%82+%D0%BC%D0%B8%D1%80"),
            "Привет мир"
        );
        // UTF-8 for "Ошибка VK"
        assert_eq!(
            url_decode("%D0%9E%D1%88%D0%B8%D0%B1%D0%BA%D0%B0+VK"),
            "Ошибка VK"
        );
    }

    #[test]
    fn test_url_decode_malformed_percent() {
        assert_eq!(url_decode("abc%2"), "abc%2");
        assert_eq!(url_decode("abc%zz"), "abc%zz");
        assert_eq!(url_decode("%"), "%");
    }

    #[test]
    fn test_extract_host() {
        assert_eq!(
            extract_host("https://oauth.vk.ru/blank.html#access_token=123"),
            Some("oauth.vk.ru")
        );
        assert_eq!(
            extract_host("https://oauth.vk.com:443/authorize?client_id=123"),
            Some("oauth.vk.com")
        );
        assert_eq!(
            extract_host("http://vkhost.github.io/#payload=test"),
            Some("vkhost.github.io")
        );
        assert_eq!(extract_host("vk.com/feed"), Some("vk.com"));
        assert_eq!(extract_host(""), None);
    }

    #[test]
    fn test_extract_path() {
        assert_eq!(extract_path("https://vk.ru/feed"), "/feed");
        assert_eq!(extract_path("https://vk.ru/feed?act=news"), "/feed");
        assert_eq!(
            extract_path("https://oauth.vk.ru/blank.html#access_token=123"),
            "/blank.html"
        );
        assert_eq!(extract_path("https://vk.ru"), "/");
        assert_eq!(extract_path("https://vk.ru/"), "/");
    }

    #[test]
    fn test_extract_fragment_and_query() {
        let url = "https://oauth.vk.ru/blank.html?client_id=7793118#access_token=token123&expires_in=0";
        assert_eq!(
            extract_fragment(url),
            Some("access_token=token123&expires_in=0")
        );
        assert_eq!(extract_query(url), Some("client_id=7793118"));

        let url_no_fragment = "https://oauth.vk.ru/authorize?client_id=7793118&v=5.199";
        assert_eq!(extract_fragment(url_no_fragment), None);
        assert_eq!(extract_query(url_no_fragment), Some("client_id=7793118&v=5.199"));

        let url_no_query = "https://oauth.vk.ru/blank.html#payload=test";
        assert_eq!(extract_fragment(url_no_query), Some("payload=test"));
        assert_eq!(extract_query(url_no_query), None);
    }

    #[test]
    fn test_parse_fragment_params_basic() {
        let frag = "access_token=vk1.a.xyz&expires_in=0&user_id=123456";
        let params = parse_fragment_params(frag);
        assert_eq!(
            params,
            vec![
                ("access_token".to_string(), "vk1.a.xyz".to_string()),
                ("expires_in".to_string(), "0".to_string()),
                ("user_id".to_string(), "123456".to_string()),
            ]
        );
    }

    #[test]
    fn test_parse_fragment_params_url_decoding() {
        let frag = "access_token=vk1.a.xyz%2Btest&email=user%40example.com&extra=foo%20bar";
        let params = parse_fragment_params(frag);
        assert_eq!(
            params,
            vec![
                ("access_token".to_string(), "vk1.a.xyz+test".to_string()),
                ("email".to_string(), "user@example.com".to_string()),
                ("extra".to_string(), "foo bar".to_string()),
            ]
        );
    }

    #[test]
    fn test_parse_fragment_params_special_cases() {
        assert!(parse_fragment_params("").is_empty());
        assert!(parse_fragment_params("&&&").is_empty());
        assert!(parse_fragment_params("no_equal_sign&another").is_empty());
        assert_eq!(
            parse_fragment_params("empty_val=&another=val"),
            vec![
                ("empty_val".to_string(), "".to_string()),
                ("another".to_string(), "val".to_string())
            ]
        );
        // Preserves subsequent '=' inside value
        assert_eq!(
            parse_fragment_params("data=a=b=c&next=1"),
            vec![
                ("data".to_string(), "a=b=c".to_string()),
                ("next".to_string(), "1".to_string())
            ]
        );
    }

    #[test]
    fn test_build_payload_permanent_token() {
        let params = vec![
            ("access_token".to_string(), "vk1.a.my_secret_token".to_string()),
            ("user_id".to_string(), "12345678".to_string()),
            ("expires_in".to_string(), "0".to_string()),
        ];
        let payload = build_payload(&params).expect("payload build should succeed");
        assert_eq!(payload.access_token, "vk1.a.my_secret_token");
        assert_eq!(payload.user_id, "12345678");
        assert_eq!(payload.expires_in, 0);
        assert!(payload.extra.is_empty());
    }

    #[test]
    fn test_build_payload_temporary_token() {
        let params = vec![
            ("access_token".to_string(), "vk1.a.temp_token".to_string()),
            ("user_id".to_string(), "87654321".to_string()),
            ("expires_in".to_string(), "86400".to_string()),
        ];
        let payload = build_payload(&params).expect("payload build should succeed");
        assert_eq!(payload.access_token, "vk1.a.temp_token");
        assert_eq!(payload.user_id, "87654321");
        assert_eq!(payload.expires_in, 86400);
    }

    #[test]
    fn test_build_payload_missing_token() {
        let params = vec![
            ("user_id".to_string(), "123".to_string()),
            ("expires_in".to_string(), "0".to_string()),
        ];
        let err = build_payload(&params).expect_err("should fail when access_token missing");
        assert_eq!(err, "Не удалось извлечь access_token из URL");

        let empty_token = vec![
            ("access_token".to_string(), "".to_string()),
            ("user_id".to_string(), "123".to_string()),
        ];
        let err2 = build_payload(&empty_token).expect_err("should fail when access_token empty");
        assert_eq!(err2, "Не удалось извлечь access_token из URL");
    }

    #[test]
    fn test_build_payload_defaults() {
        let params = vec![("access_token".to_string(), "token_only".to_string())];
        let payload = build_payload(&params).expect("should succeed with defaults");
        assert_eq!(payload.access_token, "token_only");
        assert_eq!(payload.user_id, "");
        assert_eq!(payload.expires_in, 0);
        assert!(payload.extra.is_empty());
    }

    #[test]
    fn test_build_payload_preserves_extra_fields() {
        let params = vec![
            ("access_token".to_string(), "tok".to_string()),
            ("user_id".to_string(), "1".to_string()),
            ("expires_in".to_string(), "0".to_string()),
            ("email".to_string(), "test@example.com".to_string()),
            ("state".to_string(), "xyz".to_string()),
            ("scope".to_string(), "1073737727".to_string()),
        ];
        let payload = build_payload(&params).expect("payload should build");
        assert_eq!(payload.access_token, "tok");
        assert_eq!(payload.user_id, "1");
        assert_eq!(payload.expires_in, 0);
        assert_eq!(
            payload.extra,
            vec![
                ("email".to_string(), "test@example.com".to_string()),
                ("state".to_string(), "xyz".to_string()),
                ("scope".to_string(), "1073737727".to_string()),
            ]
        );
    }

    #[test]
    fn test_classify_url_access_token_in_fragment() {
        let url = "https://oauth.vk.ru/blank.html#access_token=vk1.a.123&user_id=1&expires_in=0";
        match classify_url(url) {
            UrlClassification::AccessToken(fragment) => {
                assert!(fragment.contains("access_token=vk1.a.123"));
                assert!(fragment.contains("user_id=1"));
            }
            other => panic!("unexpected classification: {other:?}"),
        }
    }

    #[test]
    fn test_classify_url_access_token_in_query() {
        let url = "https://oauth.vk.ru/blank.html?access_token=vk1.a.456&user_id=2&expires_in=0";
        match classify_url(url) {
            UrlClassification::AccessToken(query) => {
                assert!(query.contains("access_token=vk1.a.456"));
            }
            other => panic!("unexpected classification: {other:?}"),
        }
    }

    #[test]
    fn test_classify_url_silent_payload() {
        let url = "https://oauth.vk.com/blank.html#payload=%7B%22type%22%3A%22silent_token%22%2C%22token%22%3A%22tok123%22%7D";
        match classify_url(url) {
            UrlClassification::SilentPayload(payload_str) => {
                assert_eq!(
                    payload_str,
                    "%7B%22type%22%3A%22silent_token%22%2C%22token%22%3A%22tok123%22%7D"
                );
                let decoded = url_decode(&payload_str);
                let val: serde_json::Value = serde_json::from_str(&decoded).unwrap();
                assert_eq!(val["type"], "silent_token");
                assert_eq!(val["token"], "tok123");
            }
            other => panic!("unexpected classification: {other:?}"),
        }

        // Works on oauth.vk.ru and vkhost.github.io
        let url_ru = "https://oauth.vk.ru/blank.html#payload=test_payload";
        assert_eq!(
            classify_url(url_ru),
            UrlClassification::SilentPayload("test_payload".to_string())
        );

        let url_gh = "https://vkhost.github.io/#payload=gh_payload";
        assert_eq!(
            classify_url(url_gh),
            UrlClassification::SilentPayload("gh_payload".to_string())
        );
    }

    #[test]
    fn test_classify_url_silent_payload_wrong_host() {
        let url = "https://attacker.example.com/blank.html#payload=evil";
        assert_eq!(classify_url(url), UrlClassification::Other);
    }

    #[test]
    fn test_classify_url_oauth_error() {
        let url = "https://oauth.vk.ru/blank.html#error=access_denied&error_description=%D0%94%D0%BE%D1%81%D1%82%D1%83%D0%BF+%D0%B7%D0%B0%D0%BF%D1%80%D0%B5%D1%89%D1%91%D0%BD";
        match classify_url(url) {
            UrlClassification::OAuthError { error, description } => {
                assert_eq!(error, "access_denied");
                assert_eq!(description, Some("Доступ запрещён".to_string()));
            }
            other => panic!("unexpected classification: {other:?}"),
        }
    }

    #[test]
    fn test_classify_url_oauth_error_without_description() {
        let url = "https://oauth.vk.ru/blank.html?error=invalid_request";
        match classify_url(url) {
            UrlClassification::OAuthError { error, description } => {
                assert_eq!(error, "invalid_request");
                assert_eq!(description, None);
            }
            other => panic!("unexpected classification: {other:?}"),
        }
    }

    #[test]
    fn test_classify_url_login_feed() {
        assert_eq!(classify_url("https://vk.ru/feed"), UrlClassification::LoginFeed);
        assert_eq!(
            classify_url("https://vk.com/feed?section=news"),
            UrlClassification::LoginFeed
        );
    }

    #[test]
    fn test_classify_url_other() {
        assert_eq!(classify_url("https://vk.ru/"), UrlClassification::Other);
        assert_eq!(classify_url("https://vk.ru/login"), UrlClassification::Other);
        assert_eq!(classify_url("https://id.vk.com/auth"), UrlClassification::Other);
    }

    #[test]
    fn test_parse_manual_token_input_full_url() {
        let url = "https://oauth.vk.ru/blank.html#access_token=vk1.a.abc123def456ghi789&expires_in=86400&user_id=987654";
        let payload = parse_manual_token_input(url).expect("should parse full url");
        assert_eq!(payload.access_token, "vk1.a.abc123def456ghi789");
        assert_eq!(payload.user_id, "987654");
        assert_eq!(payload.expires_in, 86400);
    }

    #[test]
    fn test_parse_manual_token_input_bare_token() {
        let tok = "vk1.a.1234567890abcdefghij_klmnop";
        let payload = parse_manual_token_input(tok).expect("should parse bare token");
        assert_eq!(payload.access_token, tok);
        assert_eq!(payload.user_id, "");
    }

    #[test]
    fn test_parse_manual_token_input_errors() {
        assert!(parse_manual_token_input("").is_err());
        assert!(parse_manual_token_input("short").is_err());
        assert!(parse_manual_token_input("https://oauth.vk.ru/blank.html#error=access_denied").is_err());
        let silent = "https://oauth.vk.ru/blank.html#payload=%7B%22type%22%3A%22silent_token%22%7D";
        let err = parse_manual_token_input(silent).unwrap_err();
        assert!(err.contains("silent_token"));
    }

    #[test]
    fn test_parse_cdp_ws_url() {
        let (addr, path) = parse_cdp_ws_url("ws://127.0.0.1:9222/devtools/page/ABC123").unwrap();
        assert_eq!(addr.port(), 9222);
        assert_eq!(path, "/devtools/page/ABC123");
        let (addr2, path2) = parse_cdp_ws_url("ws://localhost:9333/devtools/page/XYZ").unwrap();
        assert_eq!(addr2.port(), 9333);
        assert_eq!(path2, "/devtools/page/XYZ");
        assert!(parse_cdp_ws_url("http://127.0.0.1:9222/json").is_none());
    }

    #[test]
    fn test_extract_cdp_page_targets() {
        let val = serde_json::json!([
            { "type": "background_page", "url": "chrome-extension://abc" },
            { "type": "page", "url": "https://oauth.vk.ru/blank.html#access_token=vk1.a.test", "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/page/1" }
        ]);
        let targets = extract_cdp_page_targets(&val);
        assert_eq!(targets.len(), 1);
        assert!(targets[0].url.contains("access_token=vk1.a.test"));
        assert_eq!(
            targets[0].ws_url.as_deref(),
            Some("ws://127.0.0.1:9222/devtools/page/1")
        );
    }

    // --- Integration tests against a local mock CDP HTTP + WebSocket server ---

    struct MockCdpServer {
        port: u16,
        navigations: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl MockCdpServer {
        fn start(scripted_urls: Vec<Option<String>>) -> Self {
            use std::net::TcpListener;
            use std::sync::{
                Arc, Mutex,
                atomic::{AtomicBool, Ordering},
            };

            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock CDP");
            listener.set_nonblocking(true).expect("nonblocking");
            let port = listener.local_addr().unwrap().port();
            let navigations = Arc::new(Mutex::new(Vec::<String>::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let nav_bg = navigations.clone();
            let stop_bg = stop.clone();

            let handle = std::thread::spawn(move || {
                let mut poll_idx = 0usize;
                while !stop_bg.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let mut req_buf = [0u8; 4096];
                            let Ok(n) = stream.read(&mut req_buf) else { continue };
                            let req = String::from_utf8_lossy(&req_buf[..n]);
                            if req.contains("Upgrade: websocket") {
                                let resp = "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n";
                                let _ = stream.write_all(resp.as_bytes());
                                let _ = stream.flush();
                                // Read single masked client frame
                                let mut hdr = [0u8; 2];
                                if stream.read_exact(&mut hdr).is_ok() {
                                    let len_byte = hdr[1] & 0x7f;
                                    let payload_len: usize = if len_byte < 126 {
                                        len_byte as usize
                                    } else if len_byte == 126 {
                                        let mut ext = [0u8; 2];
                                        if stream.read_exact(&mut ext).is_err() { continue; }
                                        u16::from_be_bytes(ext) as usize
                                    } else {
                                        continue;
                                    };
                                    let mut mask = [0u8; 4];
                                    if stream.read_exact(&mut mask).is_err() { continue; }
                                    let mut data = vec![0u8; payload_len];
                                    if stream.read_exact(&mut data).is_err() { continue; }
                                    for (i, b) in data.iter_mut().enumerate() {
                                        *b ^= mask[i % 4];
                                    }
                                    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&data) {
                                        if let Some(url) = v.pointer("/params/url").and_then(|u| u.as_str()) {
                                            nav_bg.lock().unwrap().push(url.to_string());
                                        }
                                    }
                                }
                            } else if req.starts_with("GET /json/list") {
                                let current = if poll_idx < scripted_urls.len() {
                                    let u = scripted_urls[poll_idx].clone();
                                    poll_idx += 1;
                                    u
                                } else {
                                    scripted_urls.last().cloned().flatten()
                                };
                                let body = match current {
                                    Some(url) => serde_json::json!([{
                                        "type": "page",
                                        "url": url,
                                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/1")
                                    }])
                                    .to_string(),
                                    None => "[]".to_string(),
                                };
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    body.len(),
                                    body
                                );
                                let _ = stream.write_all(resp.as_bytes());
                            }
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                port,
                navigations,
                stop,
                handle: Some(handle),
            }
        }

        fn navigations(&self) -> Vec<String> {
            self.navigations.lock().unwrap().clone()
        }
    }

    impl Drop for MockCdpServer {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    #[test]
    fn test_cdp_integration_access_token_with_nonzero_expires() {
        let srv = MockCdpServer::start(vec![
            Some("https://id.vk.ru/auth".to_string()),
            Some("https://oauth.vk.ru/blank.html#access_token=vk1.a.test_tok_999&expires_in=86400&user_id=424242".to_string()),
        ]);
        let mut steps = Vec::new();
        let payload = poll_cdp_for_token(
            srv.port,
            Duration::from_secs(3),
            Duration::from_millis(15),
            Duration::from_millis(15),
            &mut || false,
            &mut |s| steps.push(s.to_string()),
        )
        .expect("should accept token even with nonzero expires_in");
        assert_eq!(payload.access_token, "vk1.a.test_tok_999");
        assert_eq!(payload.user_id, "424242");
        assert_eq!(payload.expires_in, 86400);
        assert!(steps.iter().any(|s| s.contains("Токен VK получен")));
    }

    #[test]
    fn test_cdp_integration_silent_token_warmup_then_success() {
        let srv = MockCdpServer::start(vec![
            Some("https://oauth.vk.ru/blank.html#payload=%7B%22type%22%3A%22silent_token%22%2C%22token%22%3A%22st1%22%7D".to_string()),
            Some("https://oauth.vk.ru/blank.html#access_token=vk1.a.after_warmup&expires_in=0&user_id=777".to_string()),
        ]);
        let payload = poll_cdp_for_token(
            srv.port,
            Duration::from_secs(3),
            Duration::from_millis(15),
            Duration::from_millis(15),
            &mut || false,
            &mut |_| {},
        )
        .expect("should succeed after vk.com warmup");
        assert_eq!(payload.access_token, "vk1.a.after_warmup");
        assert_eq!(
            srv.navigations(),
            vec![VK_WARMUP_URL.to_string(), VK_OAUTH_AUTH_URL.to_string()]
        );
    }

    #[test]
    fn test_cdp_integration_double_silent_token_stops() {
        let silent = "https://oauth.vk.ru/blank.html#payload=%7B%22type%22%3A%22silent_token%22%7D".to_string();
        let srv = MockCdpServer::start(vec![Some(silent.clone()), Some(silent.clone()), Some(silent)]);
        let err = poll_cdp_for_token(
            srv.port,
            Duration::from_secs(3),
            Duration::from_millis(15),
            Duration::from_millis(15),
            &mut || false,
            &mut |_| {},
        )
        .expect_err("should stop after second silent_token");
        assert!(err.contains("silent_token"));
        assert_eq!(srv.navigations().len(), 4);
    }

    #[test]
    fn test_cdp_integration_oauth_error() {
        let srv = MockCdpServer::start(vec![Some(
            "https://oauth.vk.ru/blank.html#error=access_denied&error_description=%D0%94%D0%BE%D1%81%D1%82%D1%83%D0%BF+%D0%B7%D0%B0%D0%BF%D1%80%D0%B5%D1%89%D1%91%D0%BD"
                .to_string(),
        )]);
        let err = poll_cdp_for_token(
            srv.port,
            Duration::from_secs(3),
            Duration::from_millis(15),
            Duration::from_millis(15),
            &mut || false,
            &mut |_| {},
        )
        .expect_err("should return oauth error");
        assert!(err.contains("Доступ запрещён"));
    }

    #[test]
    fn test_cdp_integration_window_closed_empty_targets() {
        let srv = MockCdpServer::start(vec![
            Some("https://oauth.vk.ru/authorize".to_string()),
            None,
            None,
            None,
        ]);
        let err = poll_cdp_for_token(
            srv.port,
            Duration::from_secs(3),
            Duration::from_millis(15),
            Duration::from_millis(15),
            &mut || false,
            &mut |_| {},
        )
        .expect_err("should detect closed window");
        assert!(err.contains("отменена"));
    }

    /// Real browser smoke test: verifies Edge/Chrome is detected, starts with CDP on a temp
    /// profile, writes DevToolsActivePort, serves /json/list, and exits cleanly on Drop.
    /// Run manually with: `cargo test -p csqtt-cli test_smoke_real_chromium_cdp_handshake -- --ignored`
    #[test]
    #[ignore = "launches real system Edge/Chrome browser"]
    fn test_smoke_real_chromium_cdp_handshake() {
        let (name, exe) = find_chromium_browser().expect("Edge/Chrome must be installed on Windows");
        let temp_profile = std::env::temp_dir().join(format!(
            "csqtt-cdp-smoke-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_profile);
        std::fs::create_dir_all(&temp_profile).expect("create temp profile");

        let child = Command::new(&exe)
            .arg(format!("--user-data-dir={}", temp_profile.display()))
            .arg("--remote-debugging-port=0")
            .arg("--remote-allow-origins=*")
            .arg("--headless=new")
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap_or_else(|e| panic!("failed to spawn {name}: {e}"));
        let mut guard = ChildGuard::new(child);

        let port = wait_for_devtools_port(&temp_profile, &mut guard, CDP_START_TIMEOUT)
            .expect("DevToolsActivePort should appear");
        let json = cdp_http_get_json(port, "/json/list").expect("/json/list should respond");
        let targets = extract_cdp_page_targets(&json);
        assert!(
            !targets.is_empty(),
            "{name} should expose at least one page target via CDP"
        );
        let ws_url = targets[0]
            .ws_url
            .as_deref()
            .expect("page target should expose a WebSocket debugger URL");
        cdp_ws_navigate(ws_url, "data:text/html,ok")
            .expect("cdp_ws_navigate should succeed");

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut navigated = false;
        while Instant::now() < deadline {
            if let Ok(json) = cdp_http_get_json(port, "/json/list") {
                let targets = extract_cdp_page_targets(&json);
                if targets.iter().any(|target| target.url == "data:text/html,ok") {
                    navigated = true;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(navigated, "CDP page URL should change after Page.navigate");

        cdp_close_browser(port);
        guard.shutdown();
        let _ = std::fs::remove_dir_all(&temp_profile);
    }
}
