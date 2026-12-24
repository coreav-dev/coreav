//! A hostile Opus encoder process's output through the parent's reader
//! (`docs/design/transcode.md`, "Opus audio"): arbitrary bytes, split into
//! pieces at arbitrary points. Every packet handed on is within the
//! length limit and codes the duration asked, by a parser of its own
//! (`tests/opus_reference`), which judges any bytes as the crate's does, and the result is the packets or
//! an error, never a panic.
#![no_main]

#[path = "../../tests/opus_reference/mod.rs"]
mod opus_reference;

use coreav_worker::opus::{
    FRAME_SIZES, PacketReader, ReadError, Settings, multistream_samples, packet_samples,
};
use libfuzzer_sys::fuzz_target;
use opus_reference::reference;

fuzz_target!(|data: &[u8]| {
    let [step, shape, data @ ..] = data else {
        return;
    };
    let mut settings = Settings::new(shape % 8 + 1, 48_000);
    settings.frame_samples = FRAME_SIZES[usize::from(shape / 8) % FRAME_SIZES.len()];
    let mut reader = PacketReader::new(&settings);
    let mut handed = 0u64;
    for piece in data.chunks(usize::from(*step).max(1)) {
        let pushed = reader.push::<ReadError>(piece, &mut |packet| {
            assert!(!packet.is_empty() && packet.len() <= settings.max_packet_bytes());
            assert_eq!(
                reference(packet, settings.streams()),
                Some(settings.frame_samples)
            );
            handed += 1;
            Ok(())
        });
        if pushed.is_err() {
            return;
        }
    }
    assert_eq!(reader.packets(), handed);
    let _ = reader.finish();
    assert_eq!(
        multistream_samples(data, settings.streams()).ok(),
        reference(data, settings.streams())
    );
    assert_eq!(packet_samples(data).ok(), reference(data, 1));
});
