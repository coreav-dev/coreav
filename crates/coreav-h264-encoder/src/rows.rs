#![forbid(unsafe_code)]

use super::*;
use crate::lookahead::Brightness;
use std::sync::OnceLock;

struct Neighbours<'a> {
    left: Option<&'a Candidate>,
    top: Option<&'a Candidate>,
    top_left: Option<&'a Candidate>,
    top_right: Option<&'a Candidate>,
}

impl<'a> Neighbours<'a> {
    fn at(table: &'a [OnceLock<Slot>], address: usize, width: usize) -> Result<Self> {
        let (x, y) = (address % width, address / width);
        let read = |at: usize| -> Result<&'a Candidate> {
            Ok(table
                .get(at)
                .and_then(OnceLock::get)
                .ok_or(Error::Internal)?)
        };
        Ok(Self {
            left: if x != 0 {
                Some(read(address - 1)?)
            } else {
                None
            },
            top: if y != 0 {
                Some(read(address - width)?)
            } else {
                None
            },
            top_left: if x != 0 && y != 0 {
                Some(read(address - width - 1)?)
            } else {
                None
            },
            top_right: if y != 0 && x + 1 < width {
                Some(read(address - width + 1)?)
            } else {
                None
            },
        })
    }

    #[inline(always)]
    fn tiles(
        &self,
        source: Plane<'_>,
        mx: usize,
        my: usize,
        component: usize,
        base: &mut Tile,
        input: &mut Tile,
    ) -> Result<()> {
        let n = if component == 0 { 16 } else { 8 };
        let tile = |candidate: &'a Candidate| -> Result<&'a Tile> {
            if component == 0 {
                Ok(&candidate.luma.tile)
            } else {
                candidate
                    .chroma
                    .tiles
                    .get(component - 1)
                    .ok_or(Error::Internal)
            }
        };
        if let Some(top) = self.top {
            let top = tile(top)?;
            let at = Tile::at(0, n - 1);
            base.0
                .get_mut(ORIGIN - STRIDE..ORIGIN - STRIDE + n)
                .ok_or(Error::Internal)?
                .copy_from_slice(top.0.get(at..at + n).ok_or(Error::Internal)?);
        }
        if let Some(top_right) = self.top_right {
            let top_right = tile(top_right)?;
            let at = Tile::at(0, n - 1);
            base.0
                .get_mut(ORIGIN - STRIDE + n..ORIGIN - STRIDE + 2 * n)
                .ok_or(Error::Internal)?
                .copy_from_slice(top_right.0.get(at..at + n).ok_or(Error::Internal)?);
        }
        if let Some(left) = self.left {
            let left = tile(left)?;
            for y in 0..n {
                *base
                    .0
                    .get_mut(ORIGIN - 1 + y * STRIDE)
                    .ok_or(Error::Internal)? =
                    *left.0.get(Tile::at(n - 1, y)).ok_or(Error::Internal)?;
            }
        }
        if let Some(top_left) = self.top_left {
            *base.0.get_mut(ORIGIN - STRIDE - 1).ok_or(Error::Internal)? = *tile(top_left)?
                .0
                .get(Tile::at(n - 1, n - 1))
                .ok_or(Error::Internal)?;
        }
        for y in 0..n {
            let at = Tile::at(0, y);
            source.copy_row(
                input.0.get_mut(at..at + n).ok_or(Error::Internal)?,
                mx * n,
                my * n + y,
            )?;
        }
        Ok(())
    }

    fn context(&self, slice: syntax::Slice) -> MbContext<'a> {
        MbContext {
            left: self.left.map(|c| &c.state),
            top: self.top.map(|c| &c.state),
            p_slice: !slice.idr,
            b_slice: slice.b,
            active: slice.active,
        }
    }
}

pub(super) fn context(
    table: &[OnceLock<Slot>],
    address: usize,
    width: usize,
    slice: syntax::Slice,
) -> Result<MbContext<'_>> {
    Ok(Neighbours::at(table, address, width)?.context(slice))
}

/// The reference pictures and co-located motion a picture is decided with.
#[derive(Clone, Copy)]
pub(super) struct Sources<'a> {
    pub(super) refs: inter::Refs<'a>,
    /// The motion of the last reference picture in decoding order: the
    /// co-located macroblocks of a B picture's direct prediction, and
    /// search seeds in a P picture.
    pub(super) colocated: &'a [MotionMb],
    /// Search seeds of a B picture: in each macroblock, the vector of each
    /// list from its quarter-resolution search.
    pub(super) hints: &'a [MotionMb],
    /// The distance in output order from each list 0 picture.
    pub(super) distances: [u32; crate::api::REFERENCES],
}

