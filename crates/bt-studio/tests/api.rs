//! b-studio 계약(dj258255/b-studio#1003)의 모양으로 만든 응답을 작은 HTTP 서버로 흘려 손님을 확인한다.
//! 실제 b-studio에는 붙지 않는다

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::mpsc::{Receiver, channel};

use bt_studio::{AgentsMessage, Client, Connection, TerminalEvent, apply_agents};

/// 요청 하나를 받아 (요청 머리, 본문)을 넘기고 정해 둔 응답을 돌려주는 서버
fn serve_once(response: String) -> (u16, Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut head = String::new();
        let mut len = 0usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                len = v.trim().parse().unwrap_or(0);
            }
            if line == "\r\n" || line.is_empty() {
                break;
            }
            head.push_str(&line);
        }
        let mut body = vec![0u8; len];
        std::io::Read::read_exact(&mut reader, &mut body).unwrap();
        tx.send(format!("{head}\n{}", String::from_utf8_lossy(&body))).unwrap();
        let mut s = stream;
        s.write_all(response.as_bytes()).unwrap();
    });
    (port, rx)
}

fn json_response(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn client(port: u16) -> Client {
    Client::new(Connection::new(port, "tok123".into()))
}

#[test]
fn health_without_api_version_is_an_old_server() {
    let (port, rx) = serve_once(json_response(
        "200 OK",
        r#"{"status":"ok","app":"b-studio","terminal":true}"#,
    ));
    let h = client(port).health().unwrap();
    assert_eq!(h.api_version, None);
    let req = rx.recv().unwrap();
    assert!(req.starts_with("GET /api/health"));
    assert!(
        req.to_ascii_lowercase().contains("cookie: b_studio_local=tok123"),
        "토큰 쿠키를 싣는다"
    );
    assert!(!req.to_ascii_lowercase().contains("origin:"), "Origin은 싣지 않는다");
}

#[test]
fn health_rejects_other_apps() {
    let (port, _rx) = serve_once(json_response("200 OK", r#"{"status":"ok"}"#));
    assert!(client(port).health().is_err());
}

#[test]
fn agents_ignores_totals_and_unknown_fields() {
    let body = r#"{"items":[{"kind":"session","id":"s1","title":"주문 목록 필터","projectName":"shop","state":"working","attention":"approval","terminal":{"cli":"up","waiting":"permission","message":"Bash: pnpm test"},"gate":{"state":"passed","checkpoints":2},"now":{"tool":"Edit","target":"src/a.ts","at":"x"},"brandNew":1}],"totals":{"working":1}}"#;
    let (port, _rx) = serve_once(json_response("200 OK", body));
    let items = client(port).agents().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].project_name, "shop");
    assert_eq!(
        items[0].terminal.as_ref().unwrap().waiting.as_deref(),
        Some("permission")
    );
    assert_eq!(items[0].gate.as_ref().unwrap().checkpoints, 2);
}

#[test]
fn usage_limits_are_wrapped_in_accounts() {
    let body = r#"{"accounts":[{"id":"claude","backend":"claude-code","name":"기본","status":"ok","windows":[{"kind":"five_hour","usedPercent":23,"resetsAt":"2026-11-06T03:00:00Z","minutes":300}],"source":"statusline"}],"warning":"x"}"#;
    let (port, _rx) = serve_once(json_response("200 OK", body));
    let u = client(port).usage_limits().unwrap();
    assert_eq!(u.accounts[0].windows[0].used_percent, 23.0);
    assert_eq!(u.warning.as_deref(), Some("x"));
}

#[test]
fn error_body_message_is_surfaced() {
    let (port, _rx) = serve_once(json_response("409 Conflict", r#"{"error":"멈춘 세션입니다"}"#));
    let err = client(port).terminal_open("s1", 80, 24).unwrap_err().to_string();
    assert!(err.contains("409") && err.contains("멈춘 세션입니다"), "{err}");
}

#[test]
fn terminal_input_posts_the_documented_body() {
    let (port, rx) = serve_once(json_response("200 OK", "{}"));
    client(port).terminal_input("a/b", "안녕\r").unwrap();
    let req = rx.recv().unwrap();
    assert!(req.starts_with("POST /api/sessions/a%2Fb/terminal"), "{req}");
    let body: serde_json::Value = serde_json::from_str(req.split("\n\n").last().unwrap()).unwrap();
    assert_eq!(body, serde_json::json!({ "action": "input", "data": "안녕\r" }));
}

#[test]
fn terminal_stream_decodes_base64_and_reports_status() {
    // 사건 사이에 주석 줄, 끊긴 UTF-8 없음, 없는 id는 closed로
    let events = concat!(
        ": ping\n\n",
        "data: {\"id\":\"s1\",\"message\":{\"kind\":\"status\",\"state\":\"open\"}}\n\n",
        "data: {\"id\":\"s1\",\"message\":{\"kind\":\"data\",\"data\":\"7JWI64WVDQo=\"}}\n\n",
        "data: {\"id\":\"nope\",\"message\":{\"kind\":\"status\",\"state\":\"closed\"}}\n\n",
        "data: {\"id\":\"s1\",\"message\":{\"kind\":\"exit\",\"code\":0}}\n\n",
    );
    let resp = format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{events}");
    let (port, rx) = serve_once(resp);
    let mut got = Vec::new();
    client(port)
        .terminal_stream(&["s1", "nope"], |id, ev| {
            got.push((id.to_string(), ev));
            true
        })
        .unwrap();
    assert!(rx.recv().unwrap().starts_with("GET /api/terminals/stream?ids=s1,nope"));
    assert_eq!(
        got[0],
        (
            "s1".into(),
            TerminalEvent::Status {
                state: "open".into(),
                message: None
            }
        )
    );
    assert_eq!(
        got[1],
        ("s1".into(), TerminalEvent::Data("안녕\r\n".as_bytes().to_vec()))
    );
    assert_eq!(
        got[2].1,
        TerminalEvent::Status {
            state: "closed".into(),
            message: None
        }
    );
    assert_eq!(got[3].1, TerminalEvent::Exit(Some(0)));
}

#[test]
fn agents_delta_merges_in_server_order() {
    let full: AgentsMessage = serde_json::from_str(r#"{"type":"full","items":[{"kind":"session","id":"a","state":"idle"},{"kind":"session","id":"b","state":"idle"}]}"#).unwrap();
    let items = apply_agents(None, full).unwrap();
    let delta: AgentsMessage = serde_json::from_str(
        r#"{"type":"delta","items":[{"kind":"session","id":"c","state":"working"}],"removed":["a"],"order":["c","b"]}"#,
    )
    .unwrap();
    let next = apply_agents(Some(&items), delta).unwrap();
    assert_eq!(next.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), vec!["c", "b"]);
    let orphan: AgentsMessage = serde_json::from_str(r#"{"type":"delta","items":[],"removed":[],"order":[]}"#).unwrap();
    assert_eq!(apply_agents(None, orphan), None, "전체를 받기 전의 조각은 버린다");
}
