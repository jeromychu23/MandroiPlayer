//! Native macOS Zhuyin (Traditional Chinese) IME state machine and UTF-8 Base64 codec.
//!
//! Security & privacy invariants:
//! - Composition (`preedit`) stays 100% local on macOS; unfinished composition is NEVER sent.
//! - NO `adb shell input text` (ASCII-only), NO gRPC `sendKey` (drops non-ASCII).
//! - NO clipboard (`pbcopy`/`pbpaste`/`NSPasteboard`), NO global keyboard hook (`CGEventTap`).
//! - ZERO user-text logging: errors, diagnostics, and status messages NEVER echo user input text.
//! - Only committed UTF-8 strings (encoded as RFC 4648 Base64) or explicit Backspace deletes
//!   are emitted to a 4D-verified managed Android `InputMethodService` (`InputConnection.commitText`).

pub const MANDROI_IME_PACKAGE: &str = "io.github.mandroiplayer.ime";
pub const MANDROI_IME_COMPONENT: &str = "io.github.mandroiplayer.ime/.MandroiImeService";
pub const MANDROI_IME_ACTION_COMMIT_B64: &str = "io.github.mandroiplayer.ime.ACTION_COMMIT_B64";
pub const MANDROI_IME_ACTION_DELETE_BACKWARD: &str =
    "io.github.mandroiplayer.ime.ACTION_DELETE_BACKWARD";

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostImeEvent {
    /// macOS IME updated composition (preedit) string, e.g. Zhuyin phonetic syllables.
    Preedit(String),
    /// User pressed Backspace while editing preedit (removes last char from local preedit).
    PreeditBackspace,
    /// User pressed Escape to cancel the active composition without committing anything.
    CancelPreedit,
    /// macOS IME committed final UTF-8 text (e.g. after selecting Zhuyin candidate).
    Commit(String),
    /// User pressed Backspace on the focused field (edits preedit if active, else deletes in guest).
    Backspace,
    /// User moved focus to another editable field (`field_id`) in the guest or bridge.
    SwitchField(String),
    /// Host window lost focus (blur): safely discards unfinished preedit with zero sends.
    WindowBlur,
    /// Host window regained focus.
    WindowFocus,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuestImeAction {
    /// Commit finalized UTF-8 text via Android `InputConnection.commitText(text, 1)`.
    CommitUtf8(String),
    /// Delete `count` characters before cursor via Android `InputConnection.deleteSurroundingText(count, 0)`.
    DeleteBackward(u32),
}

/// Deterministic macOS-to-Android IME session state machine.
/// Keeps all unfinished composition strictly on macOS and prevents stale preedit leaks
/// across Escape, field switches, or window blur/focus transitions.
#[derive(Clone, Debug)]
pub struct ImeSessionStateMachine {
    preedit: String,
    window_focused: bool,
    active_field: Option<String>,
}

impl Default for ImeSessionStateMachine {
    fn default() -> Self {
        Self {
            preedit: String::new(),
            window_focused: true,
            active_field: None,
        }
    }
}

impl ImeSessionStateMachine {
    #[allow(dead_code)]
    pub fn new(initial_field: Option<String>) -> Self {
        Self {
            preedit: String::new(),
            window_focused: true,
            active_field: initial_field,
        }
    }

    pub fn active_preedit(&self) -> &str {
        &self.preedit
    }

    pub fn is_window_focused(&self) -> bool {
        self.window_focused
    }

    #[cfg(test)]
    pub fn active_field(&self) -> Option<&str> {
        self.active_field.as_deref()
    }

    /// Processes a single host IME / focus event and returns `Some(GuestImeAction)` ONLY when
    /// finalized text or an explicit delete should be delivered to the focused guest field.
    pub fn handle_event(&mut self, event: HostImeEvent) -> Option<GuestImeAction> {
        match event {
            HostImeEvent::Preedit(text) => {
                if !self.window_focused {
                    self.preedit.clear();
                    return None;
                }
                self.preedit = text;
                None
            }
            HostImeEvent::PreeditBackspace => {
                if self.window_focused {
                    self.preedit.pop();
                } else {
                    self.preedit.clear();
                }
                None
            }
            HostImeEvent::CancelPreedit => {
                self.preedit.clear();
                None
            }
            HostImeEvent::Commit(text) => {
                self.preedit.clear();
                if !self.window_focused || text.is_empty() {
                    return None;
                }
                Some(GuestImeAction::CommitUtf8(text))
            }
            HostImeEvent::Backspace => {
                if !self.window_focused {
                    self.preedit.clear();
                    return None;
                }
                if !self.preedit.is_empty() {
                    self.preedit.pop();
                    None
                } else {
                    Some(GuestImeAction::DeleteBackward(1))
                }
            }
            HostImeEvent::SwitchField(field_id) => {
                // CRITICAL: Discard any unfinished preedit on field switch — NEVER flush to old or new field!
                self.preedit.clear();
                self.active_field = Some(field_id);
                None
            }
            HostImeEvent::WindowBlur => {
                // CRITICAL: Discard any unfinished preedit on window blur — NEVER leak residual composition!
                self.preedit.clear();
                self.window_focused = false;
                None
            }
            HostImeEvent::WindowFocus => {
                self.preedit.clear();
                self.window_focused = true;
                None
            }
        }
    }
}

/// Pure-Rust RFC 4648 Base64 encoder (zero extra crates) for shell-safe UTF-8 transport.
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i < input.len() {
        let b0 = input[i];
        let b1 = if i + 1 < input.len() { input[i + 1] } else { 0 };
        let b2 = if i + 2 < input.len() { input[i + 2] } else { 0 };
        let triple = ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32);
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if i + 1 < input.len() {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if i + 2 < input.len() {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        i += 3;
    }
    out
}

/// Formats a safe, zero-plaintext status message describing a delivered IME action.
pub fn safe_status_summary(action: &GuestImeAction) -> String {
    match action {
        GuestImeAction::CommitUtf8(s) => format!(
            "已透過受管 Android InputConnection.commitText 送出 {} 個字元（未記錄輸入內容、未動用剪貼簿）。",
            s.chars().count()
        ),
        GuestImeAction::DeleteBackward(n) => {
            format!("已透過受管 Android InputConnection 退格刪除 {n} 個字元。")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// In-memory dual-field Android `InputConnection` test double verifying exact committed text.
    struct DualFieldInputConnection {
        fields: HashMap<String, String>,
        focused_field: String,
        deliveries: Vec<(String, GuestImeAction)>,
    }

    impl DualFieldInputConnection {
        fn new(initial: &str) -> Self {
            let mut fields = HashMap::new();
            fields.insert("field_a".into(), String::new());
            fields.insert("field_b".into(), String::new());
            Self {
                fields,
                focused_field: initial.into(),
                deliveries: Vec::new(),
            }
        }

        fn focus(&mut self, field: &str) {
            self.focused_field = field.into();
        }

        fn apply(&mut self, action: GuestImeAction) {
            let buf = self
                .fields
                .entry(self.focused_field.clone())
                .or_default();
            match &action {
                GuestImeAction::CommitUtf8(text) => buf.push_str(text),
                GuestImeAction::DeleteBackward(n) => {
                    for _ in 0..*n {
                        buf.pop();
                    }
                }
            }
            self.deliveries.push((self.focused_field.clone(), action));
        }

        fn text(&self, field: &str) -> &str {
            self.fields.get(field).map(String::as_str).unwrap_or("")
        }
    }

    /// Exact mandatory Dual-Field Focus Test Case:
    /// 1) Field A: Zhuyin preedit -> preedit backspace -> commit "試"
    ///    -> next Zhuyin preedit -> Esc cancel (0 sends)
    ///    -> commit "Ab，9" -> Backspace => Field A MUST equal "試Ab，"
    /// 2) Mid-preedit focus switch to Field B -> window blur => 0 residual sends to A or B
    /// 3) Refocus Field B -> Zhuyin preedit -> commit "好" => Field B MUST equal "好" (exactly once)
    #[test]
    fn dual_field_focus_zhuyin_composition_cancel_blur_and_commit_exact_sequence() {
        let mut sm = ImeSessionStateMachine::new(Some("field_a".into()));
        let mut guest = DualFieldInputConnection::new("field_a");

        // Step 1a: Field A Zhuyin composition -> backspace correction inside preedit -> commit "試"
        assert_eq!(sm.handle_event(HostImeEvent::Preedit("ㄕˋㄨ".into())), None);
        assert_eq!(sm.active_preedit(), "ㄕˋㄨ");
        assert_eq!(sm.handle_event(HostImeEvent::PreeditBackspace), None);
        assert_eq!(sm.active_preedit(), "ㄕˋ");
        assert!(guest.deliveries.is_empty(), "preedit must never send to guest");

        let a1 = sm
            .handle_event(HostImeEvent::Commit("試".into()))
            .expect("commit must emit once");
        guest.apply(a1);
        assert_eq!(sm.active_preedit(), "");
        assert_eq!(guest.text("field_a"), "試");

        // Step 1b: Next Zhuyin composition -> Esc cancel (must send NOTHING)
        assert_eq!(sm.handle_event(HostImeEvent::Preedit("ㄘㄜˋ".into())), None);
        assert_eq!(sm.handle_event(HostImeEvent::CancelPreedit), None);
        assert_eq!(sm.active_preedit(), "");
        assert_eq!(guest.deliveries.len(), 1);
        assert_eq!(guest.text("field_a"), "試");

        // Step 1c: Commit "Ab，9" then Backspace -> Field A MUST equal "試Ab，"
        let a2 = sm
            .handle_event(HostImeEvent::Commit("Ab，9".into()))
            .expect("commit Ab，9");
        guest.apply(a2);
        let a3 = sm
            .handle_event(HostImeEvent::Backspace)
            .expect("backspace on empty preedit deletes guest char");
        guest.apply(a3);
        assert_eq!(guest.text("field_a"), "試Ab，");

        // Step 2: Active preedit -> switch to Field B -> window blur -> ZERO residual sends!
        assert_eq!(sm.handle_event(HostImeEvent::Preedit("ㄏㄠ".into())), None);
        let deliveries_before_switch = guest.deliveries.len();
        guest.focus("field_b");
        assert_eq!(
            sm.handle_event(HostImeEvent::SwitchField("field_b".into())),
            None
        );
        assert_eq!(sm.active_preedit(), "");
        assert_eq!(sm.active_field(), Some("field_b"));

        // Even if another preedit started before blur, blur MUST discard it cleanly!
        assert_eq!(sm.handle_event(HostImeEvent::Preedit("ㄗ".into())), None);
        assert_eq!(sm.handle_event(HostImeEvent::WindowBlur), None);
        assert!(!sm.is_window_focused());
        assert_eq!(sm.active_preedit(), "");
        // Stray commits while blurred MUST be dropped!
        assert_eq!(sm.handle_event(HostImeEvent::Commit("殘留".into())), None);
        assert_eq!(guest.deliveries.len(), deliveries_before_switch);
        assert_eq!(guest.text("field_a"), "試Ab，");
        assert_eq!(guest.text("field_b"), "");

        // Step 3: Window refocus on Field B -> Zhuyin preedit -> commit "好" -> Field B == "好" ONCE!
        assert_eq!(sm.handle_event(HostImeEvent::WindowFocus), None);
        assert!(sm.is_window_focused());
        assert_eq!(sm.handle_event(HostImeEvent::Preedit("ㄏㄠˇ".into())), None);
        let b1 = sm
            .handle_event(HostImeEvent::Commit("好".into()))
            .expect("commit 好 on focused Field B");
        guest.apply(b1);

        assert_eq!(guest.text("field_a"), "試Ab，");
        assert_eq!(guest.text("field_b"), "好");
        let b_commits: Vec<_> = guest
            .deliveries
            .iter()
            .filter(|(f, _)| f == "field_b")
            .collect();
        assert_eq!(b_commits.len(), 1, "Field B must receive exactly one commit");
    }

    #[test]
    fn base64_encodes_traditional_chinese_sample_and_summary_never_logs_plaintext() {
        let sample = "繁體中文測試123！@#";
        let b64 = base64_encode(sample.as_bytes());
        assert_eq!(b64, "57mB6auU5Lit5paH5ris6KmmMTIz77yBQCM=");

        let summary = safe_status_summary(&GuestImeAction::CommitUtf8(sample.into()));
        assert!(!summary.contains(sample), "status must NEVER log user plaintext");
        assert!(!summary.contains(&b64), "status must NEVER log base64 payload");
        assert!(summary.contains("12 個字元"), "{summary}");
    }
}
