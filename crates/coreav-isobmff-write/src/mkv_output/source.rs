use super::{
    CodecId, Data, Display, Error, Flags, Held, InputTrack, Media, MetadataBudget, OutputOptions,
    Packet, Rational, Source, SourceCover, Stored, Track, config, iso, ns, ns_u, origin_ticks,
    overflow, unsupported,
};
use crate::audio;
use coreav_isobmff::{Allowlist, Codec, EditList, FourCc, Limits, TrackKind};

/// What stands in the place of a source stream.
pub(super) struct Replaced {
    pub index: usize,
    pub header: Track,
    /// Whether the samples show the rotation, `Rotation::Applied`.
    pub turned: bool,
}

pub(super) struct IsoOptions<'a> {
    pub output: &'a OutputOptions<'a>,
    pub preserve_opus_edit: bool,
    /// Whether the copied sound that an edit list hides starts up to a second
    /// before the edit, as FFmpeg reads it, or with the first packet stored.
    pub leave_out_early: bool,
}

pub(super) fn isobmff<S: Source>(
    source: &mut S,
    options: IsoOptions<'_>,
    limits: &Limits,
    mkv_limits: &coreav_mkv::Limits,
    replacements: &[Replaced],
    held: &mut Held,
    metadata: &mut MetadataBudget,
) -> Result<Vec<InputTrack>, Error> {
    let IsoOptions {
        output: options,
        preserve_opus_edit,
        leave_out_early,
    } = options;
    let probe_limits = Limits {
        max_retained_bytes: limits
            .max_retained_bytes
            .min(metadata.limit - metadata.used),
        ..*limits
    };
    let movie =
        coreav_isobmff::probe(&mut *source, &probe_limits, &Allowlist::listing()).map_err(iso)?;
    for t in &movie.tracks {
        metadata.track(
            t.description
                .codec_config
                .as_ref()
                .map_or(0, |c| c.data.len()),
            3,
            t.handler_name.as_ref().map_or(0, |s| s.len()),
            0,
        )?;
    }
    let all;
    let selected = if let Some(selected) = &options.streams {
        selected.as_slice()
    } else {
        all = movie
            .tracks
            .iter()
            .map(|t| t.stream_index)
            .collect::<Vec<_>>();
        &all
    };
    if selected.len() as u64 > u64::from(mkv_limits.max_tracks) {
        return Err(unsupported("too many Matroska output tracks"));
    }
    let mut tracks = Vec::new();
    // The walk is made once, and a walk that fails isn't repeated either.
    let mut scanned = None;
    let mut budget = coreav_isobmff::Budget::new(limits);
    for &index in selected {
        let stream = options.metadata.and_then(|m| m.streams.get(index));
        if let Some((cover, size)) = stream.and_then(|s| s.cover.zip(s.size)) {
            held.track(mkv_limits)?;
            held.packets(1, mkv_limits)?;
            let track = cover_track(index, &cover, size)?;
            metadata.track(track.header.private.len(), 3, 0, 0)?;
            tracks.push(track);
            continue;
        }
        let t = movie
            .tracks
            .iter()
            .find(|t| t.stream_index == index)
            .ok_or_else(|| unsupported("a selected ISO track is not readable"))?;
        let replacement = replacements.iter().find(|replaced| replaced.index == index);
        if !matches!(t.edit_list, EditList::None | EditList::Simple { .. }) {
            return Err(unsupported("Matroska output needs a simple edit list"));
        }
        if t.kind == TrackKind::Video
            && movie.matrix == [0; 9]
            && t.matrix != coreav_isobmff::IDENTITY_MATRIX
        {
            return Err(unsupported(
                "a transformed ISO track with a movie matrix of zeros in Matroska output",
            ));
        }
        if t.kind == TrackKind::Video && t.matrix != coreav_isobmff::IDENTITY_MATRIX {
            let file = scanned
                .get_or_insert_with(|| crate::scan::scan(source, limits))
                .as_ref()
                .map_err(|error| iso(error.clone()))?;
            if file
                .traks
                .get(t.stream_index)
                .is_none_or(crate::scan::TrakScan::may_state_a_layout)
            {
                return Err(unsupported(
                    "a transformed ISO track that may be stereo or spherical in Matroska output",
                ));
            }
        }
        let d = &t.description;
        if replacement.is_none()
            && (!t.tables_valid
                || t.external_data
                || t.descriptions != 1
                || d.sound_packet.is_some())
        {
            return Err(unsupported(
                "Matroska copy needs one internal frame-based sample description",
            ));
        }
        let mut header = if let Some(Replaced { header, turned, .. }) = replacement {
            if matches!(header.media, Media::Video { .. }) != (t.kind == TrackKind::Video)
                || !matches!(t.kind, TrackKind::Video | TrackKind::Audio)
            {
                return Err(unsupported(
                    "a replacement does not match its source stream kind",
                ));
            }
            metadata.track(
                header.private.len(),
                3,
                header.name.as_ref().map_or(0, |s| s.len()),
                0,
            )?;
            let mut header = header.clone();
            if let Media::Video { pose, .. } = &mut header.media
                && !turned
            {
                *pose = config::pose(&t.display_matrix);
            }
            header
        } else {
            metadata.track(
                d.codec_config
                    .as_ref()
                    .map_or(0, |c| c.data.len())
                    .checked_add(4)
                    .ok_or_else(overflow)?,
                3,
                0,
                0,
            )?;
            let mut header = iso_mapping(d)?;
            if let Media::Video {
                colour,
                pose,
                interlaced,
                field_order,
                ..
            } = &mut header.media
            {
                *colour = d.color;
                *pose = config::pose(&t.display_matrix);
                if d.other_boxes.contains(&FourCc(*b"fiel")) {
                    let file = scanned.get_or_insert_with(|| crate::scan::scan(source, limits));
                    if let Err(error @ coreav_isobmff::Error::Io(_)) = file {
                        return Err(iso(error.clone()));
                    }
                    let track = file.as_ref().ok();
                    let track = track.and_then(|file| file.traks.get(t.stream_index));
                    let fiel = match track {
                        Some(track) => track.fiel(source).map_err(iso)?,
                        None => None,
                    };
                    // RFC 9559 5.1.4.1.28.2 numbers the orders as `fiel` does.
                    (*interlaced, *field_order) = match fiel {
                        Some([1, _]) => (2, 2),
                        Some([2, order @ (1 | 6 | 9 | 14)]) => (1, order),
                        _ => (0, 2),
                    };
                }
            }
            header
        };
        header.language = t
            .language
            .and_then(|l| String::from_utf8(l.to_vec()).ok())
            .unwrap_or_else(|| "und".into());
        let gapless = match replacement {
            None => movie.gapless_edit(t, &mut *source).map_err(iso)?,
            Some(_) => None,
        };
        let media = match (t.edit_list, gapless) {
            (EditList::Simple { media_time, .. }, _) => media_time,
            (_, Some(item)) => i64::from(item.encoder_delay),
            _ => 0,
        };
        let mut trim =
            u64::try_from(media).map_err(|_| unsupported("a negative media edit time"))?;
        if replacement.is_none()
            && d.codec == Codec::Opus
            && !preserve_opus_edit
            && t.edit_list == EditList::None
        {
            let skip = header
                .private
                .get(10..12)
                .and_then(|v| <[u8; 2]>::try_from(v).ok())
                .map(u16::from_le_bytes)
                .ok_or_else(|| unsupported("invalid OpusHead"))?;
            let ticks = u64::from(skip)
                .checked_mul(u64::from(t.timescale))
                .ok_or_else(overflow)?;
            if ticks % 48_000 != 0 {
                return Err(unsupported("Opus pre-skip is not a whole media tick"));
            }
            trim = ticks / 48_000;
        }
        // The gapless item trims the audio where it stands; an edit list also
        // moves it to the start.
        let mut shift = Rational::from_int(match gapless {
            Some(_) => 0,
            None => -i128::from(trim),
        });
        let early = |packet: &coreav_isobmff::Packet| {
            let end = packet.cts.saturating_add(i64::from(packet.duration));
            packet.cts < media && end <= media.saturating_sub(i64::from(t.timescale))
        };
        let copied_sound = replacement.is_none() && t.kind == TrackKind::Audio;
        let mut left_out = 0;
        let mut hidden = trim;
        if leave_out_early && copied_sound && t.edit_list != EditList::None {
            let mut budget = coreav_isobmff::Budget::new(limits);
            let packets = movie
                .packets(t.index, &mut *source, limits, &mut budget)
                .map_err(iso)?;
            for packet in packets {
                let packet = packet.map_err(iso)?;
                if !early(&packet) {
                    hidden = u64::try_from(media.saturating_sub(packet.cts)).unwrap_or(0);
                    break;
                }
                left_out += 1;
            }
        }
        if copied_sound {
            let scale = u64::from(t.timescale);
            if d.codec == Codec::Opus && t.edit_list != EditList::None && scale != 0 {
                let samples = |ticks: u64| {
                    let doubled = ticks.checked_mul(96_000).and_then(|v| v.checked_add(scale));
                    Ok::<_, Error>(doubled.ok_or_else(overflow)? / (2 * scale))
                };
                config::set_delay(&mut header, samples(hidden)?, 48_000)?;
                let samples = samples(trim)?;
                shift = Rational::new(-i128::from(samples) * i128::from(scale), 48_000)
                    .ok_or_else(overflow)?;
            } else {
                config::set_delay(&mut header, hidden, t.timescale)?;
            }
        }
        let origin = match replacement {
            None => origin_ticks(options.origin, Rational::from_int(i128::from(t.timescale)))?,
            Some(_) => 0,
        };
        let shift = shift
            .checked_add(Rational::from_int(-i128::from(origin)))
            .ok_or_else(overflow)?;
        let offset = t
            .presentation_offset(movie.timescale)
            .and_then(|v| v.checked_add(shift))
            .ok_or_else(overflow)?;
        let end = match gapless {
            Some(item) => Some((
                i128::from(u64::from(item.encoder_delay) + item.original_samples),
                u64::from(t.timescale),
            )),
            None => t
                .presentation(movie.timescale)
                .map(|(_, end)| (end.num, end.den)),
        };
        let end = end
            .map(|(num, den)| {
                ns(num, den).and_then(|end| {
                    end.checked_sub(
                        ns_u(trim.saturating_sub(media as u64), u64::from(t.timescale))? as i64,
                    )
                    .and_then(|end| {
                        end.checked_sub(ns(i128::from(origin), u64::from(t.timescale)).ok()?)
                    })
                    .ok_or_else(overflow)
                })
            })
            .transpose()?;
        held.track(mkv_limits)?;
        let mut track = InputTrack {
            index,
            header,
            packets: Vec::new(),
            time_base: Rational::new(1, u64::from(t.timescale)).ok_or_else(overflow)?,
            offset,
            prefix: Vec::new(),
            data: Data::of(replacement.map(|replaced| &replaced.header)),
        };
        if replacement.is_some() {
            tracks.push(track);
            continue;
        }
        let mut packets = movie
            .packets(t.index, &mut *source, limits, &mut budget)
            .map_err(iso)?
            .skip(left_out)
            .peekable();
        while let Some(packet) = packets.next() {
            let p = packet.map_err(iso)?;
            let pts = track.presentation_ns(p.cts)?;
            let dts = track.presentation_ns(p.dts)?;
            let sample_duration = ns_u(u64::from(p.duration), u64::from(t.timescale))?;
            let encoded_duration = match (d.aac_frame_length, d.configured_sample_rate) {
                (Some(samples), Some(rate)) if d.codec == Codec::Aac => {
                    ns_u(u64::from(samples), u64::from(rate))?
                }
                _ => sample_duration,
            };
            let mut duration = if d.codec == Codec::Aac && packets.peek().is_some() {
                encoded_duration
            } else {
                sample_duration
            };
            if let Some(end) = end
                && pts < end
            {
                duration = duration.min(end.abs_diff(pts));
            }
            if sample_duration == 0 || duration == 0 {
                return Err(unsupported("an ISO sample without a duration"));
            }
            held.packets(1, mkv_limits)?;
            track.packets.push(Stored {
                packet: Packet {
                    track: 0,
                    pts_ns: super::output_pts(pts, track.header.codec_delay_ns)?,
                    duration_ns: Some(if t.kind == TrackKind::Video {
                        duration
                    } else {
                        encoded_duration
                    }),
                    size: u64::from(p.size),
                    keyframe: p.keyframe,
                    invisible: t.kind == TrackKind::Video && !p.presented,
                    discard_padding_ns: (t.kind == TrackKind::Audio)
                        .then_some(encoded_duration)
                        .and_then(|encoded| encoded.checked_sub(duration).filter(|p| *p != 0))
                        .map(|p| i64::try_from(p).map_err(|_| overflow()))
                        .transpose()?,
                },
                dts_ns: dts,
                offset: p.offset,
            });
        }
        if d.codec == Codec::Opus {
            for stored in &mut track.packets {
                let mut bytes = [0u8; 2];
                let size = usize::try_from(stored.packet.size.min(2)).map_err(|_| overflow())?;
                source
                    .read_exact_at(stored.offset, bytes.get_mut(..size).ok_or_else(overflow)?)
                    .map_err(iso)?;
                let duration = config::opus_duration(bytes.get(..size).ok_or_else(overflow)?)?;
                let extra = duration
                    .checked_sub(stored.packet.duration_ns.ok_or_else(overflow)?)
                    .ok_or_else(|| {
                        unsupported("an Opus sample duration exceeds its encoded frame")
                    })?;
                let padding = stored
                    .packet
                    .discard_padding_ns
                    .unwrap_or(0)
                    .checked_add(i64::try_from(extra).map_err(|_| overflow())?)
                    .ok_or_else(overflow)?;
                stored.packet.duration_ns = Some(duration);
                stored.packet.discard_padding_ns = (padding != 0).then_some(padding);
            }
        }
        while track.packets.last().is_some_and(|s| {
            if t.kind == TrackKind::Video {
                s.packet.invisible
            } else {
                end.is_some_and(|end| s.dts_ns >= end)
            }
        }) {
            track.packets.pop();
        }
        // A last sample duration below the frame's says where the sound ends.
        // FFmpeg plays the whole frame of a file in fragments, of a single
        // E-AC-3 or MP3 frame, and of sound that starts later than the frame
        // lasts.
        let whole = movie.has_fragments()
            || matches!(d.codec, Codec::Eac3 | Codec::Mp3) && track.packets.len() == 1;
        if let Some(stored) = track.packets.last_mut().filter(|_| !whole)
            && let Some((samples, rate)) = last_frame(d.codec, stored, source)?
            && d.sample_rate.is_none_or(|stated| u64::from(stated) == rate)
        {
            let scale = u64::from(t.timescale);
            let packet = &mut stored.packet;
            let duration = packet.duration_ns.unwrap_or(0);
            let padding = u64::try_from(packet.discard_padding_ns.unwrap_or(0)).unwrap_or(0);
            let shown = duration.saturating_sub(padding);
            let late = t.rounded_presentation_offset(movie.timescale).unwrap_or(0);
            let late = u64::try_from(ns(late, scale)?).unwrap_or(0);
            // Both ends in the source's clock, whose rounding is no padding.
            // A sample that lasts over a tick longer than its frame has a gap
            // after it. A last frame that shows less than one sample after the
            // late start is played whole.
            let coded = ns_u(samples, rate)?;
            let full = ns_u(samples * scale / rate, scale)?;
            let cut = full.saturating_sub(shown).max(padding).min(coded);
            if shown < full
                && duration <= coded.saturating_add(ns_u(1, scale)?)
                && cut * rate >= 500_000_000
                && (shown.saturating_sub(late) + 1) * rate >= 1_000_000_000
            {
                packet.duration_ns = Some(coded);
                packet.discard_padding_ns = Some(i64::try_from(cut).map_err(|_| overflow())?);
            }
        }
        track.state_frame_duration(None);
        tracks.push(track);
    }
    Ok(tracks)
}

