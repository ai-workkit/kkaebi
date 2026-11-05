//! b-studio API 손님. desk(apps/cli/src/desk/client.ts)와 같은 연결 규칙을 쓴다.
//!
//! - 주소는 이 컴퓨터(127.0.0.1)만. b-studio가 터미널 통로를 이 컴퓨터 주소로 온 요청에만 연다
//! - 포트는 `~/.cache/b-studio/launch/studio.pid`의 port, 없으면 3000
//! - 토큰은 `B_STUDIO_LOCAL_TOKEN_FILE` 또는 `~/.cache/b-studio/launch/local-token`을 읽기만 하고, 쿠키 `b_studio_local`로 싣는다.
//!   토큰은 기록에 남기지 않는다(SECURITY.md)

use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::sse::SseParser;
use crate::types::*;

const COOKIE: &str = "b_studio_local";
/// 터미널 입력 한 번의 크기(글자 수). b-studio 상한(262144자)보다 작게 나눈다
pub const INPUT_CHUNK: usize = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum StudioError {
    #[error("b-studio를 찾지 못했습니다: {0}")]
    NotFound(String),
    #[error("b-studio가 {status}로 답했습니다: {message}")]
    Status { status: u16, message: String },
    #[error("b-studio에 닿지 못했습니다: {0}")]
    Transport(String),
    #[error("b-studio 응답을 읽지 못했습니다: {0}")]
    Decode(String),
}

/// 띄워 둔 b-studio의 주소와 토큰
#[derive(Clone)]
pub struct Connection {
    pub origin: String,
    token: String,
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 토큰은 찍지 않는다
        f.debug_struct("Connection")
            .field("origin", &self.origin)
            .finish_non_exhaustive()
    }
}

fn launch_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join(".cache/b-studio/launch")
}

impl Connection {
    /// 띄워 둔 b-studio를 찾는다(desk의 findStudio와 같은 순서)
    pub fn find() -> Result<Self, StudioError> {
        let port = std::fs::read_to_string(launch_dir().join("studio.pid"))
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|v| v.get("port")?.as_u64())
            .filter(|p| *p > 0 && *p < 65536)
            .unwrap_or(3000);
        let token_file = std::env::var_os("B_STUDIO_LOCAL_TOKEN_FILE")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| launch_dir().join("local-token"));
        let token = std::fs::read_to_string(&token_file)
            .map(|t| t.trim().to_string())
            .unwrap_or_default();
        if token.is_empty() {
            return Err(StudioError::NotFound(
                "로컬 토큰이 없습니다. 먼저 b-studio를 띄우세요".into(),
            ));
        }
        Ok(Self::new(port as u16, token))
    }

    pub fn new(port: u16, token: String) -> Self {
        Self {
            origin: format!("http://127.0.0.1:{port}"),
            token,
        }
    }
}

/// b-studio 손님
#[derive(Clone)]
pub struct Client {
    conn: Connection,
    agent: ureq::Agent,
    /// 사건 통로용(전체 시간 상한 없음)
    stream_agent: ureq::Agent,
}

impl Client {
    pub fn new(conn: Connection) -> Self {
        let base = |global: Option<Duration>| -> ureq::Agent {
            ureq::Agent::config_builder()
                .http_status_as_error(false)
                .timeout_connect(Some(Duration::from_secs(2)))
                .timeout_global(global)
                .build()
                .into()
        };
        Self {
            conn,
            agent: base(Some(Duration::from_secs(15))),
            stream_agent: base(None),
        }
    }

    pub fn origin(&self) -> &str {
        &self.conn.origin
    }

    fn cookie(&self) -> String {
        format!("{COOKIE}={}", self.conn.token)
    }

