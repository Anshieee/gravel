//! T3's composer submission rules: when Enter sends, and what the other
//! modifier chord does for one message.
//!
//! Upstream decides this in two files, and this module ports both with their
//! test tables:
//!
//! * `composerRequiresModifier` (`apps/web/src/composer-logic.ts`): whether
//!   sending needs Mod held for *this* prompt. `mod-enter` always does;
//!   `mod-enter-multiline` only once the prompt holds a line break.
//! * `composerSubmissionIntentForKey` (`composer-logic.ts`) and
//!   `resolveComposerDispatchMode`
//!   (`packages/client-runtime/src/state/composerDispatch.ts`): the intent a
//!   chord produces, and how that intent becomes steer or queue.
//!
//! The flip chord follows the shortcut instead of being fixed, because
//! upstream re-resolves its `Mod+Enter` bindings to `Mod+Shift+Enter` when
//! sending itself needs the modifier (`resolveShortcutForComposerModifier` in
//! `packages/shared/src/keybindings.ts`). With `enter` the flip is Mod+Enter;
//! with either modifier shortcut it is Mod+Shift+Enter. That is why T3's
//! Settings copy reads "Press Ctrl + Enter to do the opposite for one message"
//! in one case and "Ctrl + Shift + Enter" in the other.

pub const SEND_SHORTCUT_ENTER: &str = "enter";
pub const SEND_SHORTCUT_MOD_ENTER: &str = "mod-enter";
pub const SEND_SHORTCUT_MOD_ENTER_MULTILINE: &str = "mod-enter-multiline";

pub const FOLLOW_UP_QUEUE: &str = "queue";
pub const FOLLOW_UP_STEER: &str = "steer";

/// What the composer does with the message it holds when Enter is pressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComposerIntent {
    /// Send it now, with the follow-up behavior the setting names.
    Foreground,
    /// Send it with the opposite follow-up behavior, for this message only.
    Alternate,
    /// Send it, then move to the next thread: upstream
    /// `composer.sendAndNextThread`. This build has no next-thread surface, so
    /// the caller sends and leaves the advance out; named in FUNCTIONAL-UNITS.
    Next,
    /// Send the first queued prompt now: upstream `thread.steerQueuedMessage`,
    /// whose default binding is `ctrl+shift+enter` and whose label in the
    /// keybindings page is "Queue: Send First Queued Message".
    SteerQueued,
}

/// The Enter key's own state, which is all the decision reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EnterChord {
    /// Ctrl, or Cmd on a Mac. Upstream's `Mod`.
    pub modifier: bool,
    pub shift: bool,
    pub alt: bool,
}

impl EnterChord {
    pub fn plain() -> Self {
        Self {
            modifier: false,
            shift: false,
            alt: false,
        }
    }

    pub fn modifier() -> Self {
        Self {
            modifier: true,
            ..Self::plain()
        }
    }

    pub fn shift() -> Self {
        Self {
            shift: true,
            ..Self::plain()
        }
    }

    pub fn modifier_shift() -> Self {
        Self {
            modifier: true,
            shift: true,
            alt: false,
        }
    }
}

/// Upstream `composerRequiresModifier`: does sending need Mod held for this
/// prompt, which is also what decides whether the flip chord carries Shift.
pub fn requires_modifier(send_shortcut: &str, prompt: &str) -> bool {
    match send_shortcut {
        SEND_SHORTCUT_MOD_ENTER => true,
        SEND_SHORTCUT_MOD_ENTER_MULTILINE => prompt.contains('\n') || prompt.contains('\r'),
        _ => false,
    }
}