/// The samples and the sample rate of the last frame of an AC-3, E-AC-3 or
/// MP3 track, whose frames all decode to the same length. `None` for a packet
/// that is not exactly one frame: FFmpeg trims the padding of a packet from
/// each frame in it.
fn last_frame<S: Source>(
    codec: Codec,
    stored: &Stored,
    source: &mut S,
) -> Result<Option<(u64, u64)>, Error> {
    if !matches!(codec, Codec::Ac3 | Codec::Eac3 | Codec::Mp3) || stored.packet.size > 1 << 16 {
        return Ok(None);
    }
    let mut frame = vec![0; usize::try_from(stored.packet.size).map_err(|_| overflow())?];
    source
        .read_exact_at(stored.offset, &mut frame)
        .map_err(iso)?;
    Ok(match codec {
        Codec::Ac3 => audio::dac3(&frame)
            .filter(|(_, _, size)| *size == Some(frame.len()))
            .map(|(_, rate, _)| (audio::AC3_FRAME.into(), rate)),
        // Frames of fewer than six blocks follow each other in a packet.
        Codec::Eac3 => (audio::dec3(&frame).ok())
            .filter(|_| audio::eac3_independent_frames(&frame) == 1)
            .map(|(_, rate)| (audio::AC3_FRAME.into(), rate)),
        _ => coreav_audio::mp3::Header::parse(&frame)
            .ok()
            .filter(|header| header.frame_bytes() == Some(frame.len()))
            .map(|header| (header.samples() as u64, header.sample_rate)),
    }
    .map(|(samples, rate)| (samples, u64::from(rate)))
    .filter(|(_, rate)| *rate > 0))
}

