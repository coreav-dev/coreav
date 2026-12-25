//! H.264 NAL units written bit by bit.
#![allow(clippy::indexing_slicing)]

/// A NAL unit written bit by bit (H.264 7.2, 7.4.1.1).
pub struct Nal(u8, String);

impl Nal {
    pub fn new(header: u8) -> Self {
        Self(header, String::new())
    }

    pub fn u(mut self, value: u32, bits: usize) -> Self {
        if bits > 0 {
            self.1.push_str(&format!("{value:0bits$b}"));
        }
        self
    }

    pub fn ue(self, values: &[u32]) -> Self {
        values.iter().fold(self, |nal, value| {
            let bits = (32 - (value + 1).leading_zeros()) as usize;
            nal.u(value + 1, 2 * bits - 1)
        })
    }

    pub fn se(self, value: i32) -> Self {
        let magnitude = value.unsigned_abs();
        self.ue(&[if value > 0 {
            2 * magnitude - 1
        } else {
            2 * magnitude
        }])
    }

    pub fn align(mut self) -> Self {
        while self.1.len() % 8 != 0 {
            self.1.push('0');
        }
        self
    }

    /// The unit after its start code, with the stop bit.
    pub fn end(self) -> Vec<u8> {
        let nal = self.u(1, 1).align();
        let mut out = vec![0, 0, 0, 1, nal.0];
        let mut zeros = 0;
        for bits in nal.1.as_bytes().chunks(8) {
            let byte = bits.iter().fold(0, |byte, bit| byte << 1 | (bit - b'0'));
            if zeros >= 2 && byte <= 3 {
                out.push(3);
                zeros = 0;
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            out.push(byte);
        }
        out
    }
}
