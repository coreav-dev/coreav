//! The errors a decoder reports in a stream it goes on decoding.

use std::sync::{Arc, Mutex};

/// The errors a decoder reported while it went on decoding a damaged
/// stream. Their text may repeat bytes of the stream, so this holds a few
/// lines of printable ASCII of a bounded length, and the number of the rest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DecodeErrors {
    lines: Vec<String>,
    more: u64,
}

/// [`DecodeErrors`] that a decoder adds to while its caller holds them.
pub type SharedDecodeErrors = Arc<Mutex<DecodeErrors>>;

/// `text` without the characters that are not printable ASCII. A decoder's
/// words may repeat bytes of an untrusted stream, and they reach a terminal.
pub fn printable(text: &str) -> String {
    text.chars().filter(|c| matches!(c, ' '..='~')).collect()
}

impl DecodeErrors {
    /// Lines kept; the errors after them are counted.
    pub const MAX_LINES: usize = 5;
    /// Bytes of one line kept.
    pub const MAX_LINE: usize = 240;

    /// Adds one error, without the characters of `line` that are not
    /// printable ASCII.
    pub fn add(&mut self, line: &str) {
        if self.lines.len() < Self::MAX_LINES {
            let mut line = printable(line);
            line.truncate(Self::MAX_LINE);
            self.lines.push(line);
        } else {
            self.add_more(1);
        }
    }

    /// Counts `count` errors without their lines.
    pub fn add_more(&mut self, count: u64) {
        self.more = self.more.saturating_add(count);
    }

    /// Adds the errors of `other` after these.
    pub fn append(&mut self, other: &Self) {
        for line in &other.lines {
            self.add(line);
        }
        self.add_more(other.more);
    }

    /// Adds the errors of `other` that are not among these, for two decodes
    /// that can report the same. FFmpeg's threads can write into each other's
    /// lines, so one of two equal decodes can lack a line. The number of the
    /// errors is that of the decode with more of them, or of the different
    /// lines known where that is higher.
    pub fn merge(&mut self, other: &Self) {
        let count = |errors: &Self| errors.more.saturating_add(errors.lines.len() as u64);
        let most = count(self).max(count(other));
        let mut different = self.lines.len() as u64;
        let mut same = self.lines.clone();
        for line in &other.lines {
            if let Some(at) = same.iter().position(|known| known == line) {
                same.swap_remove(at);
                continue;
            }
            different += 1;
            if self.lines.len() < Self::MAX_LINES {
                self.lines.push(line.clone());
            }
        }
        self.more = most.max(different).saturating_sub(self.lines.len() as u64);
    }

    /// The first errors, a line each.
    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    /// How many errors followed [`DecodeErrors::lines`].
    pub fn more(&self) -> u64 {
        self.more
    }

    /// Whether no error was reported.
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty() && self.more == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_few_short_and_printable_and_the_rest_is_counted() {
        let mut errors = DecodeErrors::default();
        assert!(errors.is_empty());
        errors.add("\u{1b}[31mred\u{1b}[0m\r\n\u{7}\u{9b}2J\u{202e}end\u{7f}");
        errors.add(&"x".repeat(10_000));
        for n in 0..10 {
            errors.add(&format!("error {n}"));
        }
        assert_eq!(errors.lines().len(), DecodeErrors::MAX_LINES);
        assert_eq!(errors.lines()[0], "[31mred[0m2Jend");
        assert_eq!(errors.lines()[1].len(), DecodeErrors::MAX_LINE);
        assert_eq!(errors.lines()[4], "error 2");
        assert_eq!(errors.more(), 7);

        let mut all = DecodeErrors::default();
        all.add("first");
        all.append(&errors);
        assert_eq!(all.lines().len(), DecodeErrors::MAX_LINES);
        assert_eq!(all.more(), 8);
        all.add_more(u64::MAX);
        assert_eq!(all.more(), u64::MAX);
    }

    #[test]
    fn decodes_that_report_the_same_count_once() {
        let reported = |lines: &[&str], more| {
            let mut errors = DecodeErrors::default();
            for line in lines {
                errors.add(line);
            }
            errors.add_more(more);
            errors
        };
        let five = ["a", "b", "c", "d", "e"];
        for (first, second, all) in [
            (reported(&[], 0), reported(&["a"], 0), reported(&["a"], 0)),
            (
                reported(&["a", "b", "a"], 0),
                reported(&["a", "b", "a"], 0),
                reported(&["a", "b", "a"], 0),
            ),
            (
                reported(&["a", "b", "c"], 0),
                reported(&["a", "c"], 0),
                reported(&["a", "b", "c"], 0),
            ),
            (
                reported(&["a", "c"], 0),
                reported(&["a", "b", "c"], 0),
                reported(&["a", "c", "b"], 0),
            ),
            (
                reported(&["a"], 0),
                reported(&["a", "a"], 0),
                reported(&["a", "a"], 0),
            ),
            (reported(&five, 7), reported(&five, 9), reported(&five, 9)),
            (
                reported(&["a", "b", "c"], 0),
                reported(&["d", "e", "f", "g"], 0),
                reported(&five, 2),
            ),
            (reported(&five, 0), reported(&["f"], 0), reported(&five, 1)),
        ] {
            let mut merged = first.clone();
            merged.merge(&second);
            assert_eq!(merged, all, "{first:?} {second:?}");
        }
    }
}