/// A cover picture as FFmpeg writes it, a track with one packet at 0.
fn cover_track(
    index: usize,
    cover: &SourceCover,
    (width, height): (u32, u32),
) -> Result<InputTrack, Error> {
    let private = match cover.codec {
        CodecId::Mjpeg => Vec::new(),
        CodecId::Png => config::png_header(width, height),
        _ => return Err(unsupported("a cover picture other than JPEG or PNG")),
    };
    Ok(InputTrack {
        index,
        header: Track {
            codec: cover.codec,
            private,
            media: Media::Video {
                width,
                height,
                display: Display::Encoded,
                pose: coreav_mkv::write::Pose::default(),
                colour: cover.colour,
                interlaced: 0,
                field_order: 2,
            },
            default_duration_ns: Some(COVER_NS),
            codec_delay_ns: 0,
            seek_pre_roll_ns: 0,
            language: "und".into(),
            name: None,
            flags: Flags::default(),
        },
        packets: vec![Stored {
            packet: Packet {
                track: 0,
                pts_ns: 0,
                duration_ns: None,
                size: cover.size,
                keyframe: true,
                invisible: false,
                discard_padding_ns: None,
            },
            dts_ns: 0,
            offset: cover.offset,
        }],
        time_base: Rational::from_int(1),
        offset: Rational::from_int(0),
        prefix: Vec::new(),
        data: Data::Source,
    })
}

