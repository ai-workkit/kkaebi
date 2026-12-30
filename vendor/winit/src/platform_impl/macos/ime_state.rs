//! macOS 입력기 호출(`insertText`·`setMarkedText`·`unmarkText`·`doCommandBySelector`)을 받아
//! 무엇을 앱에 보낼지 정하는 상태 기계. b-terminal 패치(vendor/README.md, #1225).
//!
//! AppKit을 쓰지 않아 창 없이 시험한다(`crates/bt-app/tests/winit_ime.rs`가 이 파일을 그대로 끌어다 씁니다).
//! 조합 글자(marked text)는 `view.rs`가 쥐고, 있고 없음만 인자로 넘긴다.

#[derive(Debug, Eq, PartialEq, Clone, Copy, Default)]
pub(crate) enum ImeState {
    #[default]
    /// The IME events are disabled, so only `ReceivedCharacter` is being sent to the user.
    Disabled,

    /// The ground state of enabled IME input. It means that both Preedit and regular keyboard
    /// input could be start from it.
    Ground,

    /// The IME is in preedit.
    Preedit,

    /// The text was just committed, so the next input from the keyboard must be ignored.
    Committed,
}

/// `keyDown:` 하나 동안만 사는 값.
#[derive(Debug, Clone, Copy)]
struct KeyStroke {
    /// `interpretKeyEvents`를 부르기 전의 상태.
    old_state: ImeState,
    /// 이 키를 누를 때 IME가 켜진 채 조합 글자가 있었다.
    composing_at_start: bool,
    /// 이 키 안에서 이미 확정이 있었다.
    committed: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ImeMachine {
    state: ImeState,
    key: Option<KeyStroke>,
    /// 이 키를 앱에도 `KeyboardInput`으로 보내야 하는가(`doCommandBySelector:`가 왔음).
    forward_key_to_app: bool,
}

/// `keyDown:`을 마치며 `view.rs`가 할 일.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct KeyOutcome {
    /// 확정했으므로 남은 조합 글자를 비운다.
    pub(crate) clear_marked_text: bool,
    /// 이 키를 `KeyboardInput`으로 보낸다.
    pub(crate) send_key: bool,
}

impl ImeMachine {
    pub(crate) fn state(&self) -> ImeState {
        self.state
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.state != ImeState::Disabled
    }

    /// `interpretKeyEvents`를 부르기 직전.
    pub(crate) fn begin_key(&mut self, has_marked_text: bool) {
        self.key = Some(KeyStroke {
            old_state: self.state,
            composing_at_start: has_marked_text && self.is_enabled(),
            committed: false,
        });
        self.forward_key_to_app = false;
    }

    /// `insertText:`. 참이면 `Ime::Commit`을 보낸다.
    pub(crate) fn insert_text(&mut self, has_marked_text: bool, text: &str) -> bool {
        let is_control = text.chars().next().is_some_and(|c| c.is_control());

        // Commit only if we have marked text.
        //
        // 조합 중에 시작한 키나 이미 확정이 있었던 키의 insertText도 Commit으로 넘긴다. 한글 IME는 "안" 조합 중에
        // 스페이스를 치면 insertText("안")과 insertText(" ")를 차례로 부를 수 있는데(한 번에 확정하는 순서도 있다),
        // 원래 코드는 두 번째를 버리고 KeyboardInput도 보내지 않아 스페이스가 사라진다. 두 호출 사이에 setMarkedText("")·unmarkText가 오면
        // 상태가 Ground로 돌아가므로(#1225) 상태만 보지 않고 이 키에서 있었던 일을 본다.
        let just_committed = self.state == ImeState::Committed;
        // 빈 글은 새 조건으로 확정하지 않는다(조합 글자를 지운 것이지 친 글자가 없다).
        let same_key = !text.is_empty() && self.key.is_some_and(|key| key.composing_at_start || key.committed);
        if (has_marked_text || just_committed || same_key) && self.is_enabled() && !is_control {
            self.state = ImeState::Committed;
            if let Some(key) = &mut self.key {
                key.committed = true;
            }
            true
        } else {
            false
        }
    }

    /// `setMarkedText:`. 참이면 먼저 `Ime::Enabled`를 보낸다.
    pub(crate) fn set_marked_text(&mut self, has_marked_text: bool) -> bool {
        // Notify IME is active if application still doesn't know it.
        let newly_enabled = self.state == ImeState::Disabled;

        self.state = if has_marked_text {
            ImeState::Preedit
        } else {
            // In case the preedit was cleared, set IME into the Ground state.
            ImeState::Ground
        };

        newly_enabled
    }

    /// `unmarkText`. 거짓이면 IME가 꺼진 채로 불린 것이다.
    pub(crate) fn unmark_text(&mut self) -> bool {
        if self.is_enabled() {
            // Leave the Preedit state.
            self.state = ImeState::Ground;
            true
        } else {
            false
        }
    }

    /// `doCommandBySelector:`. 터미널에서는 한글 조합 중 Enter가 "확정 + 줄 넘김"이어야 하므로, 확정 뒤에
    /// 왔더라도 키를 앱에 넘긴다. 일본어 IME처럼 Enter로 변환만 확정하는 IME는 이 명령을 부르지 않는다.
    pub(crate) fn do_command(&mut self, has_marked_text: bool) {
        self.forward_key_to_app = true;

        if has_marked_text && self.state == ImeState::Preedit {
            // Leave preedit so that we also report the key-up for this key.
            self.state = ImeState::Ground;
        }
    }

    /// `keyDown:`을 마친다.
    pub(crate) fn end_key(&mut self) -> KeyOutcome {
        let key = self.key.take();
        let old_state = key.map_or(self.state, |key| key.old_state);
        // 이 키에서 확정이 있었으면 끝 상태가 시작 상태와 같아도 입력기가 쓴 키다. 조합 없이 시작해
        // setMarkedText(" ") → insertText(" ") → unmarkText로 끝나면 둘 다 Ground라, 상태만 견주면 같은 글자가
        // Commit과 KeyboardInput으로 두 번 간다.
        let committed = key.is_some_and(|key| key.committed);

        let mut clear_marked_text = false;
        let had_ime_input = match self.state {
            ImeState::Committed => {
                // Allow normal input after the commit.
                self.state = ImeState::Ground;
                // Remove any marked text, so normal input can continue.
                clear_marked_text = true;
                true
            }
            ImeState::Preedit => true,
            // `key_down` could result in preedit clear, so compare old and current state.
            _ => committed || old_state != self.state,
        };

        KeyOutcome {
            clear_marked_text,
            send_key: !had_ime_input || self.forward_key_to_app,
        }
    }

    /// 앱이 입력기의 조합을 버렸다(#502).
    pub(crate) fn discard(&mut self) {
        if self.state == ImeState::Preedit {
            self.state = ImeState::Ground;
        }
    }

    /// 입력 소스가 바뀌었거나 IME를 끈다. 참이면 `Ime::Disabled`를 보낸다.
    pub(crate) fn disable(&mut self) -> bool {
        let was_enabled = self.is_enabled();
        self.state = ImeState::Disabled;
        was_enabled
    }
}
