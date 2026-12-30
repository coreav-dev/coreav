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
    localized(key).0.eq_ignore_ascii_case("ENCODER") || describes_extent(key)
}

/// Whether a tag of the name `key`, of a stream or the file and in any
/// language, measures all of the source: false for a part of it.
pub fn describes_extent(key: &str) -> bool {
    let name = localized(key).0.to_ascii_uppercase().replace(' ', "_");
    name.starts_with("_STATISTICS_")
        || matches!(
            name.as_str(),
            "DURATION" | "BPS" | "NUMBER_OF_FRAMES" | "NUMBER_OF_BYTES"
        )
        || describes_sound(key)
}

/// Whether a tag of the name `key`, of a stream or the file, counts the
/// samples of the source's encoded sound that a player leaves out (iTunes).
pub fn describes_sound(key: &str) -> bool {
    localized(key).0.eq_ignore_ascii_case("iTunSMPB")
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