/// The duration that FFmpeg states for a cover picture: a tick of 90 kHz.
const COVER_NS: u64 = 11_111;

pub(super) fn matroska<S: Source>(
    source: &mut S,
    options: &OutputOptions<'_>,
    limits: &coreav_mkv::Limits,
    replacements: &[Replaced],
    held: &mut Held,
    metadata: &mut MetadataBudget,
) -> Result<Vec<InputTrack>, Error> {
    let probe_limits = coreav_mkv::Limits {
        max_retained_bytes: metadata.limit - metadata.used,
        ..*limits
    };
    let segment = coreav_mkv::probe(&mut *source, &probe_limits, &coreav_mkv::Allowlist::any())?;
    for t in &segment.tracks {
        metadata.track(
            t.codec_private.as_ref().map_or(0, |p| p.len()),
            t.language.len() + t.language_iso639.as_ref().map_or(0, |s| s.len()) + t.codec_id.len(),
            t.name.as_ref().map_or(0, |s| s.len()),
            match &t.encoding {
                coreav_mkv::Encoding::HeaderStripping(p) => p.len(),
                _ => 0,
            },
        )?;
    }
    let all;
    let selected = if let Some(selected) = &options.streams {
        selected.as_slice()
    } else {
        all = segment
            .tracks
            .iter()
            .map(|t| t.stream_index)
            .collect::<Vec<_>>();
        &all
    };
    if selected.len() as u64 > u64::from(limits.max_tracks) {
        return Err(unsupported("too many Matroska output tracks"));
    }
    let mut tracks = Vec::new();
    for &index in selected {
        let t = segment
            .tracks
            .iter()
            .find(|t| t.stream_index == index)
            .ok_or_else(|| unsupported("a selected Matroska track is not readable"))?;
        let replacement = replacements.iter().find(|replaced| replaced.index == index);
        if !t.timestamp_scale_one || replacement.is_none() && !t.packets_available() {
            return Err(unsupported(
                "a Matroska track with unsupported timing or encoding",
            ));
        }
        let media = match (&t.video, &t.audio) {
            (Some(v), _) => {
                let turned = replacement.is_some_and(|replaced| replaced.turned);
                if !turned && v.rotation() != Some(0) || v.crop != [0; 4] || v.alpha_mode != 0 {
                    return Err(unsupported("a transformed or alpha Matroska video track"));
                }
                Media::Video {
                    width: u32::try_from(v.pixel_width.unwrap_or(0)).map_err(|_| overflow())?,
                    height: u32::try_from(v.pixel_height.unwrap_or(0)).map_err(|_| overflow())?,
                    pose: coreav_mkv::write::Pose::default(),
                    colour: t.colour,
                    interlaced: u8::try_from(v.interlaced).map_err(|_| overflow())?,
                    field_order: u8::try_from(v.field_order).map_err(|_| overflow())?,
                    display: match (v.display_unit, v.display_width, v.display_height) {
                        (0, None, None) => Display::Encoded,
                        (0, w, h) => Display::Pixels(
                            w.or(v.pixel_width).unwrap_or(0),
                            h.or(v.pixel_height).unwrap_or(0),
                        ),
                        (1, Some(w), Some(h)) => Display::Centimetres(w, h),
                        (2, Some(w), Some(h)) => Display::Inches(w, h),
                        (3, Some(w), Some(h)) => Display::Ratio(w, h),
                        _ => Display::Unknown,
                    },
                }
            }
            (_, Some(a)) => {
                matroska_audio_rate(a, replacement.is_none())?;
                Media::Audio {
                    sample_rate: a.sampling_frequency as u32,
                    channels: u32::try_from(a.channels).map_err(|_| overflow())?,
                    bit_depth: a
                        .bit_depth
                        .map(u32::try_from)
                        .transpose()
                        .map_err(|_| overflow())?,
                }
            }
            _ => return Err(unsupported("a Matroska track other than video or audio")),
        };
        let prefix_size = match &t.encoding {
            coreav_mkv::Encoding::HeaderStripping(p) if replacement.is_none() => p.len(),
            _ => 0,
        };
        metadata.track(
            replacement.map_or_else(
                || t.codec_private.as_ref().map_or(0, |p| p.len()),
                |replaced| replaced.header.private.len(),
            ),
            t.language_iso639.as_ref().map_or(3, |s| s.len()),
            t.name.as_ref().map_or(0, |s| s.len()),
            prefix_size,
        )?;
        let prefix = match &t.encoding {
            _ if replacement.is_some() => Vec::new(),
            coreav_mkv::Encoding::None => Vec::new(),
            coreav_mkv::Encoding::HeaderStripping(p) => p.clone(),
            _ => {
                return Err(unsupported(
                    "compressed or encrypted Matroska output packets",
                ));
            }
        };
        let mut header = if let Some(Replaced { header, .. }) = replacement {
            if matches!(header.media, Media::Video { .. }) != matches!(media, Media::Video { .. }) {
                return Err(unsupported(
                    "a replacement does not match its source stream kind",
                ));
            }
            header.clone()
        } else {
            Track {
                codec: config::codec_id(t)?,
                private: t.codec_private.clone().unwrap_or_default(),
                media,
                default_duration_ns: t.default_duration,
                codec_delay_ns: t.codec_delay,
                seek_pre_roll_ns: t.seek_pre_roll,
                language: String::new(),
                name: None,
                flags: Flags::default(),
            }
        };
        header.language = t.language_iso639.clone().unwrap_or_else(|| "und".into());
        header.name = t.name.clone();
        header.flags.default = t.default;
        held.track(limits)?;
        tracks.push(InputTrack {
            index,
            header,
            packets: Vec::new(),
            time_base: Rational::new(i128::from(segment.timestamp_scale), 1_000_000_000)
                .ok_or_else(overflow)?,
            offset: Rational::from_int(0),
            prefix,
            data: Data::of(replacement.map(|replaced| &replaced.header)),
        });
    }
    let scale = segment.timestamp_scale.max(1);
    let ticks = Rational::new(1_000_000_000, scale).ok_or_else(overflow)?;
    let origin_ns = origin_ticks(options.origin, ticks)?
        .checked_mul(i64::try_from(scale).map_err(|_| overflow())?)
        .ok_or_else(overflow)?;
    for packet in segment.packets(&mut *source, limits) {
        let p = packet?;
        let original = segment.tracks.get(p.track).ok_or_else(overflow)?;
        for t in tracks
            .iter_mut()
            .filter(|t| t.index == original.stream_index && t.data == Data::Source)
        {
            if p.block_additions.is_some() {
                return Err(unsupported("Matroska block additions in copied output"));
            }
            if p.frames_in_block > 1 && t.header.default_duration_ns.is_none() {
                return Err(unsupported("Matroska laces without per-frame duration"));
            }
            let pts = i64::try_from(
                p.pts_ns(&segment)
                    .ok_or_else(|| unsupported("an unknown Matroska packet timestamp"))?,
            )
            .ok()
            .and_then(|pts| pts.checked_sub(origin_ns))
            .ok_or_else(overflow)?;
            let padding = p.discard_padding.filter(|v| {
                if *v > 0 {
                    p.lace + 1 == p.frames_in_block
                } else {
                    p.lace == 0
                }
            });
            let duration = p
                .block_duration
                .map(|d| {
                    d.checked_mul(segment.timestamp_scale)
                        .and_then(|n| {
                            if p.frames_in_block == 1 {
                                Some(n)
                            } else {
                                t.header.default_duration_ns.and_then(|step| {
                                    if p.lace + 1 == p.frames_in_block {
                                        n.checked_sub(
                                            step.checked_mul(u64::from(p.frames_in_block - 1))?,
                                        )
                                    } else {
                                        Some(step)
                                    }
                                })
                            }
                        })
                        .and_then(|n| n.checked_add(padding.unwrap_or(0).max(0) as u64))
                        .ok_or_else(overflow)
                })
                .transpose()?
                .or(t.header.default_duration_ns);
            held.packets(1, limits)?;
            t.packets.push(Stored {
                packet: Packet {
                    track: 0,
                    pts_ns: pts,
                    duration_ns: duration,
                    size: p.size(),
                    keyframe: p.keyframe,
                    invisible: p.invisible,
                    discard_padding_ns: padding,
                },
                dts_ns: pts,
                offset: p.offset,
            });
        }
    }
    Ok(tracks)
}

