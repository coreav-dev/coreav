//! Flat grey streams of any picture size: an IDR picture without residual, then pictures whose blocks
//! are all skipped. Written from H.265 7.3, 9.3.2 and 9.3.4.
use super::{pcm, writer::Writer};

const RANGE_TAB_LPS: [[u8; 4]; 64] = [
    [128, 176, 208, 240],
    [128, 167, 197, 227],
    [128, 158, 187, 216],
    [123, 150, 178, 205],
    [116, 142, 169, 195],
    [111, 135, 160, 185],
    [105, 128, 152, 175],
    [100, 122, 144, 166],
    [95, 116, 137, 158],
    [90, 110, 130, 150],
    [85, 104, 123, 142],
    [81, 99, 117, 135],
    [77, 94, 111, 128],
    [73, 89, 105, 122],
    [69, 85, 100, 116],
    [66, 80, 95, 110],
    [62, 76, 90, 104],
    [59, 72, 86, 99],
    [56, 69, 81, 94],
    [53, 65, 77, 89],
    [51, 62, 73, 85],
    [48, 59, 69, 80],
    [46, 56, 66, 76],
    [43, 53, 63, 72],
    [41, 50, 59, 69],
    [39, 48, 56, 65],
    [37, 45, 54, 62],
    [35, 43, 51, 59],
    [33, 41, 48, 56],
    [32, 39, 46, 53],
    [30, 37, 43, 50],
    [29, 35, 41, 48],
    [27, 33, 39, 45],
    [26, 31, 37, 43],
    [24, 30, 35, 41],
    [23, 28, 33, 39],
    [22, 27, 32, 37],
    [21, 26, 30, 35],
    [20, 24, 29, 33],
    [19, 23, 27, 31],
    [18, 22, 26, 30],
    [17, 21, 25, 28],
    [16, 20, 23, 27],
    [15, 19, 22, 25],
    [14, 18, 21, 24],
    [14, 17, 20, 23],
    [13, 16, 19, 22],
    [12, 15, 18, 21],
    [12, 14, 17, 20],
    [11, 14, 16, 19],
    [11, 13, 15, 18],
    [10, 12, 15, 17],
    [10, 12, 14, 16],
    [9, 11, 13, 15],
    [9, 11, 12, 14],
    [8, 10, 12, 14],
    [8, 9, 11, 13],
    [7, 9, 11, 12],
    [7, 9, 10, 12],
    [7, 8, 10, 11],
    [6, 8, 9, 11],
    [6, 7, 9, 10],
    [6, 7, 8, 9],
    [2, 2, 2, 2],
];
const TRANS_IDX_LPS: [u8; 64] = [
    0, 0, 1, 2, 2, 4, 4, 5, 6, 7, 8, 9, 9, 11, 11, 12, 13, 13, 15, 15, 16, 16, 18, 18, 19, 19, 21,
    21, 22, 22, 23, 24, 24, 25, 26, 26, 27, 27, 28, 29, 29, 30, 30, 30, 31, 32, 32, 33, 33, 33, 34,
    34, 35, 35, 35, 36, 36, 36, 37, 37, 37, 38, 38, 63,
];
const TRANS_IDX_MPS: [u8; 64] = [
    1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26,
    27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50,
    51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 62, 63,
];

/// CABAC encoding (9.3.4.7 to 9.3.4.9 read backwards).
struct Encoder {
    low: u32,
    range: u32,
    started: bool,
    outstanding: u32,
    bits: Writer,
}

impl Encoder {
    fn put(&mut self, bit: bool) {
        if self.started {
            self.bits.flag(bit);
        }
        self.started = true;
        for _ in 0..core::mem::take(&mut self.outstanding) {
            self.bits.flag(!bit);
        }
    }

    fn renormalize(&mut self) {
        while self.range < 256 {
            self.shift();
            self.range <<= 1;
        }
    }

    fn shift(&mut self) {
        match self.low {
            0..256 => self.put(false),
            256..512 => {
                self.low -= 256;
                self.outstanding += 1;
            }
            _ => {
                self.low -= 512;
                self.put(true);
            }
        }
        self.low <<= 1;
    }

    fn bin(&mut self, (state, mps): &mut (u8, bool), bin: bool) {
        let index = usize::from(*state);
        let lps = u32::from(RANGE_TAB_LPS[index][(self.range >> 6 & 3) as usize]);
        self.range -= lps;
        if bin == *mps {
            *state = TRANS_IDX_MPS[index];
        } else {
            self.low += self.range;
            self.range = lps;
            *mps ^= *state == 0;
            *state = TRANS_IDX_LPS[index];
        }
        self.renormalize();
    }

