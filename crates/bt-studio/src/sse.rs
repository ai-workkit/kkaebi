//! 서버가 보내는 사건(SSE)을 조각마다 이어 `data:` 값만 꺼낸다. 주석 줄(`: ping`)은 버린다

#[derive(Debug, Default)]
pub struct SseParser {
    buf: String,
}

/// 사건 하나의 상한(바이트). 넘으면 버린다(상한은 모으기 전에 본다)
const MAX_EVENT: usize = 8 * 1024 * 1024;

impl SseParser {
    /// 조각을 먹이고 끝난 사건들의 data를 돌려준다
    pub fn feed(&mut self, chunk: &str) -> Vec<String> {
        if self.buf.len() + chunk.len() > MAX_EVENT {
            log::warn!("b-studio 사건이 너무 커서 버립니다");
            self.buf.clear();
            return Vec::new();
        }
        self.buf.push_str(&chunk.replace("\r\n", "\n"));
        let mut events = Vec::new();
        while let Some(end) = self.buf.find("\n\n") {
            let block: String = self.buf.drain(..end + 2).collect();
            let data: Vec<&str> = block
                .lines()
                .filter_map(|l| l.strip_prefix("data:"))
                .map(|d| d.strip_prefix(' ').unwrap_or(d))
                .collect();
            if !data.is_empty() {
                events.push(data.join("\n"));
            }
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_chunks_and_skips_comments() {
        let mut p = SseParser::default();
        assert!(p.feed(": ping\n\ndata: {\"a\"").is_empty());
        assert_eq!(
            p.feed(":1}\n\ndata: x\r\ndata: y\r\n\r\n"),
            vec!["{\"a\":1}".to_string(), "x\ny".to_string()]
        );
    }
}
