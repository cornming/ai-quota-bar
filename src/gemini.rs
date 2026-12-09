//! Gemini（gemini.google.com/usage）額度來源與專屬瀏覽器設定檔管理。
//!
//! 透過獨立 `--user-data-dir` 的可見 Chrome 或 Edge 視窗讓使用者完成 Google 登入；
//! 平常查詢直接用 WinHTTP 帶著 Cookie 呼叫 `GEMINI_WEB_GRAPHQL/executeQuery`（並從
//! 回應的 `Set-Cookie` 維持工作階段）。只有在記憶體尚未載入 Cookie 或需要重新讀取
//! 設定檔時，才會短暫啟動無頭瀏覽器並離線停留在 `about:blank`，透過本機 CDP
//! `Network.getCookies` 取出 Cookie 後立即關閉，絕不在無頭模式下造訪 Google 網頁。

use crate::http;
use crate::model::{parse_time, FetchError, Quota, Window};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const USAGE_URL: &str = "https://gemini.google.com/usage";
const ROTATE_COOKIES_URL: &str =
    "https://accounts.google.com/RotateCookiesPage?og_pid=1&rot=3&origin=https%3A%2F%2Fgemini.google.com";
const EXECUTE_QUERY_FULL_PATH: &str = "/_/BardChatUi/graphql/schemas/GEMINI_WEB_GRAPHQL/executeQuery?query_signature=2%2F5lDNmBrHIZkSoin7wYb4bP%2FSTTnKMgWgTsrorauoKeg%3D&variables=%7B%22g1Request%22%3A%7B%22entrypoints%22%3A%5B%22GEMINI_USAGE_SETTINGS_UPGRADE_BANNER%22%5D%7D%2C%22includeUsageLimits%22%3Atrue%2C%22workspaceRequest%22%3A%7B%22recommendationsForSurfaceRequests%22%3A%5B%5D%7D%7D";

const MAX_WS_PAYLOAD: usize = 8 * 1024 * 1024;

static LOGIN_OPEN: AtomicBool = AtomicBool::new(false);
static PROFILE_LOCK: Mutex<()> = Mutex::new(());
static COOKIE_JAR: Mutex<Option<BTreeMap<String, String>>> = Mutex::new(None);
static LAST_ROTATE: Mutex<Option<Instant>> = Mutex::new(None);

/// 清除記憶體中快取的 Gemini Cookie（重新登入後強制重讀設定檔）。
pub fn clear_cookie_cache() {
    *COOKIE_JAR.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn may_rotate_cookies() -> bool {
    let mut last = LAST_ROTATE.lock().unwrap_or_else(|e| e.into_inner());
    if last.is_some_and(|t| t.elapsed() < Duration::from_secs(30 * 60)) {
        return false;
    }
    *last = Some(Instant::now());
    true
}

fn reset_rotate_cooldown() {
    *LAST_ROTATE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// 專屬 Gemini 瀏覽器設定檔目錄：`%LOCALAPPDATA%\AiQuotaBar\gemini-profile`。
pub fn profile_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join("AppData").join("Local")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("AiQuotaBar").join("gemini-profile")
}

/// 專屬設定檔是否已有 Cookie 檔（代表曾開啟並登入過）。
pub fn has_session() -> bool {
    let def = profile_dir().join("Default");
    def.join("Network").join("Cookies").is_file() || def.join("Cookies").is_file()
}

fn env_join(var: &str, parts: &[&str]) -> Option<PathBuf> {
    let mut p = PathBuf::from(std::env::var_os(var)?);
    for seg in parts {
        p.push(seg);
    }
    Some(p)
}

/// 依序尋找本機已安裝的 Chrome 或 Edge 執行檔。
pub fn find_browser() -> Option<PathBuf> {
    let candidates = [
        env_join("ProgramFiles", &["Google", "Chrome", "Application", "chrome.exe"]),
        env_join("ProgramFiles(x86)", &["Google", "Chrome", "Application", "chrome.exe"]),
        env_join("LOCALAPPDATA", &["Google", "Chrome", "Application", "chrome.exe"]),
        env_join("ProgramFiles(x86)", &["Microsoft", "Edge", "Application", "msedge.exe"]),
        env_join("ProgramFiles", &["Microsoft", "Edge", "Application", "msedge.exe"]),
        env_join("LOCALAPPDATA", &["Microsoft", "Edge", "Application", "msedge.exe"]),
    ];
    for c in candidates.into_iter().flatten() {
        if c.is_file() {
            return Some(c);
        }
    }
    crate::setup::find_in_path(&["chrome.exe", "msedge.exe"])
}

/// 開啟可見的專屬 Chrome / Edge 視窗讓使用者登入 Google / Gemini；關閉視窗後呼叫 `on_done`。
pub fn launch_login(on_done: impl FnOnce() + Send + 'static) -> Result<(), String> {
    let browser = find_browser().ok_or_else(|| "找不到 Chrome 或 Edge 瀏覽器，請先安裝其中之一".to_string())?;
    let profile = profile_dir();
    std::fs::create_dir_all(&profile).map_err(|e| format!("無法建立 Gemini 設定檔目錄：{e}"))?;
    if LOGIN_OPEN
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("Gemini 登入視窗已開啟，請在已開啟的視窗完成登入後關閉".into());
    }

    std::thread::spawn(move || {
        let _guard = PROFILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let profile_arg = format!("--user-data-dir={}", profile.display());
        let app_arg = format!("--app={USAGE_URL}");
        let spawned = Command::new(&browser)
            .args([
                profile_arg.as_str(),
                app_arg.as_str(),
                "--window-size=980,760",
                "--no-first-run",
                "--no-default-browser-check",
            ])
            .spawn();
        if let Ok(mut child) = spawned {
            let _ = child.wait();
        }
        clear_cookie_cache();
        reset_rotate_cooldown();
        LOGIN_OPEN.store(false, Ordering::SeqCst);
        drop(_guard);
        on_done();
    });
    Ok(())
}