    fn terminate(&mut self, end: bool) {
        self.range -= 2;
        if end {
            self.low += self.range;
            self.range = 2;
        }
        self.renormalize();
        if end {
            self.put(self.low >> 9 & 1 != 0);
            self.bits.u(2, self.low >> 7 & 3 | 1);
        }
    }
}

/// A context's first state and most probable value for QP 26 (9.3.2.2).
fn context(value: i32) -> (u8, bool) {
    let state = ((((value >> 4) * 5 - 45) * 26) >> 4) + ((value & 15) * 8 - 16);
    match state.clamp(1, 126) {
        state @ 64.. => (state as u8 - 64, true),
        state => (63 - state as u8, false),
    }
}

fn profile(writer: &mut Writer, depth: u32) {
    writer.u(3, 0);
    writer.u(5, if depth == 10 { 2 } else { 1 });
    writer.u(32, if depth == 10 { 1 << 29 } else { 3 << 29 });
    writer.u(32, 0);
    writer.u(16, 0);
    writer.u(8, 186);
}

/// The size of a picture, and how many are kept and how many may precede another in coding order
/// but follow it in output order.
#[derive(Clone, Copy)]
pub(super) struct Shape {
    /// Width and height, both multiples of 16.
    pub(super) size: [u32; 2],
    pub(super) depth: u32,
    pub(super) dpb: u32,
    pub(super) reorder: u32,
}

/// Three parameter sets and then `pictures` pictures of one slice each. A picture is output once
/// `reorder` later ones are decoded.
pub(super) fn stream(shape: Shape, pictures: u32) -> Vec<Vec<u8>> {
    let Shape {
        size: [width, height],
        depth,
        dpb,
        reorder,
    } = shape;
    let mut vps = Writer::default();
    vps.u(4, 0);
    vps.u(2, 3);
    vps.u(6, 0);
    vps.u(3, 0);
    vps.flag(true);
    vps.u(16, 0xffff);
    profile(&mut vps, depth);
    vps.flag(true);
    for value in [dpb - 1, reorder, 0] {
        vps.ue(value);
    }
    vps.u(6, 0);
    vps.ue(0);
    vps.u(2, 0);
    let mut sps = Writer::default();
    sps.u(4, 0);
    sps.u(3, 0);
    sps.flag(true);
    profile(&mut sps, depth);
    for value in [0, 1, width, height] {
        sps.ue(value);
    }
    sps.flag(false);
    for value in [depth - 8, depth - 8, 4] {
        sps.ue(value);
    }
    sps.flag(true);
    for value in [dpb - 1, reorder, 0, 1, 0, 0, 2, 0, 0] {
        sps.ue(value);
    }
    sps.u(4, 0);
    sps.ue(0);
    sps.u(5, 0);
    let mut pps = Writer::default();
    pps.ue(0);
    pps.ue(0);
    pps.u(7, 0);
    for _ in 0..3 {
        pps.ue(0);
    }
    pps.u(3, 0);
    pps.ue(0);
    pps.ue(0);
    pps.u(6, 0);
    pps.u(6, 0b010100);
    pps.ue(0);
    pps.u(2, 0);
    let mut nals = vec![
        pcm::escaped(32, &vps.rbsp()),
        pcm::escaped(33, &sps.rbsp()),
        pcm::escaped(34, &pps.rbsp()),
    ];
    for picture in 0..pictures {
        let intra = picture == 0;
        let mut header = Writer::default();
        header.flag(true);
        if intra {
            header.flag(false);
        }
        header.ue(0);
        header.ue(if intra { 2 } else { 1 });
        if !intra {
            header.u(8, picture & 255);
            header.flag(false);
            for value in [1, 0, 0] {
                header.ue(value);
            }
            header.flag(true);
            header.flag(false);
            header.ue(4);
        }
        header.ue(0);
        let mut encoder = Encoder {
            low: 0,
            range: 510,
            started: false,
            outstanding: 0,
            bits: Writer::default(),
        };
        let mut skipped = [197, 185, 201].map(context);
        let mut coded = [184, 184, 63, 94, 141].map(context);
        let (columns, rows) = (width / 16, height / 16);
        for block in 0..columns * rows {
            if intra {
                let [part, mode, chroma, cbf_chroma, cbf_luma] = &mut coded;
                encoder.bin(part, true);
                encoder.bin(mode, true);
                encoder.shift();
                encoder.bin(chroma, false);
                encoder.bin(cbf_chroma, false);
                encoder.bin(cbf_chroma, false);
                encoder.bin(cbf_luma, false);
            } else {
                let left = usize::from(block % columns != 0);
                encoder.bin(&mut skipped[left + usize::from(block >= columns)], true);
            }
            encoder.terminate(block + 1 == columns * rows);
        }
        let mut rbsp = header.rbsp();
        rbsp.extend(encoder.bits.bytes());
        nals.push(pcm::escaped(if intra { 19 } else { 1 }, &rbsp));
    }
    nals
}
