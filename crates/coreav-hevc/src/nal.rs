use crate::{Error, Limits, Result};

/// Removes packet terminal zero padding under the same rule as Annex B framing.
/// Complete encapsulated CABAC zero words remain part of the original NAL.
pub fn packet_nal(nal: &[u8], max: usize) -> Result<(&[u8], usize)> {
    if nal.len() > max {
        return Err(Error::Limit("max_nal_bytes"));
    }
    let payload = nal
        .get(2..)
        .ok_or(Error::InvalidData("truncated_nal_header"))?;
    let end = 2 + payload
        .iter()
        .rposition(|&byte| byte != 0)
        .map_or(0, |i| i + 1);
    let coded = nal
        .get(..end)
        .ok_or(Error::InvalidData("packet_nal_bounds"))?;
    Ok((coded, nal.len() - end))
}

/// Whether a NAL unit's type says that it holds SEI messages. The rest of its header may be
/// damaged or missing.
pub fn is_sei(nal: &[u8]) -> bool {
    nal.first()
        .is_some_and(|first| matches!((first >> 1) & 63, 39 | 40))
}

/// The two-byte NAL header from H.265 clause 7.3.1.2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NalHeader {
    /// Six-bit NAL unit type.
    pub unit_type: u8,
    /// Layer identifier; this parser admits only zero.
    pub layer_id: u8,
    /// Temporal identifier, after subtracting one from the syntax value.
    pub temporal_id: u8,
}

impl NalHeader {
    /// Validate a complete NAL header, without an Annex B start code.
    pub fn parse(nal: &[u8]) -> Result<Self> {
        let Some([first, second]) = nal.first_chunk::<2>() else {
            return Err(Error::InvalidData("truncated_nal_header"));
        };
        if first & 0x80 != 0 || second & 7 == 0 {
            return Err(Error::InvalidData("nal_header"));
        }
        let header = Self {
            unit_type: (first >> 1) & 63,
            layer_id: ((first & 1) << 5) | (second >> 3),
            temporal_id: (second & 7) - 1,
        };
        if header.layer_id != 0 {
            return Err(Error::Unsupported("nuh_layer_id"));
        }
        if ((16..=23).contains(&header.unit_type) || matches!(header.unit_type, 32 | 33 | 36 | 37))
            && header.temporal_id != 0
            || (2..=5).contains(&header.unit_type) && header.temporal_id == 0
        {
            return Err(Error::InvalidData("nal_temporal_id"));
        }
        Ok(header)
    }
}

pub(crate) fn rbsp(nal: &[u8], limits: &Limits) -> Result<Vec<u8>> {
    if nal.len() > limits.max_nal_bytes {
        return Err(Error::Limit("max_nal_bytes"));
    }
    let payload = nal
        .get(2..)
        .ok_or(Error::InvalidData("truncated_nal_header"))?;
    let mut result = Vec::new();
    result
        .try_reserve_exact(payload.len())
        .map_err(|_| Error::Limit("rbsp_allocation"))?;
    let mut escapes = Escapes::new(payload);
    let mut from = 0;
    while let Some(escape) = escapes.next_before(payload.len())? {
        result.extend_from_slice(payload.get(from..escape).unwrap_or_default());
        from = escape + 1;
    }
    result.extend_from_slice(payload.get(from..).unwrap_or_default());
    Ok(result)
}

/// The first position from `from` whose byte and the next are both zero.
fn zero_pair(data: &[u8], mut from: usize) -> Option<usize> {
    const STEP: usize = 16;
    loop {
        while let Some(chunk) = data.get(from..).and_then(|rest| rest.first_chunk::<STEP>()) {
            if chunk.iter().fold(false, |zero, &byte| zero | (byte == 0)) {
                break;
            }
            from += STEP;
        }
        let rest = data.get(from..)?;
        let rest = rest.get(..(STEP + 1).min(rest.len()))?;
        if let Some(at) = rest.windows(2).position(|pair| *pair == [0, 0]) {
            return Some(from + at);
        }
        if rest.len() <= STEP {
            return None;
        }
        from += STEP;
    }
}

/// Finds the emulation prevention bytes of H.265 clause 7.3.1.1 in a NAL unit payload.
pub(crate) struct Escapes<'a> {
    payload: &'a [u8],
    from: usize,
    found: usize,
}

