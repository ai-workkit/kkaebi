//! `btctl studio …`: b-studio 세션을 보거나 그 터미널에 붙는다.
//!
//! `attach`는 다리다. b-studio의 세션 터미널 출력을 이 터미널에 그대로 쓰고, 키 입력을 b-studio 입력 API로 보낸다.
//! b-terminal은 이 명령을 탭에서 띄워 세션을 연다. Ghostty 같은 다른 터미널에서도 똑같이 쓸 수 있다

use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bt_studio::{Client, Connection, StudioError, TerminalEvent};

/// 붙은 동안 떼어 내는 키: Ctrl-] (telnet과 같다)
const DETACH: u8 = 0x1d;

fn connect() -> Result<Client, StudioError> {
    let client = Client::new(Connection::find()?);
    let health = client.health()?;
    if health.api_version.is_none() {
        // 옛 서버(apiVersion이 없던 판)도 같은 경로를 쓴다. 알리기만 한다
        log::debug!("b-studio가 apiVersion을 주지 않습니다(옛 판)");
    }
    Ok(client)
}

pub fn run(args: &[String]) -> Result<String, String> {
    match args.first().map(String::as_str) {
        Some("list") => list().map_err(|e| e.to_string()),
        Some("usage") => usage().map_err(|e| e.to_string()),
        Some("attach") => {
            let id = args
                .get(1)
                .ok_or("attach 뒤에 세션 id가 필요합니다(btctl studio list로 봅니다)")?;
            attach(id).map(|_| String::new())
        }
        _ => Err("사용: btctl studio list | usage | attach <세션 id>".into()),
    }
}

