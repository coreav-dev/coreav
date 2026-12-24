//! MP4 files with the edit list and sample tables of their first track
//! replaced.

/// An entry of an edit list: duration in movie ticks, media time, rate.
pub type Edit = (u32, i32, u32);

/// The rate of an edit that plays the media at its own speed.
pub const UNIT: u32 = 0x0001_0000;

fn boxed(kind: [u8; 4], body: &[u8]) -> Vec<u8> {
    let size = u32::try_from(body.len() + 8).unwrap();
    [&size.to_be_bytes()[..], &kind, body].concat()
}

/// A full box of `values`, `width` of them an entry.
pub fn table(kind: [u8; 4], version: u8, width: usize, values: &[u32]) -> Vec<u8> {
    let count = u32::try_from(values.len() / width).unwrap();
    let mut body = vec![version, 0, 0, 0];
    body.extend(count.to_be_bytes());
    body.extend(values.iter().flat_map(|v| v.to_be_bytes()));
    boxed(kind, &body)
}

/// The kind and the bytes of each box in `bytes`.
fn boxes(mut bytes: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut found = Vec::new();
    while !bytes.is_empty() {
        let size = u32::from_be_bytes(bytes[..4].try_into().unwrap());
        let (one, rest) = bytes.split_at(size.try_into().unwrap());
        found.push((one[4..8].try_into().unwrap(), one));
        bytes = rest;
    }
    found
}

fn rewrite(body: &[u8], edits: &[Edit], tables: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut tracks = 0;
    for (kind, whole) in boxes(body) {
        tracks += usize::from(&kind == b"trak");
        match &kind {
            b"edts" => {}
            _ if tables.iter().any(|table| table[4..8] == kind) => {}
            b"trak" | b"mdia" | b"minf" | b"stbl" if tracks <= 1 => {
                if &kind == b"mdia" {
                    let values = edits.iter().flat_map(|(length, start, rate)| {
                        [*length, u32::from_ne_bytes(start.to_ne_bytes()), *rate]
                    });
                    let list = table(*b"elst", 0, 3, &values.collect::<Vec<_>>());
                    out.extend(boxed(*b"edts", &list));
                }
                let mut inner = rewrite(&whole[8..], edits, tables);
                if &kind == b"stbl" {
                    inner.extend(tables.concat());
                }
                out.extend(boxed(kind, &inner));
            }
            _ => out.extend(whole),
        }
    }
    out
}

/// Moves the chunk offsets in a movie box by `by`.
fn move_chunks(movie: &mut [u8], by: usize) {
    let by = u32::try_from(by).unwrap();
    let found: Vec<usize> = (0..movie.len() - 4)
        .filter(|at| &movie[*at..at + 4] == b"stco")
        .collect();
    for at in found {
        let word =
            |at: usize, movie: &[u8]| u32::from_be_bytes(movie[at..at + 4].try_into().unwrap());
        for entry in 0..usize::try_from(word(at + 8, movie)).unwrap() {
            let at = at + 12 + 4 * entry;
            let moved = word(at, movie) + by;
            movie[at..at + 4].copy_from_slice(&moved.to_be_bytes());
        }
    }
}

/// `file` with `edits` as its first track's edit list and `tables` in place
/// of that track's sample table boxes of their kinds. Every other box keeps
/// its order.
pub fn edited(file: &[u8], edits: &[Edit], tables: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut media = false;
    for (kind, whole) in boxes(file) {
        media |= &kind == b"mdat";
        if &kind == b"moov" {
            let mut movie = boxed(kind, &rewrite(&whole[8..], edits, tables));
            if !media {
                let grown = movie.len() - whole.len();
                move_chunks(&mut movie, grown);
            }
            out.extend(movie);
        } else {
            out.extend(whole);
        }
    }
    out
}

/// `file` with its movie box, which is last, before the media.
pub fn movie_first(file: &[u8]) -> Vec<u8> {
    let parts = boxes(file);
    let (kind, movie) = parts.last().unwrap();
    assert_eq!(kind, b"moov");
    let mut movie = movie.to_vec();
    let grown = movie.len();
    move_chunks(&mut movie, grown);
    let mut out = parts[0].1.to_vec();
    out.extend(movie);
    for (_, whole) in &parts[1..parts.len() - 1] {
        out.extend(*whole);
    }
    out
}
