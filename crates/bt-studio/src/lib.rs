//! b-studio API 손님(ADR-003). 창을 모른다.
//!
//! b-studio는 검증 관문이고 b-terminal은 그 화면이다(b-studio ADR-191). 쓰는 경로는 docs/studio-api.md에 있다

mod client;
pub mod sse;
pub mod types;

pub use client::{Client, Connection, INPUT_CHUNK, StudioError, TerminalEvent, chunk_chars, encode_component};
pub use types::*;