fn list() -> Result<String, StudioError> {
    let items = connect()?.agents()?;
    if items.is_empty() {
        return Ok("세션이 없습니다".into());
    }
    Ok(items
        .iter()
        .map(|i| {
            let wait = i.terminal.as_ref().and_then(|t| t.waiting.clone()).unwrap_or_default();
            let attention = i.attention.clone().unwrap_or_default();
            format!(
                "{:<24} {:<10} {:<9} {:<10} {}",
                bt_core::proto::printable(&i.id),
                bt_core::proto::printable(&i.project_name),
                i.state,
                if attention.is_empty() { wait } else { attention },
                bt_core::proto::printable(&i.title)
            )
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

fn usage() -> Result<String, StudioError> {
    let limits = connect()?.usage_limits()?;
    let mut lines: Vec<String> = limits
        .accounts
        .iter()
        .map(|a| {
            let windows: Vec<String> = a
                .windows
                .iter()
                .map(|w| format!("{} {:.0}%", w.kind, w.used_percent))
                .collect();
            format!(
                "{:<14} {:<12} {:<10} {}",
                a.name.clone().unwrap_or_else(|| a.id.clone()),
                a.backend,
                a.status,
                windows.join(" · ")
            )
        })
        .collect();
    if let Some(w) = limits.warning {
        lines.push(format!("주의: {w}"));
    }
    Ok(lines.join("\n"))
}

/// 표준 입력을 날것 모드로 바꾸고, 떨어뜨리면 되돌린다
struct RawMode {
    original: Option<rustix::termios::Termios>,
}

impl RawMode {
    fn enter() -> Self {
        let stdin = std::io::stdin();
        let original = rustix::termios::tcgetattr(stdin.as_fd()).ok();
        if let Some(orig) = &original {
            let mut raw = orig.clone();
            raw.make_raw();
            let _ = rustix::termios::tcsetattr(stdin.as_fd(), rustix::termios::OptionalActions::Now, &raw);
        }
        Self { original }
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        if let Some(orig) = &self.original {
            let _ = rustix::termios::tcsetattr(std::io::stdin().as_fd(), rustix::termios::OptionalActions::Now, orig);
        }
    }
}

fn window_size() -> (u16, u16) {
    rustix::termios::tcgetwinsize(std::io::stdout().as_fd())
        .map(|w| (w.ws_col.max(2), w.ws_row.max(1)))
        .unwrap_or((80, 24))
}

fn say(msg: &str) {
    // 날것 모드라 줄바꿈은 CR LF로
    let mut out = std::io::stdout().lock();
    let _ = write!(out, "\r\n\x1b[2m[b-studio] {msg}\x1b[0m\r\n");
    let _ = out.flush();
}

fn attach(id: &str) -> Result<(), String> {
    let client = connect().map_err(|e| e.to_string())?;
    let (cols, rows) = window_size();
    client.terminal_open(id, cols, rows).map_err(|e| match e {
        StudioError::Status { status: 409, message } => {
            format!("{message} (멈춘 세션이면 b-studio에서 이어서 작업한 뒤 다시 붙습니다)")
        }
        other => other.to_string(),
    })?;
    let _raw = RawMode::enter();
    let done = Arc::new(AtomicBool::new(false));

    // 출력: 통로가 끊기면 1초 뒤 다시 붙는다(다시 붙으면 b-studio가 최근 출력부터 다시 보낸다)
    {
        let client = client.clone();
        let id = id.to_string();
        let done = done.clone();
        std::thread::spawn(move || {
            while !done.load(Ordering::Acquire) {
                let result = client.terminal_stream(&[id.as_str()], |_, ev| {
                    match ev {
                        TerminalEvent::Data(bytes) => {
                            let mut out = std::io::stdout().lock();
                            let _ = out.write_all(&bytes);
                            let _ = out.flush();
                        }
                        TerminalEvent::Exit(code) => {
                            say(&format!(
                                "세션 터미널이 끝났습니다{}",
                                code.map(|c| format!("({c})")).unwrap_or_default()
                            ));
                            done.store(true, Ordering::Release);
                            return false;
                        }
                        TerminalEvent::Status { state, message } if state == "closed" => {
                            say(&message.unwrap_or_else(|| "세션 터미널이 닫혔습니다".into()));
                            done.store(true, Ordering::Release);
                            return false;
                        }
                        TerminalEvent::Warning(w) => say(&w),
                        _ => {}
                    }
                    !done.load(Ordering::Acquire)
                });
                if done.load(Ordering::Acquire) {
                    break;
                }
                if let Err(e) = result {
                    say(&format!("통로가 끊겼습니다: {e} — 다시 붙는 중"));
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            // 입력을 기다리는 본 스레드를 풀어 준다
            std::process::exit(0);
        });
    }

    // 창 크기: 바뀌면 알린다
    {
        let client = client.clone();
        let id = id.to_string();
        let done = done.clone();
        std::thread::spawn(move || {
            let mut last = (cols, rows);
            while !done.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(250));
                let now = window_size();
                if now != last {
                    last = now;
                    let _ = client.terminal_resize(&id, now.0, now.1);
                }
            }
        });
    }

    // 입력: 글자 경계가 끊긴 바이트는 다음 읽기와 잇는다
    let mut stdin = std::io::stdin().lock();
    let mut buf = [0u8; 8192];
    let mut pending: Vec<u8> = Vec::new();
    while !done.load(Ordering::Acquire) {
        let n = match stdin.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if buf[..n].contains(&DETACH) {
            say("떼어 냈습니다(세션은 b-studio에서 계속 돕니다)");
            break;
        }
        pending.extend_from_slice(&buf[..n]);
        let valid = match std::str::from_utf8(&pending) {
            Ok(_) => pending.len(),
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            // 깨진 바이트는 버린다
            Err(e) => {
                pending.drain(..e.valid_up_to() + e.error_len().unwrap_or(1));
                continue;
            }
        };
        let text = String::from_utf8_lossy(&pending[..valid]).into_owned();
        pending.drain(..valid);
        if let Err(e) = client.terminal_input(id, &text) {
            say(&format!("입력을 보내지 못했습니다: {e}"));
        }
    }
    done.store(true, Ordering::Release);
    Ok(())
}
