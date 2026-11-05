//! b-studio를 지켜본다: 떠 있으면 에이전트 목록 통로와 사용량을 받아 창 스레드에 넘긴다.
//! b-studio가 없으면 10초마다 다시 찾는다. 사용량은 1분마다 묻는다(b-studio가 모아 둔 값이라 b-studio 쪽 부담이 없다)

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bt_studio::{AccountLimits, Client, Connection, Item};
use winit::event_loop::EventLoopProxy;

use crate::app::UserEvent;

#[derive(Debug, Clone)]
pub enum StudioEvent {
    Connected { api_version: Option<u32> },
    Disconnected(String),
    Items(Vec<Item>),
    Usage(Vec<AccountLimits>),
}

pub fn start(proxy: EventLoopProxy<UserEvent>) {
    let connected = Arc::new(AtomicBool::new(false));
    {
        let proxy = proxy.clone();
        let connected = connected.clone();
        let _ = std::thread::Builder::new()
            .name("bt-studio-agents".into())
            .spawn(move || {
                let mut last_error = String::new();
                loop {
                    let result = Connection::find()
                        .map(Client::new)
                        .and_then(|c| c.health().map(|h| (c, h)));
                    match result {
                        Ok((client, health)) => {
                            connected.store(true, Ordering::Release);
                            let _ = proxy.send_event(UserEvent::Studio(StudioEvent::Connected {
                                api_version: health.api_version,
                            }));
                            let p = proxy.clone();
                            let end = client.agents_stream(|items| {
                                p.send_event(UserEvent::Studio(StudioEvent::Items(items.to_vec())))
                                    .is_ok()
                            });
                            connected.store(false, Ordering::Release);
                            let why = match end {
                                Ok(()) => "b-studio가 목록 통로를 닫았습니다".to_string(),
                                Err(e) => e.to_string(),
                            };
                            let _ = proxy.send_event(UserEvent::Studio(StudioEvent::Disconnected(why)));
                            std::thread::sleep(Duration::from_secs(2));
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            if msg != last_error {
                                log::info!("{msg}");
                                last_error = msg;
                            }
                            std::thread::sleep(Duration::from_secs(10));
                        }
                    }
                }
            });
    }
    let _ = std::thread::Builder::new()
        .name("bt-studio-usage".into())
        .spawn(move || {
            loop {
                if connected.load(Ordering::Acquire) {
                    if let Ok(limits) = Connection::find().map(Client::new).and_then(|c| c.usage_limits()) {
                        if proxy
                            .send_event(UserEvent::Studio(StudioEvent::Usage(limits.accounts)))
                            .is_err()
                        {
                            return;
                        }
                    }
                    std::thread::sleep(Duration::from_secs(60));
                } else {
                    std::thread::sleep(Duration::from_secs(5));
                }
            }
        });
}

/// b-studio 항목의 상태를 사이드바 상태로
pub fn item_state(item: &Item) -> bt_core::AgentState {
    use bt_core::{AgentState, WaitReason};
    if let Some(wait) = item.terminal.as_ref().and_then(|t| t.waiting.as_deref()) {
        return match wait {
            "permission" => AgentState::Waiting(WaitReason::Permission),
            "question" => AgentState::Waiting(WaitReason::Question),
            "input" => AgentState::Waiting(WaitReason::Input),
            _ => AgentState::Idle,
        };
    }
    match item.attention.as_deref() {
        Some("approval") => return AgentState::Waiting(WaitReason::Permission),
        Some("question") => return AgentState::Waiting(WaitReason::Question),
        Some("error") | Some("gate_failed") => return AgentState::Error,
        Some("needs_review") => return AgentState::Done,
        _ => {}
    }
    match item.state.as_str() {
        "working" | "booting" => AgentState::Working,
        "done" => AgentState::Done,
        "error" => AgentState::Error,
        _ => AgentState::Idle,
    }
}

/// 사이드바 설명 줄: 기다리는 까닭 → 지금 도구 → 프로젝트·게이트
pub fn item_detail(item: &Item) -> String {
    if let Some(m) = item
        .terminal
        .as_ref()
        .and_then(|t| t.message.clone())
        .filter(|m| !m.is_empty())
    {
        return m;
    }
    if let Some(r) = item.reason.clone().filter(|r| !r.is_empty()) {
        return r;
    }
    if let Some(now) = &item.now {
        return match &now.target {
            Some(t) => format!("{}: {t}", now.tool),
            None => now.tool.clone(),
        };
    }
    let gate = match item.gate.as_ref().map(|g| g.state.as_str()) {
        Some("passed") => " · 게이트 통과",
        Some("failed") => " · 게이트 실패",
        Some("verifying") => " · 검증 중",
        _ => "",
    };
    format!("{}{gate}", item.project_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bt_core::{AgentState, WaitReason};

    fn item(json: &str) -> Item {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn terminal_wait_and_attention_map_to_states() {
        let i = item(
            r#"{"kind":"session","id":"a","state":"working","terminal":{"cli":"up","waiting":"permission","message":"Bash: pnpm test"}}"#,
        );
        assert_eq!(item_state(&i), AgentState::Waiting(WaitReason::Permission));
        assert_eq!(item_detail(&i), "Bash: pnpm test");
        let i =
            item(r#"{"kind":"session","id":"a","state":"idle","attention":"gate_failed","reason":"계약 검사 실패"}"#);
        assert_eq!(item_state(&i), AgentState::Error);
        assert_eq!(item_detail(&i), "계약 검사 실패");
        let i = item(
            r#"{"kind":"session","id":"a","state":"working","projectName":"shop","now":{"tool":"Edit","target":"src/a.ts"}}"#,
        );
        assert_eq!(item_state(&i), AgentState::Working);
        assert_eq!(item_detail(&i), "Edit: src/a.ts");
        let i = item(
            r#"{"kind":"session","id":"a","state":"idle","projectName":"shop","gate":{"state":"passed","checkpoints":1}}"#,
        );
        assert_eq!(item_detail(&i), "shop · 게이트 통과");
    }
}
