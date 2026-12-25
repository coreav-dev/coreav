//! Source tags under the names the pinned FFmpeg gives them in Matroska.

use super::{Tag, language};

/// The title among `tags`, the tags of the file or of the track at `track`,
/// and the others but those named in `left_out`.
///
/// A name that ends in `-` and the code of a language is one in that
/// language, as `ffprobe` prints it, and keeps the rest of its name. Text
/// ends at a NUL.
pub fn source_tags<'a>(
    track: Option<usize>,
    tags: impl IntoIterator<Item = &'a (String, String)>,
    left_out: &[&str],
) -> (Option<String>, Vec<Tag>) {
    let text = |text: &str| text.split('\0').next().unwrap_or_default().to_owned();
    let mut title = None;
    let mut out = Vec::new();
    for (key, value) in tags {
        let localized = key
            .rsplit_once('-')
            .and_then(|(name, end)| Some((name, Some(language::bibliographic(end)?.to_owned()))));
        let (key, language) = localized.unwrap_or((key, None));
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
            track,
            name,
            language,
            value: text(value),
        });
    }
    (title, out)
}

/// A track's own `DURATION` tag, of milliseconds.
pub fn duration_tag(track: usize, end: u64) -> Tag {
    let (minutes, milliseconds) = (end / 60_000, end % 60_000);
    Tag {
        track: Some(track),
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