// ---------- 本機 HTTP/1.0 與 RFC 6455 WebSocket 用戶端 ----------

fn http_get_localhost(port: u16, path: &str) -> Result<String, String> {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))
        .map_err(|e| format!("無法連線 CDP HTTP（{e}）"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("傳送 CDP HTTP 要求失敗：{e}"))?;

    let mut hdr = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    loop {
        stream
            .read_exact(&mut byte)
            .map_err(|e| format!("讀取 CDP HTTP 標頭失敗：{e}"))?;
        hdr.push(byte[0]);
        if hdr.ends_with(b"\r\n\r\n") {
            break;
        }
        if hdr.len() > 16 * 1024 {
            return Err("CDP HTTP 回應標頭過長".into());
        }
    }

    let hdr_str = String::from_utf8_lossy(&hdr);
    let content_len = hdr_str
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())
                .flatten()
        });

    let body = match content_len {
        Some(len) if len <= MAX_WS_PAYLOAD => {
            let mut buf = vec![0u8; len];
            stream
                .read_exact(&mut buf)
                .map_err(|e| format!("讀取 CDP HTTP 內容失敗：{e}"))?;
            buf
        }
        Some(_) => return Err("CDP HTTP 回應超過大小限制".into()),
        None => {
            let mut buf = Vec::new();
            stream
                .read_to_end(&mut buf)
                .map_err(|e| format!("讀取 CDP HTTP 內容失敗：{e}"))?;
            buf
        }
    };
    Ok(String::from_utf8_lossy(&body).into_owned())
}

struct WsClient {
    stream: TcpStream,
}

impl WsClient {
    fn connect(port: u16, path: &str) -> Result<Self, String> {
        let addr: SocketAddr = ([127, 0, 0, 1], port).into();
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))
            .map_err(|e| format!("無法連線 CDP WebSocket（{e}）"))?;
        let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let req = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        stream
            .write_all(req.as_bytes())
            .map_err(|e| format!("傳送 WebSocket 握手失敗：{e}"))?;

        // 逐位元組讀到 \r\n\r\n，避免把後續的第一個 frame 位元組先吃掉。
        let mut hdr = Vec::with_capacity(512);
        let mut byte = [0u8; 1];
        loop {
            stream
                .read_exact(&mut byte)
                .map_err(|e| format!("讀取 WebSocket 握手回應失敗：{e}"))?;
            hdr.push(byte[0]);
            if hdr.ends_with(b"\r\n\r\n") {
                break;
            }
            if hdr.len() > 16 * 1024 {
                return Err("WebSocket 握手標頭過長".into());
            }
        }
        let hdr_str = String::from_utf8_lossy(&hdr);
        let first_line = hdr_str.lines().next().unwrap_or("");
        if !first_line.contains(" 101 ") {
            return Err(format!("WebSocket 握手失敗：{first_line}"));
        }
        Ok(Self { stream })
    }

    fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.send_frame(0x1, text.as_bytes())
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let frame = encode_client_frame(opcode, payload);
        self.stream
            .write_all(&frame)
            .map_err(|e| format!("傳送 WebSocket 訊息失敗：{e}"))
    }

    fn read_exact_deadline(&mut self, buf: &mut [u8], deadline: Instant) -> Result<(), String> {
        let mut filled = 0;
        while filled < buf.len() {
            if Instant::now() >= deadline {
                return Err("等待 CDP 回應逾時".into());
            }
            let _ = self.stream.set_read_timeout(Some(Duration::from_millis(250)));
            match self.stream.read(&mut buf[filled..]) {
                Ok(0) => return Err("CDP 連線已關閉".into()),
                Ok(n) => filled += n,
                Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted) => continue,
                Err(e) => return Err(format!("讀取 CDP 訊息失敗：{e}")),
            }
        }
        Ok(())
    }

    /// 讀取下一則文字訊息；`Ok(None)` 代表對方送出 Close frame。
    fn recv_text(&mut self, deadline: Instant) -> Result<Option<String>, String> {
        let mut msg_buf: Vec<u8> = Vec::new();
        let mut in_fragment = false;
        loop {
            let mut header = [0u8; 2];
            self.read_exact_deadline(&mut header, deadline)?;
            let fin = header[0] & 0x80 != 0;
            let opcode = header[0] & 0x0F;
            let masked = header[1] & 0x80 != 0;
            let mut len = (header[1] & 0x7F) as u64;
            if len == 126 {
                let mut ext = [0u8; 2];
                self.read_exact_deadline(&mut ext, deadline)?;
                len = u16::from_be_bytes(ext) as u64;
            } else if len == 127 {
                let mut ext = [0u8; 8];
                self.read_exact_deadline(&mut ext, deadline)?;
                len = u64::from_be_bytes(ext);
            }
            if len as usize > MAX_WS_PAYLOAD || msg_buf.len().saturating_add(len as usize) > MAX_WS_PAYLOAD {
                return Err("CDP 回應超過大小限制".into());
            }
            let mask_key = if masked {
                let mut k = [0u8; 4];
                self.read_exact_deadline(&mut k, deadline)?;
                Some(k)
            } else {
                None
            };
            let mut payload = vec![0u8; len as usize];
            if !payload.is_empty() {
                self.read_exact_deadline(&mut payload, deadline)?;
            }
            if let Some(k) = mask_key {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= k[i % 4];
                }
            }
            match opcode {
                0x8 => return Ok(None), // Close
                0x9 => {
                    // Ping -> Pong
                    let _ = self.send_frame(0xA, &payload);
                }
                0xA => {} // Pong
                0x1 | 0x0 => {
                    if opcode == 0x1 && in_fragment {
                        msg_buf.clear();
                    }
                    in_fragment = !fin;
                    msg_buf.extend_from_slice(&payload);
                    if fin {
                        let s = String::from_utf8(msg_buf).map_err(|_| "CDP 回應不是有效的 UTF-8".to_string())?;
                        return Ok(Some(s));
                    }
                }
                _ => {
                    if !fin {
                        in_fragment = true;
                    }
                }
            }
        }
    }
}

