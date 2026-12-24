//! A second reading of RFC 6716 section 3 and Appendix B, written apart from
//! the crate's parser, which the tests and the fuzz target judge it by.

/// Table 2 of RFC 6716, tenths of a millisecond.
const TENTHS: [u32; 32] = [
    100, 200, 400, 600, 100, 200, 400, 600, 100, 200, 400, 600, 100, 200, 100, 200, 25, 50, 100,
    200, 25, 50, 100, 200, 25, 50, 100, 200, 25, 50, 100, 200,
];

struct Cursor<'a> {
    b: &'a [u8],
    at: usize,
}
impl Cursor<'_> {
    fn byte(&mut self) -> Option<usize> {
        let v = *self.b.get(self.at)?;
        self.at += 1;
        Some(usize::from(v))
    }
    fn len(&mut self) -> Option<usize> {
        let a = self.byte()?;
        if a < 252 {
            Some(a)
        } else {
            Some(a + 4 * self.byte()?)
        }
    }
    fn left(&self) -> usize {
        self.b.len() - self.at
    }
}

/// The frame sizes and the end of one stream's packet, and its tenths of a
/// millisecond.
fn one(c: &mut Cursor<'_>, delimited: bool) -> Option<u32> {
    let toc = c.byte()?;
    let each = TENTHS[toc >> 3];
    let mut pad = 0;
    let mut known: Vec<usize> = Vec::new();
    let (count, cbr) = match toc & 3 {
        0 => (1, true),
        1 => (2, true),
        2 => (2, false),
        _ => {
            let m = c.byte()?;
            if m & 0x40 != 0 {
                loop {
                    let p = c.byte()?;
                    if p < 255 {
                        pad += p;
                        break;
                    }
                    pad += 254;
                }
            }
            (m & 63, m & 0x80 == 0)
        }
    };
    if count == 0 || count as u32 * each > 1200 {
        return None;
    }
    if !cbr {
        for _ in 0..count - 1 {
            known.push(c.len()?);
        }
    }
    if delimited {
        let n = c.len()?;
        let missing = count - known.len();
        known.extend(std::iter::repeat_n(n, missing));
    } else {
        let used: usize = known.iter().sum::<usize>() + pad;
        let rest = c.left().checked_sub(used)?;
        let missing = count - known.len();
        if rest % missing != 0 {
            return None;
        }
        known.extend(std::iter::repeat_n(rest / missing, missing));
    }
    if known.iter().any(|n| *n > 1275) {
        return None;
    }
    let bytes = known.iter().sum::<usize>() + pad;
    if bytes > c.left() {
        return None;
    }
    c.at += bytes;
    Some(count as u32 * each)
}

/// The samples at 48 kHz of a valid packet of `streams` streams, else `None`.
pub fn reference(packet: &[u8], streams: u8) -> Option<u32> {
    let mut c = Cursor { b: packet, at: 0 };
    let mut all = None;
    for s in 1..=streams {
        let d = one(&mut c, s < streams)?;
        if all.is_some_and(|a| a != d) {
            return None;
        }
        all = Some(d);
    }
    (c.left() == 0).then_some(())?;
    all.map(|t| t * 48 / 10)
}