    fn finish<T: DeserializeOwned>(
        &self,
        path: &str,
        resp: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    ) -> Result<T, StudioError> {
        let mut resp = resp.map_err(|e| StudioError::Transport(e.to_string()))?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| StudioError::Decode(e.to_string()))?;
        if !(200..300).contains(&status) {
            let message = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v.get("error")?.as_str().map(str::to_string))
                .unwrap_or_else(|| path.to_string());
            return Err(StudioError::Status { status, message });
        }
        let text = if text.trim().is_empty() { "{}".to_string() } else { text };
        serde_json::from_str(&text).map_err(|e| StudioError::Decode(format!("{path}: {e}")))
    }

    fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, StudioError> {
        let resp = self
            .agent
            .get(format!("{}{path}", self.conn.origin))
            .header("cookie", self.cookie())
            .call();
        self.finish(path, resp)
    }

    fn post<T: DeserializeOwned>(&self, path: &str, body: Value) -> Result<T, StudioError> {
        let resp = self
            .agent
            .post(format!("{}{path}", self.conn.origin))
            .header("cookie", self.cookie())
            .send_json(body);
        self.finish(path, resp)
    }

    /// 떠 있는 서버가 b-studio인가. apiVersion이 없으면 옛 판이다
    pub fn health(&self) -> Result<Health, StudioError> {
        let h: Health = self.get("/api/health")?;
        if h.app.as_deref() != Some("b-studio") {
            // b-studio도 표지(app)가 없는 서버를 다른 프로그램으로 본다(b-studio ADR-186). 표지가 생기기 전의 아주 옛 판일 수 있다
            return Err(StudioError::NotFound(format!(
                "{}의 서버가 b-studio 표지를 주지 않습니다(다른 프로그램이거나 2026-10 이전 판). b-studio를 다시 띄우세요",
                self.conn.origin
            )));
        }
        Ok(h)
    }

    pub fn agents(&self) -> Result<Vec<Item>, StudioError> {
        Ok(self.get::<Overview>("/api/agents")?.items)
    }

    pub fn projects(&self) -> Result<Vec<Project>, StudioError> {
        self.get("/api/projects")
    }

    pub fn usage_limits(&self) -> Result<UsageLimits, StudioError> {
        self.get("/api/usage/limits")
    }

    /// 세션 터미널을 연다(이미 열렸으면 크기만 맞춘다). 멈춘 세션은 409
    pub fn terminal_open(&self, id: &str, cols: u16, rows: u16) -> Result<(), StudioError> {
        let _: Value = self.post(
            &terminal_path(id),
            json!({ "action": "open", "cols": cols, "rows": rows }),
        )?;
        Ok(())
    }

    pub fn terminal_resize(&self, id: &str, cols: u16, rows: u16) -> Result<(), StudioError> {
        let _: Value = self.post(
            &terminal_path(id),
            json!({ "action": "resize", "cols": cols, "rows": rows }),
        )?;
        Ok(())
    }

    /// 입력을 보낸다. 글자 경계에서 64Ki자씩 나눠 차례로 보낸다
    pub fn terminal_input(&self, id: &str, data: &str) -> Result<(), StudioError> {
        for chunk in chunk_chars(data, INPUT_CHUNK) {
            let _: Value = self.post(&terminal_path(id), json!({ "action": "input", "data": chunk }))?;
        }
        Ok(())
    }

    /// 사건 통로 하나를 끝날 때까지 읽는다. `on_data`가 거짓을 돌려주면 멈춘다
    fn stream(&self, path: &str, mut on_data: impl FnMut(&str) -> bool) -> Result<(), StudioError> {
        let resp = self
            .stream_agent
            .get(format!("{}{path}", self.conn.origin))
            .header("cookie", self.cookie())
            .header("accept", "text/event-stream")
            .call()
            .map_err(|e| StudioError::Transport(e.to_string()))?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let text = resp.into_body().read_to_string().unwrap_or_default();
            let message = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v.get("error")?.as_str().map(str::to_string))
                .unwrap_or_else(|| path.to_string());
            return Err(StudioError::Status { status, message });
        }
        let mut reader = resp.into_body().into_reader();
        let mut parser = SseParser::default();
        let mut buf = vec![0u8; 64 * 1024];
        let mut pending = Vec::new();
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| StudioError::Transport(e.to_string()))?;
            if n == 0 {
                return Ok(());
            }
            pending.extend_from_slice(&buf[..n]);
            // UTF-8 글자 한가운데서 끊긴 조각은 다음 읽기와 잇는다
            let valid = match std::str::from_utf8(&pending) {
                Ok(_) => pending.len(),
                Err(e) => e.valid_up_to(),
            };
            let text = String::from_utf8_lossy(&pending[..valid]).into_owned();
            pending.drain(..valid);
            for data in parser.feed(&text) {
                if !on_data(&data) {
                    return Ok(());
                }
            }
        }
    }

    /// 에이전트 목록 통로. 합친 전체 목록을 넘긴다
    pub fn agents_stream(&self, mut on_items: impl FnMut(&[Item]) -> bool) -> Result<(), StudioError> {
        let mut items: Option<Vec<Item>> = None;
        self.stream("/api/agents/stream", |data| {
            let Ok(msg) = serde_json::from_str::<AgentsMessage>(data) else {
                return true;
            };
            if let Some(next) = apply_agents(items.as_deref(), msg) {
                let keep = on_items(&next);
                items = Some(next);
                return keep;
            }
            true
        })
    }

    /// 세션 터미널 통로. 출력은 base64를 풀어 넘긴다. 통로를 새로 열면 b-studio가 최근 출력부터 다시 보낸다
    pub fn terminal_stream(
        &self,
        ids: &[&str],
        mut on_msg: impl FnMut(&str, TerminalEvent) -> bool,
    ) -> Result<(), StudioError> {
        let query: String = ids.iter().map(|i| encode_component(i)).collect::<Vec<_>>().join(",");
        self.stream(&format!("/api/terminals/stream?ids={query}"), |data| {
            let Ok(env) = serde_json::from_str::<TerminalEnvelope>(data) else {
                return true;
            };
            let ev = match env.message {
                TerminalMessage::Data { data } => {
                    use base64::Engine;
                    match base64::engine::general_purpose::STANDARD.decode(data.as_bytes()) {
                        Ok(bytes) => TerminalEvent::Data(bytes),
                        Err(_) => return true,
                    }
                }
                TerminalMessage::Status { state, message } => TerminalEvent::Status { state, message },
                TerminalMessage::Exit { code } => TerminalEvent::Exit(code),
                TerminalMessage::Cli { alive } => TerminalEvent::Cli(alive),
                TerminalMessage::Warning { message } => TerminalEvent::Warning(message),
            };
            on_msg(&env.id, ev)
        })
    }
}