fn encode_client_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mask = [0x37u8, 0xFA, 0x21, 0x3D];
    let len = payload.len();
    let mut out = Vec::with_capacity(14 + len);
    out.push(0x80 | (opcode & 0x0F));
    if len <= 125 {
        out.push(0x80 | (len as u8));
    } else if len <= u16::MAX as usize {
        out.push(0x80 | 126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0x80 | 127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(&mask);
    for (i, &b) in payload.iter().enumerate() {
        out.push(b ^ mask[i % 4]);
    }
    out
}

// ---------- 無頭瀏覽器生命週期管理 ----------

struct HeadlessGuard {
    child: Child,
    port: Option<u16>,
    browser_ws: Option<String>,
}

impl Drop for HeadlessGuard {
    fn drop(&mut self) {
        if let (Some(port), Some(ws)) = (self.port, self.browser_ws.as_deref()) {
            if let Ok(mut client) = WsClient::connect(port, ws) {
                let _ = client.send_text(r#"{"id":999,"method":"Browser.close"}"#);
            }
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return;
                }
            }
        }
    }
}

fn ws_path(ws_url: &str) -> Option<String> {
    let rest = ws_url.strip_prefix("ws://")?;
    let idx = rest.find('/')?;
    Some(rest[idx..].to_string())
}

