/// The fields, most significant bit first, then the trailing bits when
/// `trailing`, padded to a byte.
pub(crate) fn bits(fields: &[(u32, u32)], trailing: bool) -> Vec<u8> {
    let mut bits: Vec<bool> = fields
        .iter()
        .flat_map(|&(value, width)| (0..width).rev().map(move |i| value >> i & 1 == 1))
        .collect();
    if trailing {
        bits.push(true);
    }
    while bits.len() % 8 != 0 {
        bits.push(false);
    }
    bits.chunks(8)
        .map(|byte| byte.iter().fold(0u8, |v, &b| v << 1 | u8::from(b)))
        .collect()
}

/// The fields, then the trailing bits.
pub(crate) fn payload(fields: &[(u32, u32)]) -> Vec<u8> {
    bits(fields, true)
}

/// An OBU of `obu_type` with a size field.
pub(crate) fn obu(obu_type: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![obu_type << 3 | 0b010];
    let mut size = payload.len();
    while size > 0x7f {
        out.push(0x80 | (size & 0x7f) as u8);
        size >>= 7;
    }
    out.push(size as u8);
    out.extend_from_slice(payload);
    out
}
