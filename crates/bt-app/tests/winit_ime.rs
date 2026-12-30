//! `vendor/winit`의 macOS 입력기 상태 기계(vendor/README.md, #502·#1225)를 창 없이 시험한다.
//!
//! `vendor/`는 작업 공간 밖이라 그 안의 시험은 `cargo test --workspace`가 돌리지 않는다. 그래서 AppKit을 쓰지 않는
//! 파일 하나를 여기로 끌어와 모든 OS의 CI에서 돌린다. 아래 호출 순서는 시험이 정한 것이고, 실제 입력기가 부르는
//! 순서를 기록한 것이 아니다.

#[path = "../../../vendor/winit/src/platform_impl/macos/ime_state.rs"]
mod ime_state;

use ime_state::{ImeMachine, ImeState};

/// 앱이 winit에서 받는 것.
#[derive(Debug, PartialEq, Eq)]
enum Sent {
    Commit(String),
    Key,
}
use Sent::Key;

fn commit(text: &str) -> Sent {
    Sent::Commit(text.to_owned())
}

/// `view.rs`가 상태 기계를 부르는 방식을 그대로 옮긴 것. 조합 글자는 있고 없음만 쥔다.
#[derive(Default)]
struct View {
    ime: ImeMachine,
    marked: bool,
    sent: Vec<Sent>,
}

impl View {
    fn insert(&mut self, text: &str) {
        if self.ime.insert_text(self.marked, text) {
            self.sent.push(commit(text));
        }
    }

    fn mark(&mut self, text: &str) {
        self.marked = !text.is_empty();
        self.ime.set_marked_text(self.marked);
    }

    fn unmark(&mut self) {
        self.marked = false;
        self.ime.unmark_text();
    }

    fn command(&mut self) {
        self.ime.do_command(self.marked);
    }

    /// `keyDown:` 하나. `calls`는 그 안에서 입력기가 부르는 것이다. 앱이 받은 것을 돌려준다.
    fn key(&mut self, calls: impl FnOnce(&mut Self)) -> Vec<Sent> {
        self.ime.begin_key(self.marked);
        calls(self);
        let outcome = self.ime.end_key();
        if outcome.clear_marked_text {
            self.marked = false;
        }
        if outcome.send_key {
            self.sent.push(Key);
        }
        std::mem::take(&mut self.sent)
    }
}

/// `text`를 조합 중인 화면.
fn composing(text: &str) -> View {
    let mut view = View::default();
    assert_eq!(view.key(|v| v.mark(text)), []);
    assert_eq!(view.ime.state(), ImeState::Preedit);
    view
}