/// Upstream `composerSubmissionIntentForKey`, narrowed to the chords this build
/// has: the send chord, the flip chord, and Shift+Enter as a newline.
///
/// `None` means the composer keeps the keystroke, which for a multi-line editor
/// is the newline Enter already inserted.
pub fn intent(
    send_shortcut: &str,
    prompt: &str,
    chord: EnterChord,
    running: bool,
    queued: bool,
) -> Option<ComposerIntent> {
    if chord.alt {
        // Alt+Enter belongs to upstream's background and new-thread bindings.
        // This build has neither, and it must not send: a send on the wrong
        // chord is worse than a chord that does nothing.
        return None;
    }
    let requires_modifier = requires_modifier(send_shortcut, prompt);
    if chord.shift {
        // Once sending needs the modifier, the flip moves onto Shift. Without
        // that, Mod+Shift+Enter is T3's steer-the-queued-message chord.
        if chord.modifier && requires_modifier && running {
            return Some(ComposerIntent::Alternate);
        }
        if chord.modifier && !requires_modifier && queued {
            return Some(ComposerIntent::SteerQueued);
        }
        return None;
    }
    if requires_modifier {
        // Mod+Enter sends; plain Enter breaks the line.
        return chord.modifier.then_some(ComposerIntent::Foreground);
    }
    if !chord.modifier {
        return Some(ComposerIntent::Foreground);
    }
    // The flip. Upstream sends and advances to the next thread when nothing is
    // running; with a live turn it is the opposite follow-up for one message.
    if running {
        Some(ComposerIntent::Alternate)
    } else {
        Some(ComposerIntent::Next)
    }
}

/// Upstream `resolveComposerDispatchMode`, reduced to the one bit the send path
/// needs: does this message steer the live run, or queue behind it?
///
/// `can_steer` is upstream's escape hatch for a turn that cannot take a steer
/// (an explicit compaction). No turn in this build is like that, so callers
/// pass `true`.
pub fn dispatch_steers(
    running: bool,
    alternate: bool,
    default_is_steer: bool,
    can_steer: bool,
) -> bool {
    if !running || !can_steer {
        return false;
    }
    if alternate {
        return !default_is_steer;
    }
    default_is_steer
}

/// The chord T3's Settings copy and the send button's tooltip name for the
/// flip.
pub fn flip_chord(send_shortcut: &str, prompt: &str) -> &'static str {
    if requires_modifier(send_shortcut, prompt) {
        "Ctrl+Shift+Enter"
    } else {
        "Ctrl+Enter"
    }
}

/// T3's Follow-ups description for the Chat settings page, which names the flip
/// chord the current send shortcut leaves over.
pub fn follow_up_description(send_shortcut: &str) -> &'static str {
    match send_shortcut {
        SEND_SHORTCUT_MOD_ENTER_MULTILINE => {
            "Queue follow-ups while the agent runs or steer the current run. Press Ctrl + Enter for single-line prompts or Ctrl + Shift + Enter for multiline prompts to do the opposite for one message."
        }
        SEND_SHORTCUT_MOD_ENTER => {
            "Queue follow-ups while the agent runs or steer the current run. Press Ctrl + Shift + Enter to do the opposite for one message."
        }
        _ => {
            "Queue follow-ups while the agent runs or steer the current run. Press Ctrl + Enter to do the opposite for one message."
        }
    }
}

