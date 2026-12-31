use std::collections::BTreeSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::Hasher;

/// Which texts of a source have the character U+FFFD in place of bytes that
/// are not UTF-8. A source can also hold the character itself.
///
/// It keeps a hash of each text, whatever its ASCII case and up to its first
/// NUL, so a text that a source holds both ways counts as replaced.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReplacedTexts(BTreeSet<u64>);

impl ReplacedTexts {
    /// Adds `text`, which was read from bytes that are not UTF-8.
    pub fn insert(&mut self, text: &str) {
        self.0.extend(hash(text));
    }

    /// Whether `text` is one of these.
    pub fn contains(&self, text: &str) -> bool {
        !self.0.is_empty() && hash(text).is_some_and(|hash| self.0.contains(&hash))
    }

    /// Adds those of `other`.
    pub fn append(&mut self, other: Self) {
        self.0.extend(other.0);
    }
}

/// `None` for a text without the character.
fn hash(text: &str) -> Option<u64> {
    let text = text.split('\0').next()?;
    text.contains(char::REPLACEMENT_CHARACTER).then(|| {
        let mut hasher = DefaultHasher::new();
        for byte in text.bytes() {
            // Matroska output has names in this form.
            hasher.write_u8(if byte == b' ' {
                b'_'
            } else {
                byte.to_ascii_uppercase()
            });
        }
        hasher.finish()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_texts_that_were_replaced_count() {
        let mut replaced = ReplacedTexts::default();
        assert!(!replaced.contains("a\u{fffd}"));
        replaced.insert("My a\u{fffd}\0b");
        replaced.insert("plain");
        for (text, counts) in [
            ("My a\u{fffd}", true),
            ("MY_A\u{fffd}\0c", true),
            ("a\u{fffd}", false),
            ("My a\0\u{fffd}", false),
            ("plain", false),
        ] {
            assert_eq!(replaced.contains(text), counts, "{text:?}");
        }
    }
}