impl<'a> Escapes<'a> {
    pub(crate) fn new(payload: &'a [u8]) -> Self {
        Self {
            payload,
            from: 0,
            found: 0,
        }
    }

    /// The next one before `limit`, or an error if the payload breaks the rule before `limit`.
    fn next_before(&mut self, limit: usize) -> Result<Option<usize>> {
        let limit = limit.min(self.payload.len());
        let searched = self.payload.get(..limit).unwrap_or_default();
        while let Some(pair) = zero_pair(searched, self.from) {
            let at = pair + 2;
            let Some(&byte) = searched.get(at) else {
                self.from = pair;
                return Ok(None);
            };
            self.from = at + 1;
            match byte {
                0..3 => return Err(Error::InvalidData("unescaped_start_code")),
                3 if self.payload.get(at + 1).is_some_and(|&next| next > 3) => {
                    return Err(Error::InvalidData("emulation_prevention"));
                }
                3 => {
                    self.found += 1;
                    return Ok(Some(at));
                }
                _ => {}
            }
        }
        self.from = self.from.max(limit.saturating_sub(1));
        Ok(None)
    }

    /// How many bytes the first `raw` payload bytes hold without the emulation prevention bytes.
    /// `raw` must not decrease from call to call.
    pub(crate) fn unescaped(&mut self, raw: usize) -> Result<usize> {
        while self.next_before(raw)?.is_some() {}
        Ok(raw - self.found)
    }
}

/// The byte-by-byte reference for `Escapes`.
#[cfg(test)]
pub(crate) struct Unescape<'a> {
    bytes: core::slice::Iter<'a, u8>,
    zeros: u8,
}

#[cfg(test)]
impl<'a> Unescape<'a> {
    pub(crate) fn new(payload: &'a [u8]) -> Self {
        Self {
            bytes: payload.iter(),
            zeros: 0,
        }
    }
}

#[cfg(test)]
impl Iterator for Unescape<'_> {
    type Item = Result<Option<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        let &byte = self.bytes.next()?;
        if self.zeros == 2 {
            if byte == 3 {
                if self.bytes.as_slice().first().is_some_and(|next| *next > 3) {
                    return Some(Err(Error::InvalidData("emulation_prevention")));
                }
                self.zeros = 0;
                return Some(Ok(None));
            }
            if byte < 3 {
                return Some(Err(Error::InvalidData("unescaped_start_code")));
            }
        }
        self.zeros = if byte == 0 { self.zeros + 1 } else { 0 };
        Some(Ok(Some(byte)))
    }
}

/// Iterate complete Annex B NAL units without copying their bytes.
pub struct AnnexB<'a> {
    data: &'a [u8],
    started: bool,
    failed: bool,
    empty_after_start: bool,
}

impl<'a> AnnexB<'a> {
    /// The input must be a complete byte stream, including its last NAL.
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            started: false,
            failed: false,
            empty_after_start: false,
        }
    }
}

fn start_code(data: &[u8]) -> Option<(usize, usize)> {
    let mut from = 0;
    loop {
        let begin = zero_pair(data, from)?;
        let zeros = data
            .get(begin..)?
            .iter()
            .take_while(|&&byte| byte == 0)
            .count();
        from = begin + zeros;
        if *data.get(from)? == 1 {
            return Some((begin, from + 1));
        }
    }
}

impl<'a> Iterator for AnnexB<'a> {
    type Item = Result<&'a [u8]>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        if self.empty_after_start {
            self.failed = true;
            return Some(Err(Error::InvalidData("empty_nal")));
        }
        if self.data.is_empty() {
            return None;
        }
        if !self.started {
            let Some((begin, end)) = start_code(self.data) else {
                self.failed = true;
                return Some(Err(Error::InvalidData("annex_b_start_code")));
            };
            if self
                .data
                .get(..begin)
                .is_none_or(|prefix| prefix.iter().any(|b| *b != 0))
            {
                self.failed = true;
                return Some(Err(Error::InvalidData("annex_b_leading_bytes")));
            }
            self.data = self.data.get(end..).unwrap_or_default();
            self.started = true;
        }
        let (end, next) = start_code(self.data).unwrap_or((self.data.len(), self.data.len()));
        self.empty_after_start = end < self.data.len() && next == self.data.len();
        let mut nal = self.data.get(..end).unwrap_or_default();
        while nal.last() == Some(&0) {
            nal = nal.get(..nal.len() - 1).unwrap_or_default();
        }
        self.data = self.data.get(next..).unwrap_or_default();
        if nal.is_empty() {
            self.failed = true;
            return Some(Err(Error::InvalidData("empty_nal")));
        }
        Some(Ok(nal))
    }
}