/// The send button's tooltip while a turn is live: what a plain click does, and
/// the two ways to do the opposite, in T3's words.
pub fn send_tooltip(running: bool, default_is_steer: bool, send_shortcut: &str, prompt: &str) -> String {
    if !running {
        return "Send prompt".to_string();
    }
    let flip = flip_chord(send_shortcut, prompt);
    if default_is_steer {
        format!("Click to steer, Ctrl-click or {flip} to queue")
    } else {
        format!("Click to queue, Ctrl-click or {flip} to steer")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Upstream's own table in `composer-logic.test.ts`: the send shortcut, the
    /// prompt, the modifier, and the intent it produces while nothing runs.
    #[test]
    fn matches_upstream_intent_table() {
        let cases = [
            (SEND_SHORTCUT_ENTER, "one line", EnterChord::plain(), ComposerIntent::Foreground),
            (SEND_SHORTCUT_ENTER, "one line", EnterChord::modifier(), ComposerIntent::Next),
            (
                SEND_SHORTCUT_MOD_ENTER_MULTILINE,
                "one line",
                EnterChord::plain(),
                ComposerIntent::Foreground,
            ),
            (
                SEND_SHORTCUT_MOD_ENTER,
                "one line",
                EnterChord::modifier(),
                ComposerIntent::Foreground,
            ),
        ];
        for (shortcut, prompt, chord, expected) in cases {
            assert_eq!(
                intent(shortcut, prompt, chord, false, false),
                Some(expected),
                "shortcut {shortcut} prompt {prompt:?} chord {chord:?}"
            );
        }
        // `mod-enter-multiline` holds the plain Enter back once the prompt wraps,
        // which is the whole difference between it and `mod-enter`.
        assert_eq!(
            intent(SEND_SHORTCUT_MOD_ENTER_MULTILINE, "two\nlines", EnterChord::plain(), false, false),
            None
        );
        assert_eq!(
            intent(SEND_SHORTCUT_MOD_ENTER, "one line", EnterChord::plain(), false, false),
            None
        );
    }

    #[test]
    fn shift_enter_never_sends_while_enter_sends() {
        for prompt in ["one line", "two\nlines"] {
            assert_eq!(
                intent(SEND_SHORTCUT_ENTER, prompt, EnterChord::shift(), true, false),
                None,
                "Shift+Enter must only break the line"
            );
            assert_eq!(
                intent(SEND_SHORTCUT_ENTER, prompt, EnterChord::modifier_shift(), true, false),
                None,
                "Mod+Shift+Enter is the queued-message chord, not a send"
            );
        }
    }

    /// The flip with the default shortcut: Mod+Enter does the opposite for one
    /// message while a turn is live, and nothing at all when Enter already sends
    /// and no turn is running that could be steered.
    #[test]
    fn the_flip_is_mod_enter_while_enter_sends() {
        assert_eq!(
            intent(SEND_SHORTCUT_ENTER, "one line", EnterChord::modifier(), true, false),
            Some(ComposerIntent::Alternate)
        );
        assert_eq!(
            intent(SEND_SHORTCUT_ENTER, "one line", EnterChord::modifier(), false, false),
            Some(ComposerIntent::Next)
        );
        // A live turn plus the flip is still a send, never a newline.
        assert_eq!(
            intent(SEND_SHORTCUT_ENTER, "two\nlines", EnterChord::modifier(), true, false),
            Some(ComposerIntent::Alternate)
        );
    }

    /// Once sending needs the modifier, the flip moves to Mod+Shift+Enter, and
    /// Mod+Enter is the plain send.
    #[test]
    fn the_flip_moves_to_mod_shift_enter_when_sending_needs_the_modifier() {
        for shortcut in [SEND_SHORTCUT_MOD_ENTER, SEND_SHORTCUT_MOD_ENTER_MULTILINE] {
            let prompt = if shortcut == SEND_SHORTCUT_MOD_ENTER {
                "one line"
            } else {
                "two\nlines"
            };
            assert_eq!(
                intent(shortcut, prompt, EnterChord::modifier(), true, false),
                Some(ComposerIntent::Foreground),
                "Mod+Enter still sends under {shortcut}"
            );
            assert_eq!(
                intent(shortcut, prompt, EnterChord::modifier_shift(), true, false),
                Some(ComposerIntent::Alternate),
                "Mod+Shift+Enter is the flip under {shortcut}"
            );
            assert_eq!(
                intent(shortcut, prompt, EnterChord::modifier_shift(), false, false),
                None,
                "with nothing running there is no opposite to do"
            );
        }
        // A single-line prompt under `mod-enter-multiline` still sends on Enter,
        // so its flip is Mod+Enter for that prompt, exactly as upstream resolves it.
        assert_eq!(
            intent(SEND_SHORTCUT_MOD_ENTER_MULTILINE, "one line", EnterChord::plain(), true, false),
            Some(ComposerIntent::Foreground)
        );
        assert_eq!(
            intent(SEND_SHORTCUT_MOD_ENTER_MULTILINE, "one line", EnterChord::modifier(), true, false),
            Some(ComposerIntent::Alternate)
        );
    }

    #[test]
    fn mod_shift_enter_sends_the_first_queued_prompt() {
        let chord = EnterChord::modifier_shift();
        // With plain Enter sending, Mod+Shift+Enter is upstream's
        // `thread.steerQueuedMessage`: the queued prompt goes now.
        assert_eq!(
            intent(SEND_SHORTCUT_ENTER, "", chord, true, true),
            Some(ComposerIntent::SteerQueued),
        );
        // An empty queue means the chord does nothing, which is what upstream's
        // own table resolves for that context.
        assert_eq!(intent(SEND_SHORTCUT_ENTER, "", chord, true, false), None);
        // Under a modifier send mode the same chord is the flip, not the queue.
        assert_eq!(
            intent(SEND_SHORTCUT_MOD_ENTER, "", chord, true, true),
            Some(ComposerIntent::Alternate),
        );
    }

    #[test]
    fn alt_enter_is_left_to_upstreams_background_bindings() {
        let alt = EnterChord {
            alt: true,
            ..EnterChord::plain()
        };
        for shortcut in [
            SEND_SHORTCUT_ENTER,
            SEND_SHORTCUT_MOD_ENTER,
            SEND_SHORTCUT_MOD_ENTER_MULTILINE,
        ] {
            assert_eq!(intent(shortcut, "one line", alt, true, false), None);
        }
    }

    /// Upstream `resolveComposerDispatchMode`'s table.
    #[test]
    fn the_flip_swaps_steer_and_queue() {
        // Nothing running: a send is a send, whichever chord it came from.
        assert!(!dispatch_steers(false, false, true, true));
        assert!(!dispatch_steers(false, true, true, true));
        // Default steer, plain chord: steers.
        assert!(dispatch_steers(true, false, true, true));
        // Default steer, flip: queues.
        assert!(!dispatch_steers(true, true, true, true));
        // Default queue, plain chord: queues.
        assert!(!dispatch_steers(true, false, false, true));
        // Default queue, flip: steers.
        assert!(dispatch_steers(true, true, false, true));
        // A turn that cannot be steered queues whichever chord is used.
        assert!(!dispatch_steers(true, false, true, false));
        assert!(!dispatch_steers(true, true, false, false));
    }

    #[test]
    fn the_copy_names_the_chord_the_shortcut_leaves_over() {
        assert!(follow_up_description(SEND_SHORTCUT_ENTER).ends_with("Press Ctrl + Enter to do the opposite for one message."));
        assert!(follow_up_description(SEND_SHORTCUT_MOD_ENTER)
            .ends_with("Press Ctrl + Shift + Enter to do the opposite for one message."));
        assert!(follow_up_description(SEND_SHORTCUT_MOD_ENTER_MULTILINE)
            .contains("Ctrl + Enter for single-line prompts or Ctrl + Shift + Enter for multiline prompts"));
        assert_eq!(flip_chord(SEND_SHORTCUT_ENTER, "a\nb"), "Ctrl+Enter");
        assert_eq!(flip_chord(SEND_SHORTCUT_MOD_ENTER, "a"), "Ctrl+Shift+Enter");
        assert_eq!(flip_chord(SEND_SHORTCUT_MOD_ENTER_MULTILINE, "a"), "Ctrl+Enter");
        assert_eq!(flip_chord(SEND_SHORTCUT_MOD_ENTER_MULTILINE, "a\nb"), "Ctrl+Shift+Enter");
        assert_eq!(
            send_tooltip(true, true, SEND_SHORTCUT_ENTER, "hi"),
            "Click to steer, Ctrl-click or Ctrl+Enter to queue"
        );
        assert_eq!(
            send_tooltip(true, false, SEND_SHORTCUT_ENTER, "hi"),
            "Click to queue, Ctrl-click or Ctrl+Enter to steer"
        );
        assert_eq!(send_tooltip(false, true, SEND_SHORTCUT_ENTER, "hi"), "Send prompt");
    }
}