/// 입력기 호출 하나(또는 몇 개)의 이름과 흉내.
type Call = (&'static str, fn(&mut View));

/// 확정과 다음 글자 사이에 입력기가 부를 수 있는 것.
const BETWEEN: [Call; 4] = [
    ("없음", |_| {}),
    ("setMarkedText(\"\")", |v| v.mark("")),
    ("unmarkText", View::unmark),
    ("setMarkedText(\"\") 뒤 unmarkText", |v| {
        v.mark("");
        v.unmark();
    }),
];

#[test]
fn punctuation_after_commit_survives_any_call_between() {
    for text in ["?", "/", "!", "1", ",", ".", " "] {
        for (name, between) in BETWEEN {
            let mut view = composing("김");
            let sent = view.key(|v| {
                v.insert("김");
                between(v);
                v.insert(text);
            });
            assert_eq!(
                sent,
                [commit("김"), commit(text)],
                "가운데 호출: {name}, 글자: {text:?}"
            );
            // 다음 키는 평소대로 간다
            assert_eq!(view.key(|v| v.insert("a")), [Key]);
        }
    }
}

#[test]
fn commit_after_preedit_is_cleared_first() {
    for (name, between) in &BETWEEN[1..] {
        let mut view = composing("김");
        let sent = view.key(|v| {
            between(v);
            v.insert("김");
            v.insert("?");
        });
        assert_eq!(sent, [commit("김"), commit("?")], "먼저 부른 것: {name}");
    }
}

#[test]
fn composition_started_and_committed_in_one_key() {
    let mut view = View::default();
    view.key(|v| v.mark("ㅎ"));
    view.key(|v| v.insert("ㅎ"));
    let sent = view.key(|v| {
        v.mark("´");
        v.insert("´");
        v.unmark();
        v.insert("q");
    });
    assert_eq!(sent, [commit("´"), commit("q")]);
}

#[test]
fn text_marked_and_committed_in_one_key_is_not_sent_again_as_a_key() {
    // 조합 없이 시작해 끝에도 조합이 없는 키: 시작과 끝의 상태가 모두 Ground다
    let clear: [Call; 3] = [BETWEEN[1], BETWEEN[2], BETWEEN[3]];
    for (name, after) in clear {
        let mut view = View::default();
        view.key(|v| v.mark("ㅎ"));
        view.key(|v| v.insert("ㅎ"));
        assert_eq!(view.ime.state(), ImeState::Ground);
        let sent = view.key(|v| {
            v.mark(" ");
            v.insert(" ");
            after(v);
        });
        assert_eq!(sent, [commit(" ")], "뒤에 부른 것: {name}");

        // 명령이 오면 키는 전처럼 앱에 간다
        let sent = view.key(|v| {
            v.mark(" ");
            v.insert(" ");
            after(v);
            v.command();
        });
        assert_eq!(sent, [commit(" "), Key], "뒤에 부른 것: {name}");
    }
}

#[test]
fn enter_while_composing_commits_and_sends_the_key() {
    for (name, between) in BETWEEN {
        let mut view = composing("안");
        let sent = view.key(|v| {
            v.insert("안");
            between(v);
            v.command();
        });
        assert_eq!(sent, [commit("안"), Key], "가운데 호출: {name}");
    }
}

#[test]
fn command_keys_go_to_the_app() {
    // 방향키·Tab·Backspace·Esc·Ctrl-C: doCommandBySelector 길
    let mut view = composing("안");
    assert_eq!(view.key(View::command), [Key]);

    let mut view = View::default();
    assert_eq!(view.key(View::command), [Key]);

    // Ctrl-C가 insertText(제어 문자)로 와도 Commit이 아니다
    let mut view = composing("안");
    assert_eq!(
        view.key(|v| {
            v.insert("안");
            v.insert("\u{3}");
            v.command();
        }),
        [commit("안"), Key]
    );
}

#[test]
fn composing_keys_are_not_sent_to_the_app() {
    let mut view = composing("に");
    // 변환 중: 조합을 유지하거나 바꾼다
    assert_eq!(view.key(|v| v.mark("にほ")), []);
    assert_eq!(view.key(|_| {}), []);
    // Enter로 변환만 확정: 명령이 오지 않는다
    assert_eq!(view.key(|v| v.insert("日本")), [commit("日本")]);
}

#[test]
fn candidate_selection_is_committed_once() {
    for (name, after) in BETWEEN {
        let mut view = composing("ni");
        let sent = view.key(|v| {
            v.insert("你");
            after(v);
        });
        assert_eq!(sent, [commit("你")], "뒤에 부른 것: {name}");
    }
}

#[test]
fn deleting_the_last_composing_letter_sends_nothing() {
    for text in [None, Some("")] {
        let mut view = composing("ㅎ");
        let sent = view.key(|v| {
            v.mark("");
            if let Some(text) = text {
                v.insert(text);
            }
        });
        assert_eq!(sent, [], "insertText: {text:?}");
    }
}

#[test]
fn plain_typing_stays_keyboard_input() {
    let mut view = View::default();
    assert_eq!(view.key(|v| v.insert("a")), [Key]);

    // 입력기가 켜진 뒤의 영문 입력도 같다
    let mut view = composing("ㅎ");
    view.key(|v| v.insert("ㅎ"));
    assert_eq!(view.key(|v| v.insert("a")), [Key]);
    assert_eq!(view.key(|v| v.insert("?")), [Key]);
}

#[test]
fn nothing_carries_over_to_text_inserted_outside_a_key() {
    // 그림 문자 창처럼 keyDown 없이 오는 insertText는 전과 같이 버린다
    let mut view = composing("김");
    view.key(|v| v.insert("김"));
    view.insert("x");
    assert_eq!(view.sent, []);
}

#[test]
fn disabled_ime_never_commits() {
    // ime_allowed=false: view.rs는 interpretKeyEvents를 부르지 않고 상태를 끈다
    let mut view = composing("김");
    assert!(view.ime.disable());
    assert!(!view.ime.disable());
    view.marked = false;
    assert_eq!(view.key(|_| {}), [Key]);
    assert!(!view.ime.unmark_text());

    // 입력 소스 전환: 조합 글자가 남아 있어도 Disabled면 Commit하지 않는다
    let mut view = composing("김");
    assert!(view.ime.disable());
    assert_eq!(
        view.key(|v| {
            v.insert("김");
            v.insert("a");
        }),
        [Key]
    );
    assert!(view.ime.set_marked_text(true));
    assert_eq!(view.ime.state(), ImeState::Preedit);
}

#[test]
fn discarding_marked_text_leaves_preedit() {
    let mut view = composing("김");
    view.marked = false;
    view.ime.discard();
    assert_eq!(view.ime.state(), ImeState::Ground);
    assert_eq!(view.key(|v| v.insert("a")), [Key]);
}
