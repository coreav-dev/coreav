//! Source tags under the names the pinned FFmpeg gives them in Matroska.

use super::Tag;

/// The title among `tags`, the tags of the file or of the track at `track`,
/// and the others but those named in `left_out`.
///
/// A name that ends in `-` and three lowercase letters is one in that
/// language, as `ffprobe` prints it, and keeps the rest of its name. Text
/// ends at a NUL.
pub fn source_tags(
    track: Option<usize>,
    tags: &[(String, String)],
    left_out: &[&str],
) -> (Option<String>, Vec<Tag>) {
    let text = |text: &str| text.split('\0').next().unwrap_or_default().to_owned();
    let mut title = None;
    let mut out = Vec::new();
    for (key, value) in tags {
        let (key, language) = match key.rsplit_once('-') {
            Some((name, end)) if end.len() == 3 && end.bytes().all(|b| b.is_ascii_lowercase()) => {
                (name, Some(end.to_owned()))
            }
            _ => (key.as_str(), None),
        };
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
