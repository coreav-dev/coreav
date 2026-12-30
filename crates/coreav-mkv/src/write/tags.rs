//! Source tags under the names the pinned FFmpeg gives them in Matroska.

use super::{Tag, Target, language};

/// The title among `tags`, all those of `target`, and the others but those
/// named in `left_out`.
///
/// A name that ends in `-` and the code of a language is one in that
/// language, as `ffprobe` prints it, and keeps the rest of its name. Text
/// ends at a NUL.
pub fn source_tags<'a>(
    target: Target,
    tags: impl IntoIterator<Item = &'a (String, String)>,
    left_out: &[&str],
) -> (Option<String>, Vec<Tag>) {
    let text = |text: &str| text.split('\0').next().unwrap_or_default().to_owned();
    let mut title = None;
    let mut out = Vec::new();
    for (key, value) in tags {
        let (key, language) = localized(key);
        let name = text(key).to_ascii_uppercase().replace(' ', "_");
        let name = match name.as_str() {
            _ if language.is_some() => name,
            "TITLE" => {
                title = Some(text(value));
                continue;
            }
            name if left_out.contains(&name) => continue,
            "TRACK" => "PART_NUMBER".to_owned(),
            "PERFORMER" => "LEAD_PERFORMER".to_owned(),
            _ => name,
        };
        out.push(Tag {
            target,
            name,
            language,
            value: text(value),
        });
    }
    (title, out)
}

/// The name in `key`, and the language that its end states.
fn localized(key: &str) -> (&str, Option<String>) {
    key.rsplit_once('-')
        .and_then(|(name, end)| Some((name, Some(language::bibliographic(end)?.to_owned()))))
        .unwrap_or((key, None))
}

/// Whether a stream's tag of the name `key`, in any language, says how the
/// source encodes the stream: false for the stream once it is encoded again.
/// These are the encoder, the duration and what mkvmerge counts.
pub fn describes_encoding(key: &str) -> bool {
    named(key.as_bytes(), &["ENCODER"]) || describes_extent(key.as_bytes())
}

/// Whether a tag of the name `key`, of a stream or the file and in any
/// language, measures all of the source: false for a part of it.
pub fn describes_extent(key: &[u8]) -> bool {
    let names = ["DURATION", "BPS", "NUMBER_OF_FRAMES", "NUMBER_OF_BYTES"];
    after(key, "_STATISTICS_").is_some() || named(key, &names) || named(key, &[GAPLESS])
}

/// Whether a tag of the name `key`, of a stream or the file, counts the
/// samples of the source's encoded sound that a player leaves out (iTunes).
pub fn describes_sound(key: &str) -> bool {
    named(key.as_bytes(), &[GAPLESS])
}

const GAPLESS: &str = "iTunSMPB";

/// Whether `key` is one of `names`, alone or with a hyphen and a language tag
/// (RFC 5646) of up to 35 bytes, which its section 4.4.1 asks readers to hold.
fn named(key: &[u8], names: &[&str]) -> bool {
    let is_language = |tag: &[u8]| {
        // Many items of a file can name one long key, so its length comes first.
        if tag.len() > 35 {
            return false;
        }
        let mut parts = tag.split(|byte| *byte == b'-');
        let language = parts.next().unwrap_or_default();
        matches!(language.len(), 2 | 3)
            && language.iter().all(u8::is_ascii_alphabetic)
            && parts.all(|p| matches!(p.len(), 1..=8) && p.iter().all(u8::is_ascii_alphanumeric))
    };
    let mut ends = names.iter().filter_map(|name| after(key, name));
    ends.any(|end| end.is_empty() || end.strip_prefix(b"-").is_some_and(is_language))
}

/// What follows `name` in `key`, in which a space can stand for `_`.
fn after<'a>(key: &'a [u8], name: &str) -> Option<&'a [u8]> {
    let (start, end) = key.split_at_checked(name.len())?;
    let same = |(a, b): (&u8, u8)| a.eq_ignore_ascii_case(&b) || (*a, b) == (b' ', b'_');
    start.iter().zip(name.bytes()).all(same).then_some(end)
}

/// A track's own `DURATION` tag, of milliseconds.
pub fn duration_tag(track: usize, end: u64) -> Tag {
    let (minutes, milliseconds) = (end / 60_000, end % 60_000);
    Tag {
        target: Target::Track(track),
        name: "DURATION".to_owned(),
        language: None,
        value: format!(
            "{:02}:{:02}:{:02}.{:03}000000",
            minutes / 60,
            minutes % 60,
            milliseconds / 1000,
            milliseconds % 1000
        ),
    }
}