/// The header `write_output` builds for a copied ISO track. One mapping,
/// shared with the encode preflight.
pub(super) fn iso_mapping(d: &coreav_isobmff::SampleDescription) -> Result<Track, Error> {
    let mut header = config::description(
        config::iso_codec(d.codec)?,
        d.width
            .zip(d.height)
            .map(|(w, h)| (u32::from(w), u32::from(h))),
        d.pixel_aspect,
        d.configured_sample_rate.or(d.sample_rate),
        d.channels,
        d.configured_bits.map(u32::from),
        d.codec_config
            .as_ref()
            .map_or(&[][..], |c| c.data.as_slice()),
    )?;
    config::unstated(&mut header, d.pixel_aspect);
    Ok(header)
}

/// The sampling-frequency refusal `write_output` raises. A replaced track
/// skips the preservation check: the encoder's clock replaces the source.
pub(super) fn matroska_audio_rate(audio: &coreav_mkv::Audio, copied: bool) -> Result<(), Error> {
    if copied
        && (audio.sampling_frequency.fract() != 0.0
            || audio
                .output_sampling_frequency
                .is_some_and(|rate| rate != audio.sampling_frequency))
    {
        return Err(unsupported(
            "Matroska output cannot preserve this sampling frequency",
        ));
    }
    if !audio.sampling_frequency.is_finite()
        || audio.sampling_frequency < 1.0
        || audio.sampling_frequency > f64::from(u32::MAX)
    {
        return Err(unsupported("an invalid Matroska sampling frequency"));
    }
    Ok(())
}

