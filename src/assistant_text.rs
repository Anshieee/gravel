//! Which message text keeps the line breaks its author typed.
//!
//! T3 renders a message through ChatMarkdown with `lineBreaks` off unless a
//! caller asks for it, so a single newline in markdown is a soft break and
//! reads as a space. Two surfaces ask for it:
//!
//! * a user message (`TimelineUserMessageRow.tsx:1449` passes `lineBreaks`),
//!   so the lines someone typed in the composer stay lines in the bubble;
//! * an assistant message whose text is an insight:
//!   `lineBreaks={shouldPreserveAssistantLineBreaks(messageText)}`
//!   (`TimelineAssistantRows.tsx:85`), which
//!   `packages/shared/src/assistantInsights.ts` decides by looking for a
//!   `★ Insight` line.
//!
//! The second rule is ported here with its own tests. Everything else keeps
//! markdown's own rule, where a paragraph's soft breaks collapse to spaces,
//! because that is what upstream shows.

/// The insight marker both of upstream's two alternatives look for.
const INSIGHT: &str = "\u{2605} Insight"; // ★ Insight
/// The box-drawing dash an insight heading is ruled with.
const DASH: char = '\u{2500}'; // ─

/// Upstream `shouldPreserveAssistantLineBreaks`.
///
/// Its regex has two alternatives, and both anchor to a line:
/// `^★ Insight(?:\s|─)` with the `m` flag, and a whole line reading
/// `` `★ Insight ───` `` with one or more spaces or tabs before the dashes and
/// only spaces or tabs after the closing backtick. A byte-order mark is
/// stripped first, so a message that starts with one still matches.
pub fn preserves_line_breaks(text: &str) -> bool {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut start = 0;
    while start <= text.len() {
        let rest = &text[start..];
        // `^★ Insight(?:\s|─)`: the marker opens the line and is followed by
        // whitespace or a dash. `\s` matches the line's own newline, so a
        // line that is only `★ Insight` counts, exactly as upstream's regex
        // does with the `m` flag.
        if let Some(after) = rest.strip_prefix(INSIGHT) {
            if matches!(after.chars().next(), Some(c) if c.is_whitespace() || c == DASH) {
                return true;
            }
        }
        let end = rest.find('\n').map(|i| start + i).unwrap_or(text.len());
        if marker_line(&text[start..end]) {
            return true;
        }
        if end >= text.len() {
            break;
        }
        start = end + 1;
    }
    false
}

/// `` `★ Insight ───` `` on a line of its own.
fn marker_line(line: &str) -> bool {
    let line = line.strip_suffix('\r').unwrap_or(line);
    let Some(rest) = line.strip_prefix('`') else {
        return false;
    };
    let Some(rest) = rest.strip_prefix(INSIGHT) else {
        return false;
    };
    // `[ \t]+`: at least one space or tab before the dashes.
    let spaces = rest.chars().take_while(|c| *c == ' ' || *c == '\t').count();
    if spaces == 0 {
        return false;
    }
    let rest = &rest[spaces..];
    // `─{3,}`: three or more dashes.
    let dashes = rest.chars().take_while(|c| *c == DASH).count();
    if dashes < 3 {
        return false;
    }
    let rest = &rest[dashes * DASH.len_utf8()..];
    let Some(rest) = rest.strip_prefix('`') else {
        return false;
    };
    // `[ \t]*(?![^\r\n])`: nothing but spaces or tabs may follow.
    rest.chars().all(|c| c == ' ' || c == '\t')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_heading_line_keeps_its_breaks() {
        assert!(preserves_line_breaks("★ Insight\n\nthe body"));
        assert!(preserves_line_breaks("★ Insight ───\nthe body"));
        assert!(preserves_line_breaks("first\n★ Insight something\nmore"));
        // Upstream strips a leading byte-order mark before matching.
        assert!(preserves_line_breaks("\u{feff}★ Insight\nbody"));
        // A carriage return before the newline is still a line boundary.
        assert!(preserves_line_breaks("a\r\n★ Insight\r\nbody"));
    }

    #[test]
    fn a_marker_line_on_its_own_keeps_its_breaks() {
        assert!(preserves_line_breaks("`★ Insight ───`"));
        assert!(preserves_line_breaks("`★ Insight ─────`\nbody"));
        // A tab may follow the closing backtick, as long as the line ends
        // there: upstream's `[ \t]*(?![^\r\n])` allows the tab and then
        // refuses any character but a line break.
        assert!(preserves_line_breaks("body\n`★ Insight ───`\t\nnext"));
        assert!(!preserves_line_breaks("body\n`★ Insight ───`\tbody"));
    }

    #[test]
    fn ordinary_text_does_not() {
        assert!(!preserves_line_breaks("one line\ntwo lines"));
        assert!(!preserves_line_breaks(""));
        assert!(!preserves_line_breaks("turn 1 working on: hello\nturn 1 interrupted\n"));
        // A colon is not whitespace, so upstream does not match it either.
        assert!(!preserves_line_breaks("★ Insight: something"));
        // The marker has to open the line.
        assert!(!preserves_line_breaks("see ★ Insight here"));
        assert!(!preserves_line_breaks("★ Insightful writing"));
        // A marker line needs the backtick, the spaces and three dashes.
        assert!(!preserves_line_breaks("`★ Insight`"));
        assert!(!preserves_line_breaks("`★ Insight ──`"));
        assert!(!preserves_line_breaks("`★ Insight ───` and more"));
        assert!(!preserves_line_breaks(" `★ Insight ───`"));
    }
}