fn wait_devtools_port(profile: &PathBuf) -> Option<(u16, String)> {
    let port_file = profile.join("DevToolsActivePort");
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(s) = std::fs::read_to_string(&port_file) {
            let mut lines = s.lines().map(str::trim).filter(|l| !l.is_empty());
            if let (Some(p), Some(ws)) = (lines.next(), lines.next()) {
                if let Ok(port) = p.parse::<u16>() {
                    return Some((port, ws.to_string()));
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

// ---------- Cookie 管理、離線讀取與 WinHTTP 查詢 ----------

fn format_cookie_header(jar: &BTreeMap<String, String>) -> String {
    jar.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; ")
}

fn apply_set_cookies(jar: &mut BTreeMap<String, String>, set_cookies: &[String]) {
    for raw in set_cookies {
        let mut parts = raw.split(';');
        let Some(pair) = parts.next() else {
            continue;
        };
        let Some((name, val)) = pair.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let val = val.trim();
        if name.is_empty() {
            continue;
        }
        let expired = parts.any(|attr| {
            let a = attr.trim();
            if let Some(rest) = a.split_once('=').and_then(|(k, v)| {
                k.trim().eq_ignore_ascii_case("max-age").then_some(v.trim())
            }) {
                rest == "0" || rest.starts_with('-')
            } else {
                false
            }
        });
        if expired {
            jar.remove(name);
        } else if !val.is_empty() {
            jar.insert(name.to_string(), val.to_string());
        }
    }
}

fn parse_cdp_cookies(cookies: &Value) -> BTreeMap<String, String> {
    let mut jar = BTreeMap::new();
    for c in cookies.as_array().into_iter().flatten() {
        if let (Some(name), Some(val)) = (c["name"].as_str(), c["value"].as_str()) {
            let name = name.trim();
            if !name.is_empty() && !val.is_empty() {
                jar.insert(name.to_string(), val.to_string());
            }
        }
    }
    jar
}

/// 透過專屬設定檔的無頭瀏覽器讀取 `gemini.google.com` Cookie。
///
/// - `rotate = false`：僅停留在 `about:blank` 離線讀取，不向網路發送任何請求。
/// - `rotate = true`：只有在短期憑證（`__Secure-1PSIDTS`）過期時才會使用，造訪 Google 官方輕量
///   `RotateCookiesPage` 讓瀏覽器內建的 DBSC 機制自動續期並寫回磁碟（30 分鐘冷卻保護）。
fn load_cookies_via_browser(rotate: bool) -> Result<BTreeMap<String, String>, FetchError> {
    if LOGIN_OPEN.load(Ordering::SeqCst) {
        return Err(FetchError::Other("Gemini 登入視窗開啟中，關閉後將自動更新".into()));
    }
    if !has_session() {
        return Err(FetchError::NotSetUp("尚未登入 Gemini（請從環境設定或右鍵選單登入）".into()));
    }
    let browser = find_browser().ok_or_else(|| FetchError::NotSetUp("找不到 Chrome 或 Edge 瀏覽器".into()))?;
    let _guard = PROFILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if LOGIN_OPEN.load(Ordering::SeqCst) {
        return Err(FetchError::Other("Gemini 登入視窗開啟中，關閉後將自動更新".into()));
    }

    let profile = profile_dir();
    let _ = std::fs::remove_file(profile.join("DevToolsActivePort"));

    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let profile_arg = format!("--user-data-dir={}", profile.display());
    let mut args = vec![
        "--headless=new",
        "--disable-gpu",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-extensions",
    ];
    if !rotate {
        args.push("--disable-background-networking");
    }
    args.extend(["--remote-debugging-port=0", profile_arg.as_str(), "about:blank"]);

    let child = Command::new(&browser)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| FetchError::Other(format!("無法啟動背景瀏覽器讀取 Cookie：{e}")))?;

    let mut hg = HeadlessGuard { child, port: None, browser_ws: None };
    let (port, browser_ws) = wait_devtools_port(&profile)
        .ok_or_else(|| FetchError::Other("無法連線背景瀏覽器讀取 Cookie（CDP 逾時）".into()))?;
    hg.port = Some(port);
    hg.browser_ws = Some(browser_ws);

    let targets_json = http_get_localhost(port, "/json/list")
        .map_err(|e| FetchError::Other(format!("讀取 CDP 分頁列表失敗：{e}")))?;
    let targets: Value = serde_json::from_str(&targets_json)
        .map_err(|_| FetchError::Other("CDP 分頁列表格式無法辨識".into()))?;
    let page_ws = targets
        .as_array()
        .into_iter()
        .flatten()
        .find(|t| t["type"].as_str() == Some("page"))
        .and_then(|t| t["webSocketDebuggerUrl"].as_str())
        .and_then(ws_path)
        .ok_or_else(|| FetchError::Other("找不到可用的 CDP 頁面目標".into()))?;

    let mut ws = WsClient::connect(port, &page_ws)
        .map_err(|e| FetchError::Other(format!("連線 CDP 讀取 Cookie 失敗：{e}")))?;

    if rotate {
        ws.send_text(r#"{"id":1,"method":"Network.enable"}"#)
            .map_err(FetchError::Other)?;
        ws.send_text(r#"{"id":2,"method":"Page.enable"}"#)
            .map_err(FetchError::Other)?;
        let nav_cmd = serde_json::json!({
            "id": 3,
            "method": "Page.navigate",
            "params": { "url": ROTATE_COOKIES_URL }
        });
        ws.send_text(&nav_cmd.to_string()).map_err(FetchError::Other)?;

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut rotate_req_id: Option<String> = None;
        let mut load_at: Option<Instant> = None;
        while Instant::now() < deadline {
            if load_at.is_some_and(|t| t.elapsed() >= Duration::from_millis(2500)) {
                break;
            }
            let step_dl = deadline.min(Instant::now() + Duration::from_millis(300));
            let msg = match ws.recv_text(step_dl) {
                Ok(Some(m)) => m,
                Ok(None) => break,
                Err(_) => continue,
            };
            let Ok(v) = serde_json::from_str::<Value>(&msg) else {
                continue;
            };
            match v["method"].as_str() {
                Some("Page.loadEventFired") => {
                    load_at.get_or_insert_with(Instant::now);
                }
                Some("Network.responseReceived") => {
                    if let (Some(req_id), Some(url)) =
                        (v["params"]["requestId"].as_str(), v["params"]["response"]["url"].as_str())
                    {
                        if url.contains("/RotateCookies") && !url.contains("RotateCookiesPage") {
                            rotate_req_id = Some(req_id.to_string());
                        }
                    }
                }
                Some("Network.loadingFinished") => {
                    if let Some(req_id) = v["params"]["requestId"].as_str() {
                        if rotate_req_id.as_deref() == Some(req_id) {
                            // 稍候 Cookie store 寫入完成再讀取
                            std::thread::sleep(Duration::from_millis(300));
                            break;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let get_id = if rotate { 4 } else { 1 };
    let cmd = serde_json::json!({
        "id": get_id,
        "method": "Network.getCookies",
        "params": { "urls": [USAGE_URL] }
    });
    ws.send_text(&cmd.to_string()).map_err(FetchError::Other)?;

    let deadline = Instant::now() + Duration::from_secs(5);
    let cookies = loop {
        let msg = ws
            .recv_text(deadline)
            .map_err(FetchError::Other)?
            .ok_or_else(|| FetchError::Other("CDP 連線意外中斷".into()))?;
        let Ok(v) = serde_json::from_str::<Value>(&msg) else {
            continue;
        };
        if v["id"].as_u64() == Some(get_id) {
            break parse_cdp_cookies(&v["result"]["cookies"]);
        }
    };

    if cookies.is_empty() {
        return Err(FetchError::NotSetUp("尚未登入 Gemini（請從環境設定或右鍵選單登入）".into()));
    }
    *COOKIE_JAR.lock().unwrap_or_else(|e| e.into_inner()) = Some(cookies.clone());
    Ok(cookies)
}

fn query_with_jar(jar: &mut BTreeMap<String, String>) -> Result<Quota, FetchError> {
    let cookie_header = format_cookie_header(jar);
    let (status, body, set_cookies) = http::get_with_cookies(
        "gemini.google.com",
        EXECUTE_QUERY_FULL_PATH,
        &[
            ("Cookie", &cookie_header),
            ("Accept", "application/json"),
            ("Referer", USAGE_URL),
        ],
    )
    .map_err(FetchError::Other)?;

    if !set_cookies.is_empty() {
        apply_set_cookies(jar, &set_cookies);
        *COOKIE_JAR.lock().unwrap_or_else(|e| e.into_inner()) = Some(jar.clone());
    }

    if matches!(status, 301 | 302 | 303 | 307 | 308 | 401 | 403) {
        return Err(FetchError::LoginExpired("Gemini 登入已過期，請從右鍵選單重新登入".into()));
    }
    match handle_http_result(status, &body) {
        Some(res) => res,
        None => Err(FetchError::Other("Gemini 回應格式無法辨識".into())),
    }
}

pub fn fetch() -> Result<Quota, FetchError> {
    if LOGIN_OPEN.load(Ordering::SeqCst) {
        return Err(FetchError::Other("Gemini 登入視窗開啟中，關閉後將自動更新".into()));
    }
    if !has_session() {
        return Err(FetchError::NotSetUp("尚未登入 Gemini（請從環境設定或右鍵選單登入）".into()));
    }

    let cached = COOKIE_JAR.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let (mut jar, was_cached) = match cached {
        Some(j) => (j, true),
        None => (load_cookies_via_browser(false)?, false),
    };

    let mut res = query_with_jar(&mut jar);
    if matches!(res, Err(FetchError::LoginExpired(_))) && was_cached {
        clear_cookie_cache();
        let mut disk_jar = load_cookies_via_browser(false)?;
        res = query_with_jar(&mut disk_jar);
    }
    if matches!(res, Err(FetchError::LoginExpired(_))) && may_rotate_cookies() {
        clear_cookie_cache();
        let mut rotated_jar = load_cookies_via_browser(true)?;
        res = query_with_jar(&mut rotated_jar);
    }
    if matches!(res, Err(FetchError::LoginExpired(_))) {
        clear_cookie_cache();
    }
    res
}

fn handle_http_result(status: u32, body: &str) -> Option<Result<Quota, FetchError>> {
    match status {
        429 => return Some(Err(FetchError::RateLimited("Gemini 查詢太頻繁，已自動放慢".into()))),
        401 | 403 => return Some(Err(FetchError::LoginExpired("Gemini 登入已過期，請從右鍵選單重新登入".into()))),
        s if s != 200 => {
            return Some(Err(FetchError::Other(format!(
                "Gemini 回應錯誤（HTTP {s}）{}",
                body.chars().take(80).collect::<String>()
            ))));
        }
        _ => {}
    }
    match classify_graphql_body(body) {
        Parsed::Quota(q) => Some(Ok(q)),
        Parsed::SignedOut => Some(Err(FetchError::LoginExpired("Gemini 登入已過期，請從右鍵選單重新登入".into()))),
        Parsed::NoWindows => Some(Err(FetchError::Other(
            "Gemini 沒有回報額度（此 Google 帳號可能沒有用量上限資料）".into(),
        ))),
        Parsed::SchemaChanged => Some(Err(FetchError::Other(
            "Gemini 查詢介面已變更，請更新 ai-quota-bar".into(),
        ))),
        Parsed::Invalid => Some(Err(FetchError::Other("Gemini 回應格式無法辨識".into()))),
        Parsed::Unrelated => None,
    }
}

#[derive(Debug, PartialEq)]
enum Parsed {
    Quota(Quota),
    SignedOut,
    NoWindows,
    SchemaChanged,
    Unrelated,
    Invalid,
}

fn strip_xssi(body: &str) -> &str {
    let s = body.trim_start();
    s.strip_prefix(")]}'").map(str::trim_start).unwrap_or(s)
}

fn has_validation_error(items: &[Value]) -> bool {
    items.iter().any(|item| {
        item.get("errors")
            .and_then(|e| e.as_array())
            .is_some_and(|errs| {
                errs.iter()
                    .any(|err| err["errorType"].as_str() == Some("VALIDATION_ERROR"))
            })
    })
}

fn classify_graphql_body(body: &str) -> Parsed {
    let trimmed = strip_xssi(body);
    if trimmed.starts_with('<') {
        return Parsed::SignedOut;
    }
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(trimmed) else {
        return Parsed::Invalid;
    };
    let Some(data) = items
        .iter()
        .filter_map(|item| item.get("data").and_then(|d| d.as_object()))
        .find(|obj| obj.contains_key("viewer"))
    else {
        if has_validation_error(&items) {
            return Parsed::SchemaChanged;
        }
        return Parsed::Unrelated;
    };
    let viewer = &data["viewer"];
    if viewer.is_null() {
        return Parsed::SignedOut;
    }
    if viewer["status"]["rejectionReason"].as_str() == Some("UNAUTHENTICATED") {
        return Parsed::SignedOut;
    }
    let usage = viewer
        .get("if_can_see_usage_limits")
        .and_then(|v| v.get("rpcs"))
        .and_then(|r| r.get("getUsageInfo"))
        .or_else(|| viewer.get("rpcs").and_then(|r| r.get("getUsageInfo")));
    let Some(usage) = usage else {
        if viewer["status"]["featureGates"]["canSeeUsageLimits"].as_bool() == Some(false)
            && viewer.get("if_can_see_usage_limits").is_some_and(Value::is_null)
        {
            return Parsed::NoWindows;
        }
        return Parsed::Invalid;
    };
    if usage.is_null() {
        return Parsed::SignedOut;
    }
    let Some(pools) = usage.get("pools").and_then(|p| p.as_array()) else {
        return Parsed::Invalid;
    };

    let extract_pool = |pool_type: &str, short: &str, name: &str| -> Option<Window> {
        let pool = pools.iter().find(|p| p["poolType"].as_str() == Some(pool_type))?;
        let pct = pool["percentageUsed"].as_f64().filter(|v| v.is_finite() && *v >= 0.0)?;
        let resets_at = pool["gxu"]["windowRefreshesAt"].as_str().and_then(parse_time);
        Some(Window {
            short: short.into(),
            name: name.into(),
            used: (pct * 100.0).clamp(0.0, 100.0),
            resets_at,
            detail: None,
        })
    };

    let windows: Vec<Window> = [
        extract_pool("GXU_FIVE_HOURLY", "5H", "5 小時"),
        extract_pool("GXU_WEEKLY", "7D", "每週"),
    ]
    .into_iter()
    .flatten()
    .collect();

    if windows.is_empty() {
        return Parsed::NoWindows;
    }
    let plan = match usage["subscriptionTier"].as_str() {
        Some("TIER1") => Some("Pro".into()),
        _ => None,
    };
    Parsed::Quota(Quota { plan, windows, extra: Vec::new() })
}

/// 解析 Gemini GraphQL `UsagePageQuery` 回應（供單元測試使用）。
#[cfg(test)]
pub fn parse_gemini(body: &str) -> Result<Quota, FetchError> {
    match classify_graphql_body(body) {
        Parsed::Quota(q) => Ok(q),
        Parsed::SignedOut => Err(FetchError::LoginExpired("Gemini 登入已過期，請重新登入".into())),
        Parsed::NoWindows => Err(FetchError::Other(
            "Gemini 沒有回報額度（此 Google 帳號可能沒有用量上限資料）".into(),
        )),
        Parsed::SchemaChanged => Err(FetchError::Other(
            "Gemini 查詢介面已變更，請更新 ai-quota-bar".into(),
        )),
        Parsed::Unrelated | Parsed::Invalid => Err(FetchError::Other("Gemini 回應格式無法辨識".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_text() -> String {
        let path = format!("{}/fixtures/gemini.json", env!("CARGO_MANIFEST_DIR"));
        std::fs::read_to_string(path).unwrap()
    }

    #[test]
    fn parses_gemini_fixture_with_xssi_prefix() {
        let q = parse_gemini(&fixture_text()).unwrap();
        assert_eq!(q.plan.as_deref(), Some("Pro"));
        assert_eq!(q.windows.len(), 2);
        assert_eq!(q.windows[0].short, "5H");
        assert_eq!(q.windows[0].name, "5 小時");
        assert!((q.windows[0].used - 24.0).abs() < 1e-6);
        assert!(q.windows[0].resets_at.is_some());
        assert_eq!(q.windows[1].short, "7D");
        assert_eq!(q.windows[1].name, "每週");
        assert!((q.windows[1].used - 1.786011).abs() < 1e-6);
        assert!(q.windows[1].resets_at.is_some());
    }

    #[test]
    fn preserves_zero_and_skips_null_percent() {
        let body = r#"[{"data":{"viewer":{"rpcs":{"getUsageInfo":{"subscriptionTier":"UNRECOGNIZED","pools":[
            {"poolType":"GXU_FIVE_HOURLY","percentageUsed":null},
            {"poolType":"GXU_WEEKLY","percentageUsed":0,"gxu":{"windowRefreshesAt":"unknown"}}
        ]}}}}}]"#;
        let q = parse_gemini(body).unwrap();
        assert_eq!(q.plan, None);
        assert_eq!(q.windows.len(), 1);
        assert_eq!(q.windows[0].short, "7D");
        assert_eq!(q.windows[0].used, 0.0);
        assert_eq!(q.windows[0].resets_at, None);
    }

    #[test]
    fn empty_pools_returns_error() {
        let body = r#"[{"data":{"viewer":{"rpcs":{"getUsageInfo":{"pools":[]}}}}}]"#;
        assert!(matches!(parse_gemini(body), Err(FetchError::Other(_))));
    }

    #[test]
    fn viewer_null_and_html_are_login_expired() {
        assert!(matches!(
            parse_gemini(r#"[{"data":{"viewer":null}}]"#),
            Err(FetchError::LoginExpired(_))
        ));
        assert!(matches!(
            parse_gemini("<!doctype html><html>Sign in</html>"),
            Err(FetchError::LoginExpired(_))
        ));
    }

    #[test]
    fn get_usage_info_null_with_permission_errors_is_login_expired() {
        let body = r#"[{
            "data": {
                "viewer": {
                    "rpcs": {
                        "getUserStatus": { "featureGates": ["CAN_ENROLL_IN_AUREUS"] },
                        "getUsageInfo": null,
                        "id": "ViewerRpcs__viewer_rpcs_v1"
                    }
                }
            },
            "errors": [{
                "message": "The caller does not have permission",
                "errorType": "DATA_FETCHING_EXCEPTION",
                "path": ["viewer", "rpcs", "getUsageInfo"],
                "extensions": { "status": { "code": 7, "message": "The caller does not have permission" } }
            }, {
                "message": "Request is missing required authentication credential.",
                "errorType": "DATA_FETCHING_EXCEPTION",
                "path": ["viewer", "if_workspace_upsell_enabled", "rpcs", "fetchRecommendations"],
                "extensions": { "status": { "code": 16 } }
            }]
        }]"#;
        assert!(matches!(parse_gemini(body), Err(FetchError::LoginExpired(_))));
    }

    #[test]
    fn unrelated_graphql_is_distinguished() {
        let body = r#"[{"data":{"otherField":{"ok":true}}}]"#;
        assert_eq!(classify_graphql_body(body), Parsed::Unrelated);
        assert!(matches!(parse_gemini(body), Err(FetchError::Other(_))));
    }

    #[test]
    fn parses_usage_under_if_can_see_usage_limits() {
        let body = r#"[{
            "data": {
                "viewer": {
                    "status": {
                        "rejectionReason": null,
                        "featureGates": { "canSeeUsageLimits": true }
                    },
                    "if_can_see_usage_limits": {
                        "rpcs": {
                            "getUsageInfo": {
                                "subscriptionTier": "TIER1",
                                "pools": [
                                    {
                                        "poolType": "GXU_FIVE_HOURLY",
                                        "percentageUsed": 0.01,
                                        "gxu": { "windowRefreshesAt": "2026-12-09T05:47:50.622324Z" }
                                    },
                                    {
                                        "poolType": "GXU_WEEKLY",
                                        "percentageUsed": 0.02406215,
                                        "gxu": { "windowRefreshesAt": "2026-12-09T12:47:50.622395Z" }
                                    }
                                ]
                            }
                        }
                    }
                }
            }
        }]"#;
        let q = parse_gemini(body).unwrap();
        assert_eq!(q.plan.as_deref(), Some("Pro"));
        assert_eq!(q.windows.len(), 2);
        assert_eq!(q.windows[0].short, "5H");
        assert!((q.windows[0].used - 1.0).abs() < 1e-6);
        assert!(q.windows[0].resets_at.is_some());
        assert_eq!(q.windows[1].short, "7D");
        assert!((q.windows[1].used - 2.406215).abs() < 1e-6);
        assert!(q.windows[1].resets_at.is_some());
    }

    #[test]
    fn unauthenticated_status_is_login_expired() {
        let body = r#"[{
            "data": {
                "viewer": {
                    "status": { "rejectionReason": "UNAUTHENTICATED" },
                    "if_can_see_usage_limits": { "rpcs": { "getUsageInfo": null } }
                }
            }
        }]"#;
        assert!(matches!(parse_gemini(body), Err(FetchError::LoginExpired(_))));
    }

    #[test]
    fn cannot_see_usage_limits_returns_no_windows() {
        let body = r#"[{
            "data": {
                "viewer": {
                    "status": {
                        "rejectionReason": null,
                        "featureGates": { "canSeeUsageLimits": false }
                    },
                    "if_can_see_usage_limits": null
                }
            }
        }]"#;
        assert_eq!(classify_graphql_body(body), Parsed::NoWindows);
    }

    #[test]
    fn graphql_validation_error_reports_schema_changed() {
        let body = r#"[{
            "data": null,
            "errors": [{
                "message": "field does not exist: ViewerRpcs.getUserStatus",
                "errorType": "VALIDATION_ERROR"
            }],
            "path": []
        }]"#;
        assert_eq!(classify_graphql_body(body), Parsed::SchemaChanged);
        match parse_gemini(body) {
            Err(FetchError::Other(msg)) => assert!(msg.contains("查詢介面已變更"), "got: {msg}"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn parses_cdp_cookies_and_ignores_empty_entries() {
        let v = serde_json::json!([
            {"name": "__Secure-1PSID", "value": "sid-1"},
            {"name": "", "value": "ignored"},
            {"name": "EMPTY", "value": ""},
            {"name": "__Secure-1PSIDTS", "value": "ts-1"}
        ]);
        let jar = parse_cdp_cookies(&v);
        assert_eq!(jar.get("__Secure-1PSID").map(String::as_str), Some("sid-1"));
        assert_eq!(jar.get("__Secure-1PSIDTS").map(String::as_str), Some("ts-1"));
        assert_eq!(jar.len(), 2);
        assert_eq!(format_cookie_header(&jar), "__Secure-1PSID=sid-1; __Secure-1PSIDTS=ts-1");
    }

    #[test]
    fn applies_set_cookies_rotation_and_deletion() {
        let mut jar = BTreeMap::from([
            ("__Secure-1PSID".into(), "sid-1".into()),
            ("__Secure-1PSIDTS".into(), "ts-old".into()),
            ("OBSOLETE".into(), "gone".into()),
        ]);
        apply_set_cookies(
            &mut jar,
            &[
                "__Secure-1PSIDTS=ts-new; Path=/; Secure; HttpOnly".into(),
                "__Secure-1PSIDCC=cc-1; Max-Age=3600; Path=/".into(),
                "OBSOLETE=x; Max-Age=0; Path=/".into(),
            ],
        );
        assert_eq!(jar.get("__Secure-1PSID").map(String::as_str), Some("sid-1"));
        assert_eq!(jar.get("__Secure-1PSIDTS").map(String::as_str), Some("ts-new"));
        assert_eq!(jar.get("__Secure-1PSIDCC").map(String::as_str), Some("cc-1"));
        assert!(!jar.contains_key("OBSOLETE"));
    }

    #[test]
    fn websocket_frame_roundtrip_all_sizes_and_fragmented_ping() {
        use std::io::{BufReader, BufWriter};
        use std::net::TcpListener;

        fn build_server_frame(fin: bool, opcode: u8, payload: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            out.push((if fin { 0x80 } else { 0 }) | (opcode & 0x0F));
            if payload.len() <= 125 {
                out.push(payload.len() as u8);
            } else if payload.len() <= u16::MAX as usize {
                out.push(126);
                out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
            } else {
                out.push(127);
                out.extend_from_slice(&(payload.len() as u64).to_be_bytes());
            }
            out.extend_from_slice(payload);
            out
        }

        // 編碼遮罩檢查（小、126 位元組、>65535 位元組）
        for size in [5usize, 126, 70_000] {
            let payload = vec![b'x'; size];
            let frame = encode_client_frame(0x1, &payload);
            assert_eq!(frame[0], 0x81);
            assert!(frame[1] & 0x80 != 0);
            let (hdr_len, decoded_len) = match frame[1] & 0x7F {
                126 => (4, u16::from_be_bytes([frame[2], frame[3]]) as usize),
                127 => (10, u64::from_be_bytes(frame[2..10].try_into().unwrap()) as usize),
                n => (2, n as usize),
            };
            assert_eq!(decoded_len, size);
            let mask = &frame[hdr_len..hdr_len + 4];
            let unmasked: Vec<u8> = frame[hdr_len + 4..]
                .iter()
                .enumerate()
                .map(|(i, b)| b ^ mask[i % 4])
                .collect();
            assert_eq!(unmasked, payload);
        }

        // 本機回環測試：握手 + 分片訊息 + Ping/Pong + Close
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(sock.try_clone().unwrap());
            let mut writer = BufWriter::new(sock);
            let mut line = String::new();
            loop {
                line.clear();
                std::io::BufRead::read_line(&mut reader, &mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
            }
            writer
                .write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n")
                .unwrap();
            writer.write_all(&build_server_frame(false, 0x1, b"hello ")).unwrap();
            writer.write_all(&build_server_frame(true, 0x9, b"ping")).unwrap();
            writer.write_all(&build_server_frame(true, 0x0, b"world")).unwrap();
            writer.write_all(&build_server_frame(true, 0x8, b"")).unwrap();
            writer.flush().unwrap();
            // 讀回用戶端自動回覆的 Pong
            let mut hdr = [0u8; 2];
            reader.read_exact(&mut hdr).unwrap();
            assert_eq!(hdr[0] & 0x0F, 0xA);
            assert!(hdr[1] & 0x80 != 0);
            let plen = (hdr[1] & 0x7F) as usize;
            let mut rest = vec![0u8; 4 + plen];
            reader.read_exact(&mut rest).unwrap();
            let pong: Vec<u8> = rest[4..].iter().enumerate().map(|(i, b)| b ^ rest[i % 4]).collect();
            assert_eq!(pong, b"ping");
        });

        let mut client = WsClient::connect(port, "/devtools/page/test").unwrap();
        let dl = Instant::now() + Duration::from_secs(3);
        assert_eq!(client.recv_text(dl).unwrap().as_deref(), Some("hello world"));
        assert_eq!(client.recv_text(dl).unwrap(), None);
        srv.join().unwrap();
    }

    #[test]
    fn http_get_localhost_reads_http11_keep_alive_by_content_length() {
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;
        use std::sync::mpsc::channel;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (done_tx, done_rx) = channel::<()>();
        let srv = std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(sock.try_clone().unwrap());
            let mut req_line = String::new();
            reader.read_line(&mut req_line).unwrap();
            assert!(req_line.contains("HTTP/1.1"), "應使用 HTTP/1.1：{req_line}");
            let mut line = String::new();
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
            }
            let payload = r#"[{"type":"page"}]"#;
            let mut writer = sock;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length:{}\r\nContent-Type:application/json\r\n\r\n{payload}",
                payload.len()
            );
            writer.write_all(resp.as_bytes()).unwrap();
            writer.flush().unwrap();
            // 故意保持連線開啟直到用戶端回傳完成，驗證不依賴 EOF 才結束。
            let _ = done_rx.recv_timeout(Duration::from_secs(3));
        });

        let started = Instant::now();
        let body = http_get_localhost(port, "/json/list").unwrap();
        assert_eq!(body, r#"[{"type":"page"}]"#);
        assert!(started.elapsed() < Duration::from_secs(2), "不應等待 keep-alive 逾時");
        let _ = done_tx.send(());
        srv.join().unwrap();
    }
}