/// The writer's refusal when a copied audio stream cannot be mapped.
/// A stream that is not audio, or a file that cannot be probed, is `Ok`:
/// the writer still owns those failures. Reads descriptions only.
pub(super) fn copied_audio_mapping<S: Source>(
    source: &mut S,
    streams: &[usize],
) -> Result<(), Error> {
    if streams.is_empty() {
        return Ok(());
    }
    if matroska_prefix(source) {
        copied_matroska_audio(source, streams)
    } else {
        copied_iso_audio(source, streams)
    }
}

fn matroska_prefix<S: Source>(source: &mut S) -> bool {
    let Ok(size) = source.len() else {
        return false;
    };
    if size < 4 {
        return false;
    }
    let mut prefix = [0u8; 4];
    source.read_exact_at(0, &mut prefix).is_ok() && coreav_mkv::sniff(&prefix)
}

fn copied_iso_audio<S: Source>(source: &mut S, streams: &[usize]) -> Result<(), Error> {
    let movie =
        coreav_isobmff::probe(source, &Limits::default(), &Allowlist::listing()).map_err(iso)?;
    for &index in streams {
        let track = movie
            .tracks
            .iter()
            .find(|t| t.stream_index == index)
            .ok_or_else(|| unsupported("a selected ISO track is not readable"))?;
        if track.kind != TrackKind::Audio {
            continue;
        }
        let _ = iso_mapping(&track.description)?;
    }
    Ok(())
}