/// 세션 터미널 통로에서 온 것(출력은 풀어 둔 바이트)
#[derive(Debug, Clone, PartialEq)]
pub enum TerminalEvent {
    Data(Vec<u8>),
    Status { state: String, message: Option<String> },
    Exit(Option<i64>),
    Cli(bool),
    Warning(String),
}

fn terminal_path(id: &str) -> String {
    format!("/api/sessions/{}/terminal", encode_component(id))
}

/// 경로 조각 인코딩(영숫자와 -_.~만 그대로)
pub fn encode_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// 글자 경계에서 `max`자씩 나눈다
pub fn chunk_chars(s: &str, max: usize) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut count = 0;
    for (i, _) in s.char_indices() {
        if count == max {
            out.push(&s[start..i]);
            start = i;
            count = 0;
        }
        count += 1;
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_path_encoded() {
        assert_eq!(encode_component("abc-1_2.x"), "abc-1_2.x");
        assert_eq!(encode_component("plan:1/2"), "plan%3A1%2F2");
    }

    #[test]
    fn input_chunks_keep_characters_whole() {
        let s = "가".repeat(5) + "ab";
        let parts = chunk_chars(&s, 3);
        assert_eq!(parts, vec!["가가가", "가가a", "b"]);
        assert_eq!(chunk_chars("", 3), Vec::<&str>::new());
    }

    #[test]
    fn connection_debug_hides_token() {
        let c = Connection::new(3000, "secret-token".into());
        assert!(!format!("{c:?}").contains("secret"));
    }
}
