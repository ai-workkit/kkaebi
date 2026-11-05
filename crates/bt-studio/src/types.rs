//! b-studio가 주는 값의 꼴. 쓰는 필드만 적고 나머지는 버린다(desk의 types.ts와 같은 생각).
//! 경로와 모양은 docs/studio-api.md에 적었고, b-studio는 같은 목록을 계약 테스트로 고정한다(dj258255/b-studio#1003)

use serde::Deserialize;

/// `/api/agents` 항목
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    /// session·lane·fleet
    pub kind: String,
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub project_name: String,
    /// working·idle·booting·dormant·stopped·done·error
    #[serde(default)]
    pub state: String,
    /// question·approval·needs_review·gate_failed·error
    #[serde(default)]
    pub attention: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub terminal: Option<TerminalInfo>,
    #[serde(default)]
    pub gate: Option<Gate>,
    #[serde(default)]
    pub now: Option<Now>,
    #[serde(default)]
    pub last_message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TerminalInfo {
    /// up·down
    #[serde(default)]
    pub cli: String,
    /// permission·question·input·idle
    #[serde(default)]
    pub waiting: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Gate {
    /// verifying·passed·failed·none
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub checkpoints: u32,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Now {
    pub tool: String,
    #[serde(default)]
    pub target: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Overview {
    pub items: Vec<Item>,
}

/// `/api/agents/stream`의 한 조각
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum AgentsMessage {
    Full {
        items: Vec<Item>,
    },
    Delta {
        items: Vec<Item>,
        #[serde(default)]
        removed: Vec<String>,
        #[serde(default)]
        order: Vec<String>,
    },
}

/// 지금 목록에 조각을 합친다. 전체를 아직 받지 못했는데 조각이 오면 없다(desk의 applyAgentsMessage와 같다)
pub fn apply_agents(items: Option<&[Item]>, message: AgentsMessage) -> Option<Vec<Item>> {
    match message {
        AgentsMessage::Full { items } => Some(items),
        AgentsMessage::Delta {
            items: changed,
            removed,
            order,
        } => {
            let current = items?;
            let mut by_id: std::collections::HashMap<String, Item> =
                current.iter().cloned().map(|i| (i.id.clone(), i)).collect();
            for i in changed {
                by_id.insert(i.id.clone(), i);
            }
            for id in removed {
                by_id.remove(&id);
            }
            Some(order.iter().filter_map(|id| by_id.remove(id)).collect())
        }
    }
}

/// `/api/terminals/stream`의 한 조각
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TerminalEnvelope {
    pub id: String,
    pub message: TerminalMessage,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum TerminalMessage {
    /// 출력. base64
    Data {
        data: String,
    },
    /// closed·opening·open
    Status {
        state: String,
        #[serde(default)]
        message: Option<String>,
    },
    Exit {
        #[serde(default)]
        code: Option<i64>,
    },
    Cli {
        alive: bool,
    },
    Warning {
        message: String,
    },
}

/// `/api/usage/limits`
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct UsageLimits {
    #[serde(default)]
    pub accounts: Vec<AccountLimits>,
    #[serde(default)]
    pub warning: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountLimits {
    pub id: String,
    pub backend: String,
    #[serde(default)]
    pub name: Option<String>,
    /// ok·warn·exhausted·idle·unknown·unsupported
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub windows: Vec<LimitWindow>,
    #[serde(default)]
    pub stale: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitWindow {
    /// five_hour·weekly·other
    pub kind: String,
    pub used_percent: f64,
    /// ISO 8601
    #[serde(default)]
    pub resets_at: Option<String>,
}

/// `/api/projects` 항목
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Project {
    pub id: String,
    pub name: String,
}

/// `/api/health`
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Health {
    #[serde(default)]
    pub app: Option<String>,
    /// 없으면 옛 판(2026-11-06 이전 서버)
    #[serde(default)]
    pub api_version: Option<u32>,
}