fn copied_matroska_audio<S: Source>(source: &mut S, streams: &[usize]) -> Result<(), Error> {
    let segment = coreav_mkv::probe(
        source,
        &coreav_mkv::Limits::default(),
        &coreav_mkv::Allowlist::any(),
    )?;
    for &index in streams {
        let track = segment
            .tracks
            .iter()
            .find(|t| t.stream_index == index)
            .ok_or_else(|| unsupported("a selected Matroska track is not readable"))?;
        let Some(audio) = &track.audio else {
            continue;
        };
        matroska_audio_rate(audio, true)?;
        let _ = config::codec_id(track)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use coreav_isobmff::SliceSource;

    #[test]
    fn a_last_packet_is_one_frame_only_if_it_ends_with_it() {
        let held = |codec, bytes: &[u8]| {
            let stored = Stored {
                packet: Packet {
                    track: 0,
                    pts_ns: 0,
                    duration_ns: None,
                    size: bytes.len() as u64,
                    keyframe: true,
                    invisible: false,
                    discard_padding_ns: None,
                },
                dts_ns: 0,
                offset: 0,
            };
            last_frame(codec, &stored, &mut SliceSource::new(bytes)).unwrap()
        };
        let sized = |head: &[u8], size: usize| {
            let mut frame = head.to_vec();
            frame.resize(size, 0);
            frame
        };
        // 48 kHz at 32 kbit/s in stereo; 44.1 kHz at 128 kbit/s; MPEG-2 at
        // 22.05 kHz and 64 kbit/s.
        let ac3 = sized(&[0x0B, 0x77, 0, 0, 0, 0x40, 0x40], 128);
        let mp3 = sized(&[0xFF, 0xFB, 0x90, 0], 417);
        let half = sized(&[0xFF, 0xF3, 0x80, 0], 208);
        for (codec, frame, samples, rate) in [
            (Codec::Ac3, &ac3, 1536, 48_000),
            (Codec::Mp3, &mp3, 1152, 44_100),
            (Codec::Mp3, &half, 576, 22_050),
        ] {
            assert_eq!(held(codec, frame), Some((samples, rate)));
            assert_eq!(held(codec, &frame.repeat(2)), None);
            assert_eq!(held(codec, &frame[1..]), None);
            assert_eq!(held(codec, &frame[..frame.len() - 1]), None);
            assert_eq!(held(codec, &sized(frame, (1 << 16) + 1)), None);
        }
        assert_eq!(held(Codec::Aac, &ac3), None);
        // E-AC-3 at 48 kHz in stereo: six blocks, the same in a dependent
        // substream, and three blocks.
        let eac3 = sized(&[0x0B, 0x77, 0, 63, 0x34, 0x80], 128);
        let dependent = sized(&[0x0B, 0x77, 0x40, 63, 0x34, 0x80], 128);
        let half = sized(&[0x0B, 0x77, 0, 63, 0x24, 0x80], 128);
        assert_eq!(held(Codec::Eac3, &eac3), Some((1536, 48_000)));
        let both = [&eac3[..], &dependent].concat();
        assert_eq!(held(Codec::Eac3, &both), Some((1536, 48_000)));
        let programs = [&eac3[..], &sized(&[0x0B, 0x77, 0x08, 63, 0x34, 0x80], 128)].concat();
        assert_eq!(held(Codec::Eac3, &programs), None);
        assert_eq!(held(Codec::Eac3, &half.repeat(2)), None);
        assert_eq!(held(Codec::Eac3, &half), None);
    }
}