/// Iterate NAL units framed with one to four big-endian length bytes.
pub struct LengthPrefixed<'a> {
    data: &'a [u8],
    length_bytes: u8,
    failed: bool,
}

impl<'a> LengthPrefixed<'a> {
    /// Reject a length width outside one through four.
    pub fn new(data: &'a [u8], length_bytes: u8) -> Result<Self> {
        if !(1..=4).contains(&length_bytes) {
            return Err(Error::InvalidData("nal_length_width"));
        }
        Ok(Self {
            data,
            length_bytes,
            failed: false,
        })
    }
}

impl<'a> Iterator for LengthPrefixed<'a> {
    type Item = Result<&'a [u8]>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.data.is_empty() {
            return None;
        }
        let result = (|| {
            let prefix = self
                .data
                .get(..usize::from(self.length_bytes))
                .ok_or(Error::InvalidData("truncated_nal_length"))?;
            let len = prefix
                .iter()
                .fold(0usize, |len, byte| (len << 8) | usize::from(*byte));
            if len == 0 {
                return Err(Error::InvalidData("empty_nal"));
            }
            let rest = self
                .data
                .get(prefix.len()..)
                .ok_or(Error::InvalidData("truncated_nal_length"))?;
            let nal = rest.get(..len).ok_or(Error::InvalidData("truncated_nal"))?;
            self.data = rest.get(len..).unwrap_or_default();
            Ok(nal)
        })();
        self.failed = result.is_err();
        Some(result)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{Unescape, rbsp, start_code};
    use crate::{Limits, Result};

    /// Bytes in which zeros and the values around them are common.
    pub(crate) fn zero_heavy(state: &mut u64, length: usize) -> Vec<u8> {
        let mut below = |limit: u64| {
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            *state % limit
        };
        let zeros = [2, 4, 20][below(3) as usize];
        (0..length)
            .map(|_| match below(zeros) {
                0 => 0,
                1 => below(5) as u8,
                _ => below(256) as u8,
            })
            .collect()
    }

    #[test]
    fn scanning_in_groups_matches_scanning_byte_by_byte() {
        let mut state = 0x9e37_79b9_7f4a_7c15;
        let (mut accepted, mut escaped, mut codes) = (0, 0, 0);
        for case in 0..200_000 {
            let data = zero_heavy(&mut state, case % 70);
            let mut nal = vec![2, 1];
            nal.extend_from_slice(&data);
            let expected: Result<Vec<_>> = Unescape::new(&data).collect();
            let expected: Result<Vec<u8>> =
                expected.map(|bytes| bytes.into_iter().flatten().collect());
            assert_eq!(rbsp(&nal, &Limits::default()), expected, "{data:?}");
            if let Ok(bytes) = expected {
                accepted += 1;
                escaped += usize::from(bytes.len() < data.len());
            }
            let mut zeros = 0;
            let code = data.iter().position(|&byte| {
                let found = byte == 1 && zeros >= 2;
                zeros = if byte == 0 { zeros + 1 } else { 0 };
                found
            });
            let expected = code.map(|at| {
                let before = data[..at].iter().rev();
                (at - before.take_while(|&&byte| byte == 0).count(), at + 1)
            });
            assert_eq!(start_code(&data), expected, "{data:?}");
            codes += usize::from(expected.is_some());
        }
        assert!(accepted > 20_000 && escaped > 1000 && codes > 1000);
    }

    #[test]
    fn unescape_yields_one_event_per_payload_byte() {
        let events: Result<Vec<_>> = Unescape::new(&[0, 0, 3, 0, 0, 3, 1, 3]).collect();
        assert_eq!(
            events.unwrap(),
            [
                Some(0),
                Some(0),
                None,
                Some(0),
                Some(0),
                None,
                Some(1),
                Some(3)
            ]
        );
    }

    #[test]
    fn terminal_escape_byte_retains_existing_unescape_behavior() {
        let events: Result<Vec<_>> = Unescape::new(&[0, 0, 3]).collect();
        assert_eq!(events.unwrap(), [Some(0), Some(0), None]);
    }
}
