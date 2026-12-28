//! Pictures cut to the size that the container states.

use coreav_decode::{BackendKind, Codec, Decoder, DecoderInfo, Error, ErrorKind, Frame, Packet};
use coreav_isobmff::Source;

use crate::VideoStream;

impl VideoStream {
    /// `decoder`, whose frames are cut to the size that the container states
    /// for an H.264 stream ([`Frame::trim`]): where that is the size `asked`
    /// for, or where the native decoder decodes a stream whose headers state
    /// several sizes. That decoder cuts a picture as FFmpeg does, one at a
    /// time, and the frames could then change size.
    pub fn cut<S: Source>(
        &self,
        source: &mut S,
        decoder: Box<dyn Decoder>,
        asked: Option<(u32, u32)>,
    ) -> Box<dyn Decoder> {
        let native = decoder.info().backend == BackendKind::Native;
        match self.stream.width.zip(self.stream.height) {
            Some(size)
                if self.stream.codec == Codec::H264
                    && (asked == Some(size) || (native && self.several_sizes(source))) =>
            {
                Box::new(Cut { decoder, size })
            }
            _ => decoder,
        }
    }
}

struct Cut {
    decoder: Box<dyn Decoder>,
    size: (u32, u32),
}

impl Decoder for Cut {
    fn send_packet(&mut self, packet: &Packet<'_>) -> Result<(), Error> {
        self.decoder.send_packet(packet)
    }

    fn send_eof(&mut self) -> Result<(), Error> {
        self.decoder.send_eof()
    }

    fn receive_frame(&mut self) -> Result<Option<Frame>, Error> {
        let frame = self.decoder.receive_frame()?;
        frame
            .map(|frame| frame.trim(self.size))
            .transpose()
            .map_err(|e| Error::new(ErrorKind::Backend, format!("cutting a frame: {e}")))
    }

    fn settle(&mut self) -> Result<(), Error> {
        self.decoder.settle()
    }

    fn info(&self) -> &DecoderInfo {
        self.decoder.info()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use coreav_decode::Isolation;
    use coreav_frame::{Chroma, ColorInfo, Picture, PixelFormat, Pixels};

    use super::*;

    /// Gives its frame only once it has settled, as a decoder does whose
    /// threads have not finished.
    struct Late {
        info: DecoderInfo,
        frame: Option<Frame>,
        settled: bool,
    }

    impl Decoder for Late {
        fn send_packet(&mut self, _: &Packet<'_>) -> Result<(), Error> {
            Ok(())
        }

        fn send_eof(&mut self) -> Result<(), Error> {
            Ok(())
        }

        fn receive_frame(&mut self) -> Result<Option<Frame>, Error> {
            Ok(self.frame.take_if(|_| self.settled))
        }

        fn settle(&mut self) -> Result<(), Error> {
            self.settled = true;
            Ok(())
        }

        fn info(&self) -> &DecoderInfo {
            &self.info
        }
    }

    #[test]
    fn a_settled_frame_is_waited_for_and_cut() {
        let format = PixelFormat::Yuv {
            chroma: Chroma::Cs420,
            depth: 8,
        };
        let mut cut = Cut {
            decoder: Box::new(Late {
                info: DecoderInfo {
                    backend: BackendKind::Native,
                    isolation: Isolation::InProcess,
                    decoder: "late".into(),
                },
                frame: Some(Frame {
                    pts: Some(7),
                    color: ColorInfo::default(),
                    pixels: Pixels::Cpu(Picture::zeroed(192, 152, format).unwrap()),
                }),
                settled: false,
            }),
            size: (192, 144),
        };
        assert!(cut.receive_frame().unwrap().is_none());
        let frame = cut.settled_frame().unwrap().unwrap();
        assert_eq!((frame.width(), frame.height()), (192, 144));
    }
}
