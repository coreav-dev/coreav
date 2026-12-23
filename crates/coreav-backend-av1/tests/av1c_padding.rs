//! Configuration padding does not change the decoded picture.

use coreav_backend_av1::{NativeAv1, NativeOptions};
use coreav_decode::{Backend, Codec, CodecConfig, ConfigKind, Limits, Packet, StreamConfig};

#[test]
fn av1c_padding_does_not_discard_the_sequence_header() {
    let record = [0x81, 0x00, 0x0c, 0x00];
    let sequence = [0x0a, 0x06, 0x18, 0x15, 0x7f, 0xbc, 0x00, 0x08];
    let padding = [0x7a, 0x01, 0x80];
    let sample = [0x32, 0x06, 0x12, 0x00, 0x00, 0x00, 0x00, 0x32];
    for suffix in [&[][..], padding.as_slice()] {
        let stream = StreamConfig {
            config: Some(CodecConfig {
                kind: ConfigKind::Av1c,
                data: [record.as_slice(), sequence.as_slice(), suffix].concat(),
            }),
            ..StreamConfig::new(Codec::Av1)
        };
        let backend = NativeAv1::with_options(NativeOptions {
            threads: Some(1),
            ..NativeOptions::default()
        });
        let mut decoder = backend.open(&stream, &Limits::default()).unwrap();
        decoder
            .send_packet(&Packet {
                data: &sample,
                pts: Some(0),
                dts: None,
                keyframe: true,
                discard: false,
            })
            .unwrap();
        let frame = decoder.receive_frame().unwrap().unwrap();
        assert_eq!((frame.width(), frame.height()), (64, 48));
    }
}
