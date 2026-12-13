//! Shape Markdown runs for line selection; the caller paints the chosen lines.
//! Keeping measurement separate prevents egui's legacy `kern`-only boundary
//! test from changing a wrap point selected with the font's GPOS data.

use egui::text::LayoutJob;
use std::ops::Range;
use unicode_linebreak::{BreakOpportunity, linebreaks};

/// Chromium allows breaks after an ASCII hyphen preceding a digit in a
/// Latin identifier with `word-break:normal`. UAX #14's default protects
/// that pair as numeric punctuation. Keep pure numeric runs protected.
fn css_linebreaks(text: &str) -> Vec<(usize, BreakOpportunity)> {
    let mut breaks: Vec<_> = linebreaks(text).collect();
    let mut after_letter = false;
    for (i, c) in text.char_indices() {
        if c.is_whitespace() {
            after_letter = false;
        }
        if c.is_ascii_alphabetic() {
            after_letter = true;
        }
        if c == '-' && after_letter && text.as_bytes().get(i + 1).is_some_and(u8::is_ascii_digit) {
            if let Err(insert) = breaks.binary_search_by_key(&(i + 1), |(end, _)| *end) {
                breaks.insert(insert, (i + 1, BreakOpportunity::Allowed));
            }
        }
    }
    breaks
}

pub(crate) struct MeasuredJob<'a> {
    job: &'a LayoutJob,
    faces: Vec<Option<rustybuzz::Face<'static>>>,
}

impl<'a> MeasuredJob<'a> {
    pub(crate) fn new(
        job: &'a LayoutJob,
        font_bytes: impl Fn(&egui::FontId) -> &'static [u8],
    ) -> Self {
        let faces = job
            .sections
            .iter()
            .map(|s| rustybuzz::Face::from_slice(font_bytes(&s.format.font_id), 0))
            .collect();
        Self { job, faces }
    }

    fn measure(&self, range: Range<usize>) -> f32 {
        self.job
            .sections
            .iter()
            .zip(&self.faces)
            .map(|(s, face)| {
                let start = range.start.max(s.byte_range.start);
                let end = range.end.min(s.byte_range.end);
                if start >= end {
                    return 0.0;
                }
                let text = &self.job.text[start..end];
                let em = s.format.font_id.size;
                let mut buffer = rustybuzz::UnicodeBuffer::new();
                buffer.push_str(text);
                buffer.guess_segment_properties();
                let width = match face {
                    Some(face)
                        if text
                            .chars()
                            .all(|c| c.is_control() || face.glyph_index(c).is_some()) =>
                    {
                        rustybuzz::shape(face, &[], buffer)
                            .glyph_positions()
                            .iter()
                            .map(|g| g.x_advance as f32)
                            .sum::<f32>()
                            * em
                            / face.units_per_em() as f32
                    }
                    // Unsupported scripts still get a layout estimate. They are
                    // painted by egui's configured fallback; do not measure tofu.
                    _ => text.chars().count() as f32 * em,
                };
                width
                    + if start == s.byte_range.start {
                        s.leading_space
                    } else {
                        0.0
                    }
            })
            .sum()
    }

    pub(crate) fn intrinsic_widths(&self) -> (f32, f32) {
        let text = self.job.text.as_str();
        let natural = text
            .split('\n')
            .scan(0, |start, line| {
                let width = self.measure(*start..*start + line.trim_end().len());
                *start += line.len() + 1;
                Some(width)
            })
            .fold(0.0, f32::max);
        let floor = css_linebreaks(text)
            .into_iter()
            .scan(0, |start, (end, _)| {
                let width = self.measure(*start..*start + text[*start..end].trim_end().len());
                *start = end;
                Some(width)
            })
            .fold(0.0, f32::max);
        (natural, floor)
    }

    fn ranges(&self, width: f32) -> Vec<Range<usize>> {
        let text = self.job.text.as_str();
        let mut ranges = Vec::new();
        let mut starts_at = 0;
        let mut last_fit = starts_at;
        let emit = |s, e: usize| s..s + text[s..e].trim_end().len();
        for (end, opportunity) in css_linebreaks(text) {
            if self.measure(emit(starts_at, end)) > width + 0.032 {
                if last_fit > starts_at {
                    ranges.push(emit(starts_at, last_fit));
                    starts_at = last_fit;
                }
                let run = &text[starts_at..end];
                // CSS overflow-wrap:break-word only falls back to a boundary
                // inside a word when that word does not fit on an empty line.
                let mut segment_start = starts_at;
                let mut previous = starts_at;
                for (i, _) in run.char_indices().skip(1).chain([(run.len(), '\0')]) {
                    let next = starts_at + i;
                    if previous > segment_start
                        && self.measure(emit(segment_start, next)) > width + 0.032
                    {
                        ranges.push(emit(segment_start, previous));
                        segment_start = previous;
                    }
                    previous = next;
                }
                starts_at = segment_start;
            }
            last_fit = end;
            if opportunity == BreakOpportunity::Mandatory {
                ranges.push(emit(starts_at, end));
                starts_at = end;
            }
        }
        ranges
    }

    pub(crate) fn lines(&self, width: f32) -> LayoutJob {
        let mut out = LayoutJob::default();
        out.wrap.max_width = f32::INFINITY;
        let fallback = self
            .job
            .sections
            .first()
            .map(|s| s.format.clone())
            .unwrap_or_default();
        for (i, r) in self.ranges(width).into_iter().enumerate() {
            if i > 0 {
                out.append("\n", 0.0, fallback.clone());
            }
            for section in &self.job.sections {
                let start = r.start.max(section.byte_range.start);
                let end = r.end.min(section.byte_range.end);
                if start < end {
                    out.append(
                        &self.job.text[start..end],
                        if start == section.byte_range.start {
                            section.leading_space
                        } else {
                            0.0
                        },
                        section.format.clone(),
                    );
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn regular(text: &str) -> LayoutJob {
        LayoutJob::simple(
            text.to_owned(),
            egui::FontId::proportional(14.0),
            egui::Color32::BLACK,
            f32::INFINITY,
        )
    }
    fn face(_: &egui::FontId) -> &'static [u8] {
        include_bytes!("../assets/fonts/Inter-Regular.ttf")
    }
    #[test]
    fn uses_gpos_at_the_hyphen_boundary() {
        let j = regular("eu-west-1");
        let m = MeasuredJob::new(&j, face);
        assert!((m.intrinsic_widths().0 - 65.52246).abs() < 0.02);
        assert_eq!(m.lines(43.36).text, "eu-\nwest-1");
        assert!(m.intrinsic_widths().1 < 43.36);
        let j = regular("ap-south-1");
        let m = MeasuredJob::new(&j, face);
        assert_eq!(m.lines(43.36).text, "ap-\nsouth-\n1");
        assert!((m.intrinsic_widths().1 - 43.36035).abs() < 0.02);
    }
    #[test]
    fn does_not_break_a_word_until_it_cannot_fit() {
        let j = regular("ready to ship");
        assert_eq!(
            MeasuredJob::new(&j, face).lines(40.0).text,
            "ready\nto\nship"
        );
        let j = regular("MMMM");
        let m = MeasuredJob::new(&j, face);
        assert!(m.lines(18.0).text.contains('\n'));
        assert_eq!(m.lines(18.0).text.replace('\n', ""), "MMMM");
    }
}