/// Decides the macroblocks of independent pictures, each from its source
/// picture, slice and reference pictures, with rows of different pictures
/// running at the same time. `consume` and `prepare` receive a picture's
/// index in `pictures`. Returns the decisions of the pictures before the
/// first that failed, and that picture's failure.
pub(super) fn decide(
    e: &Encoder,
    pictures: &[(Picture<'_>, syntax::Slice, Sources<'_>)],
    consume: impl FnMut(usize, usize, &[OnceLock<Slot>]) -> Result<()>,
    prepare: impl Fn(usize, &[OnceLock<Slot>]) -> Result<()> + Sync,
) -> (Vec<Vec<OnceLock<Slot>>>, Result<()>) {
    let width = e.coded_width / 16;
    #[cfg(test)]
    let refused = crate::tests::REFUSED_B_ORDER.get();
    crate::wavefront::fill(
        width,
        e.coded_height / 16,
        pictures.len(),
        e.threads,
        |workspace: &mut Workspace, picture, address, table| {
            let &(input, slice, sources) = pictures.get(picture).ok_or(Error::Internal)?;
            #[cfg(test)]
            if address == 0 && slice.b && Some(slice.order) == refused {
                return Err(Error::Allocation);
            }
            let (mx, my) = (address % width, address / width);
            let neighbours = Neighbours::at(table, address, width)?;
            let border = Border {
                left: neighbours.left.map(|c| &c.state.motion),
                top: neighbours.top.map(|c| &c.state.motion),
                top_left: neighbours.top_left.map(|c| &c.state.motion),
                top_right: neighbours.top_right.map(|c| &c.state.motion),
                list: 0,
            };
            let mut base = Tile::empty();
            let mut source = Tile::empty();
            let mut cbases = [Tile::empty(), Tile::empty()];
            let mut csources = [Tile::empty(), Tile::empty()];
            neighbours.tiles(input.y, mx, my, 0, &mut base, &mut source)?;
            for (c, ((base, source), plane)) in cbases
                .iter_mut()
                .zip(&mut csources)
                .zip([input.cb, input.cr])
                .enumerate()
            {
                neighbours.tiles(plane, mx, my, c + 1, base, source)?;
            }
            let context = neighbours.context(slice);
            let Workspace {
                slots,
                motions,
                prediction,
                scratch,
                contexts,
                initial,
            } = workspace;
            if mx == 0 {
                *contexts = None;
            }
            let row_contexts = match contexts {
                Some(contexts) => contexts,
                None => {
                    let key = (slice.qp, usize::from(!slice.idr));
                    let start = match initial {
                        Some((cached, start)) if *cached == key => start,
                        _ => &initial.insert((key, cabac::Contexts::new(key.0, key.1)?)).1,
                    };
                    contexts.insert(start.clone())
                }
            };
            let decision = Decision {
                source: &source,
                csources: &csources,
                context,
                contexts: row_contexts,
                qp: slice.qp,
                compact: slice.compact,
                shifted: slice.brightness == Brightness::Shifted && !slice.compact,
                #[cfg(test)]
                pending_skip: 0,
            };
            let previous = neighbours
                .left
                .and_then(|c| c.inter.as_ref())
                .map_or(0, |i| i.vectors() as u8);
            let previous = motion::row_previous(previous, mx == 0, mx + 1 == width);
            if slots.is_none() {
                *slots = Some(Slots::new(&e.spare_decisions)?);
            }
            let slots = slots.as_mut().ok_or(Error::Internal)?;
            slots.clear();
            let mut refusal = Error::Coefficient;
            let scope = if slice.idr {
                IntraScope::Exhaustive
            } else {
                let search = inter::Search {
                    lists: sources.refs,
                    index: 0,
                    distances: sources.distances,
                    list: 0,
                    decision: &decision,
                    border,
                    mx,
                    my,
                    previous,
                    colocated: sources.colocated.get(address),
                    hint: sources.hints.get(address),
                };
                let scope = if slice.b {
                    search.b_candidates(slots, motions, &mut refusal)?
                } else {
                    search.candidates(slots, motions, &mut refusal)?
                };
                if slice.brightness != Brightness::Same {
                    scope.unlimited()
                } else {
                    scope
                }
            };
            let available = intra_availability(border);
            decision.intra(slots, &base, &cbases, available, scope, &mut refusal)?;
            let candidate = slots.best_mut().ok_or(refusal)?;
            let refined = candidate.refinable();
            if refined {
                prediction.reset(candidate, &base, &cbases, available, sources.refs, (mx, my))?;
                if eight::before() {
                    decision.eight(candidate, prediction.predicted())?;
                }
                decision.refine_levels(candidate, prediction, scratch)?;
                if !eight::before() {
                    decision.eight(candidate, prediction.predicted())?;
                }
            }
            let inter = candidate.inter.as_ref();
            if !inter.is_some_and(|i| i.skip) {
                if !refined {
                    candidate.state.counts = Residuals::new(
                        &candidate.luma,
                        &candidate.chroma,
                        inter.is_none() && candidate.luma.mode.is_some(),
                    )?
                    .counts();
                }
                #[cfg(test)]
                assert_eq!(
                    Residuals::new(
                        &candidate.luma,
                        &candidate.chroma,
                        inter.is_none() && candidate.luma.mode.is_some(),
                    )
                    .map(|residuals| residuals.counts()),
                    Ok(candidate.state.counts)
                );
                row_contexts.residual().macroblock(
                    &candidate.luma,
                    &candidate.chroma,
                    inter,
                    context.cabac(),
                    context,
                    candidate.state.cabac.patterns(),
                )?;
            }
            if e.settings.deblocking == Deblocking::Enabled {
                candidate.nonzero =
                    deblock::nonzero(candidate.state.counts.first().ok_or(Error::Internal)?);
                if candidate.luma.eight {
                    for (b, mask) in [0x0033u16, 0x00cc, 0x3300, 0xcc00].into_iter().enumerate() {
                        if candidate.state.cabac.patterns().0 >> b & 1 != 0 {
                            candidate.nonzero |= mask;
                        }
                    }
                }
                candidate.edges = deblock::strengths(
                    candidate.deblocking_side(),
                    neighbours.left.map(Candidate::deblocking_side),
                    neighbours.top.map(Candidate::deblocking_side),
                );
                if candidate.luma.eight {
                    for words in &mut candidate.edges {
                        words[1] = 0;
                        words[3] = 0;
                    }
                }
            }
            let decided = slots
                .publish(e.spare_decisions.take()?)
                .ok_or(Error::Internal)?;
            table
                .get(address)
                .ok_or(Error::Internal)?
                .set(decided)
                .map_err(|_| Error::Internal)
        },
        consume,
        prepare,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::unwrap_used, clippy::indexing_slicing)]
    fn unavailable_wavefront_neighbours_are_refused_before_border_reads() {
        let settings = crate::Settings {
            frame_rate: Default::default(),
            sample_aspect_ratio: Default::default(),
            width: 64,
            height: 48,
            rate_mode: crate::RateMode::FixedQp(28),
            deblocking: crate::Deblocking::Disabled,
            gop: crate::Gop::AllIntra,
            colour: crate::Colour {
                full_range: false,
                primaries: 1,
                transfer: 1,
                matrix: 1,
                chroma_location: 0,
            },
        };
        let encoder = Encoder::with_threads(settings, crate::Limits::default(), 3).unwrap();
        let y = [128; 64 * 48];
        let chroma = [128; 32 * 24];
        let picture = Picture {
            y: Plane::new(&y, 64, 64, 48).unwrap(),
            cb: Plane::new(&chroma, 32, 32, 24).unwrap(),
            cr: Plane::new(&chroma, 32, 32, 24).unwrap(),
        };
        let mut tables = decide(
            &encoder,
            &[(
                picture,
                syntax::Slice {
                    idr: true,
                    b: false,
                    reference: true,
                    release: false,
                    keep: None,
                    dropped: None,
                    forget: false,
                    active: [0; 2],
                    order: 0,
                    id: 0,
                    frame_num: 0,
                    qp: 28,
                    compact: false,
                    brightness: Default::default(),
                },
                Sources {
                    refs: [&[], &[]],
                    distances: [1; crate::api::REFERENCES],
                    colocated: &[],
                    hints: &[],
                },
            )],
            |_, _, _| Ok(()),
            |_, _| Ok(()),
        );
        tables.1.unwrap();
        let table = &mut tables.0[0];
        let address = 5;
        assert!(Neighbours::at(table, address, 4).is_ok());
        for dependency in [4, 1, 0, 2] {
            let candidate = table[dependency].take().unwrap();
            assert!(matches!(
                Neighbours::at(table, address, 4),
                Err(Error::Internal)
            ));
            assert!(table[dependency].set(candidate).is_ok());
            assert!(Neighbours::at(table, address, 4).is_ok());
        }
    }

    #[test]
    fn retained_decisions_fit_the_bounded_picture_workspace() {
        let slot_bytes = std::mem::size_of::<OnceLock<Slot>>() + std::mem::size_of::<Candidate>();
        let max_macroblocks = 1920 * 1088 / 256;
        assert!(slot_bytes * max_macroblocks <= 64 * 1024 * 1024);
        println!(
            "decision slot: {slot_bytes} bytes, maximum table: {} bytes",
            slot_bytes * max_macroblocks
        );
    }
}
