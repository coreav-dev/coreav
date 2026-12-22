#!/usr/bin/env python3
"""AV1 milestone 1 to 5 gates (docs/design/av1-decoder.md, "Gate G1" to
"Gate G4" and "Gate G5a"): every syntax element CoreAV's OBU reader reads,
every frame header's sizes and every frame a stream shows, compared with
the pinned oracle; the tiles of every frame, decoded through their exit
process; and the samples of every frame they reconstruct and filter,
compared with the oracle's frame MD5s.

    av1_headers.py fetch --out DIR
    av1_headers.py generate --oracle-bin DIR --out DIR
    av1_headers.py oracle --oracle-bin DIR --out DIR STREAM...
    av1_headers.py compare --native BIN --oracle-out DIR --out FILE STREAM...

`fetch` downloads the published test vectors of
crates/coreav-av1/tests/data/vectors.json with their MD5 lists, keeping
files already there, and checks each against the manifest's SHA-256.
`generate` encodes the registered recipes (RECIPES) with the oracle's AV1
encoder. `oracle` records, for each stream, the oracle's `trace_headers`
log, its `ffprobe -show_frames` list and its `framemd5` list. `compare`
runs the native example (`crates/coreav-av1/examples/headers.rs`) on each
stream and compares; it writes a JSON summary and exits 1 when any stream
differs, a frame's tiles are not decoded, or no tile is decoded, and with
--require-pictures when no frame's samples were compared. Each output frame
whose samples the native decoder gives out must have the oracle's MD5, and
every intra frame decoded must have final samples; an inter frame may be
unpredicted when it uses a prediction tool the decoder does not apply yet.
In the streams whose every frame must be compared (REQUIRED_PREFIXES: the
recipes named so and the random streams of the coreav-av1 test
`write_random_streams`), every frame decoded must have final samples, every
output frame must have the oracle's MD5, and at least one frame must be
compared; the oracle's trace of each such recipe must show what the recipe
is for (WITNESSES), such as a loop filter level other than 0. Output frames
whose samples are not compared are counted and listed by stream, output and
reason. Python standard library only.
"""

import argparse
import fnmatch
import hashlib
import json
import pathlib
import re
import subprocess
import sys
import time
import urllib.request

ROOT = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'scripts'))
import oracle_pin  # noqa: E402
from oracle_audio import INPUT_ARGS as AUDIO_DECODE_INPUT  # noqa: E402

TIMEOUT = 600
MANIFEST = ROOT / 'crates' / 'coreav-av1' / 'tests' / 'data' / 'vectors.json'

SOURCE = ('-f', 'lavfi', '-i', 'testsrc2=size=352x288:rate=25', '-frames:v', '10')
WIDE = ('-f', 'lavfi', '-i', 'testsrc2=size=1280x720:rate=25', '-frames:v', '6')
SVT = ('-c:v', 'libsvtav1', '-preset', '10')
SMALL = ('-f', 'lavfi', '-i', 'testsrc2=size=176x144:rate=25', '-frames:v', '6')
AOM = ('-c:v', 'libaom-av1', '-cpu-used', '6')
# Sources and settings of the streams whose in-loop filters are off, every
# frame a key frame unless the recipe's name says inter.
FRACTAL = ('-f', 'lavfi', '-i', 'mandelbrot=size=352x288:rate=25', '-frames:v', '4')
NOISY = ('-f', 'lavfi', '-i', 'testsrc2=size=352x288:rate=25', '-vf', 'noise=alls=30:allf=t', '-frames:v', '4')
INTRA_OFF = 'enable-dlf=0:enable-cdef=0:enable-restoration=0:keyint=1:scm=0'
SMALL_NOISY = ('-f', 'lavfi', '-i', 'testsrc2=size=176x144:rate=25', '-vf', 'noise=alls=30:allf=t', '-frames:v', '3')
# Sources with less noise, on which the encoders choose loop filter levels
# above 0.
GRAINY = ('-f', 'lavfi', '-i', 'testsrc2=size=352x288:rate=25', '-vf', 'noise=alls=6:allf=t', '-frames:v', '4')
SMALL_GRAINY = ('-f', 'lavfi', '-i', 'testsrc2=size=176x144:rate=25', '-vf', 'noise=alls=6:allf=t', '-frames:v', '3')
AOM_INTRA_OFF = ('-g', '1', '-aom-params', 'loopfilter-control=0:enable-cdef=0:enable-restoration=0')
SCREEN_OFF = 'enable-dlf=0:enable-cdef=0:enable-restoration=0:keyint=1:scm=1'
AOM_SCREEN_OFF = ('-g', '1', '-aom-params', 'loopfilter-control=0:enable-cdef=0:enable-restoration=0:'
                  'tune-content=screen:enable-palette=1:enable-intrabc=1')
# Settings of the streams whose intra frames are deblocked and filtered by
# CDEF but not restored, every frame a key frame.
INTRA = 'enable-restoration=0:keyint=1:scm=0'
AOM_INTRA = ('-g', '1', '-aom-params', 'enable-restoration=0')
# The same with loop restoration on.
INTRA_LR = 'enable-restoration=1:keyint=1:scm=0'
# Key frames whose film grain libaom estimates from the source's noise, and
# a short source for its fixed film grain test parameters.
AOM_GRAIN = ('-g', '1', '-aom-params', 'denoise-noise-level=25')
TINY = ('-f', 'lavfi', '-i', 'testsrc2=size=176x144:rate=25', '-frames:v', '2')
# Inter frames that predict each block from one reference frame by
# translation only: no lookahead, so every reference precedes the frame, and
# no compound, inter-intra, OBMC, warped or global motion prediction.
MOVING = ('-f', 'lavfi', '-i', 'testsrc2=size=176x144:rate=25', '-vf', 'noise=alls=8:allf=t', '-frames:v', '12')
SINGLE_REF_TOOLS = ('enable-obmc=0:enable-warped-motion=0:enable-global-motion=0:enable-onesided-comp=0:'
                    'enable-interintra-comp=0:enable-masked-comp=0:enable-dist-wtd-comp=0:enable-diff-wtd-comp=0:'
                    'enable-interinter-wedge=0:enable-interintra-wedge=0:enable-smooth-interintra=0')
SINGLE_REF = 'loopfilter-control=0:enable-cdef=0:enable-restoration=0:' + SINGLE_REF_TOOLS
AOM_SINGLE_REF = ('-lag-in-frames', '0', '-aom-params', SINGLE_REF)
# The same with deblocking and CDEF on, and with loop restoration, which the
# encoder searches for only at its slower speeds.
FILTERED_SINGLE_REF = ('-crf', '45', '-lag-in-frames', '0', '-aom-params', SINGLE_REF_TOOLS)
# libaom with every compound and inter-intra tool and a lookahead, so frames
# predict from references before and after them and skip mode is on, and
# with the tools of a later pull request (OBMC, warped and global motion)
# off.
COMPOUND_TOOLS = 'enable-obmc=0:enable-warped-motion=0:enable-global-motion=0'
AOM_COMPOUND = ('-cpu-used', '1', '-aom-params', 'loopfilter-control=0:enable-cdef=0:enable-restoration=0:' + COMPOUND_TOOLS)
FILTERED_COMPOUND = ('-cpu-used', '1', '-crf', '45', '-aom-params', COMPOUND_TOOLS)
FILTERED_SINGLE_REF_LR = ('-crf', '45', '-lag-in-frames', '0', '-aom-params', SINGLE_REF_TOOLS + ':enable-restoration=1')

# Each recipe reaches syntax the published test vectors use rarely or not
# at all. A recipe that fails to encode fails the gate.
RECIPES = {
    'random-access': SOURCE + SVT,
    '10-bit': SOURCE + ('-pix_fmt', 'yuv420p10le') + SVT,
    'tiles': WIDE + SVT + ('-svtav1-params', 'tile-columns=2:tile-rows=1'),
    'film-grain': SOURCE + SVT + ('-svtav1-params', 'film-grain=10'),
    'superres': SOURCE + SVT + ('-svtav1-params', 'superres-mode=1:superres-kf-denom=12'),
    'resize': SOURCE + SVT + ('-svtav1-params', 'resize-mode=1:resize-denom=12'),
    'dynamic-resize': SOURCE + SVT + ('-svtav1-params', 'resize-mode=4'),
    'screen-content': SOURCE + ('-c:v', 'libsvtav1', '-preset', '8', '-svtav1-params', 'scm=1'),
    'quantizer-matrices': SOURCE + SVT + ('-svtav1-params', 'enable-qm=1'),
    'lossless': SOURCE + SVT + ('-svtav1-params', 'lossless=1'),
    'low-delay': SOURCE + SVT + ('-svtav1-params', 'pred-struct=1'),
    'switch-frames': SOURCE + SVT + ('-svtav1-params', 'sframe-dist=4:sframe-mode=1:pred-struct=1'),
    'svt-inter-filters-off': SOURCE + SVT + ('-svtav1-params', 'enable-dlf=0:enable-cdef=0:enable-restoration=0'),
    'overlays': SOURCE + ('-c:v', 'libsvtav1', '-preset', '8', '-svtav1-params', 'enable-overlays=1'),
    'hdr-metadata': SOURCE + ('-pix_fmt', 'yuv420p10le') + SVT + (
        '-svtav1-params',
        'color-primaries=9:transfer-characteristics=16:matrix-coefficients=9:'
        'mastering-display=G(0.2650,0.6900)B(0.1500,0.0600)R(0.6800,0.3200)'
        'WP(0.3127,0.3290)L(1000.0,0.0001):content-light=1000,400'),
    'still-picture': ('-f', 'lavfi', '-i', 'testsrc2=size=352x288', '-frames:v', '1') + SVT + (
        '-svtav1-params', 'avif=1'),
    'loop-restoration': SOURCE + ('-c:v', 'libsvtav1', '-preset', '4', '-svtav1-params',
                                  'enable-restoration=1'),
    'intra-refresh': SOURCE + SVT + ('-svtav1-params', 'irefresh-type=1:keyint=5'),
    '444': SMALL + ('-pix_fmt', 'yuv444p') + AOM,
    'gbr': SMALL + ('-pix_fmt', 'gbrp') + AOM,
    '422-10-bit': SMALL + ('-pix_fmt', 'yuv422p10le') + AOM,
    '12-bit': SMALL + ('-pix_fmt', 'yuv420p12le') + AOM,
    'monochrome': SMALL + ('-pix_fmt', 'gray') + AOM,
    'error-resilient': SMALL + AOM + ('-aom-params', 'error-resilient=1:frame-parallel=1'),
    'palette-intrabc': SMALL + AOM + ('-aom-params', 'tune-content=screen:enable-palette=1:enable-intrabc=1',
                                      '-g', '1'),
    'reference-scaling': SMALL + AOM + ('-aom-params', 'resize-mode=3'),
    'no-order-hint': SMALL + AOM + ('-aom-params', 'reduced-tx-type-set=1:enable-order-hint=0'),
    'segmentation': SMALL + AOM + ('-aom-params', 'aq-mode=1'),
    'delta-lf': SMALL + AOM + ('-aom-params', 'delta-lf-mode=1:cdf-update-mode=0'),
    'filters-off-intra': SOURCE + SVT + ('-svtav1-params', INTRA_OFF),
    'filters-off-preset-2': FRACTAL + ('-c:v', 'libsvtav1', '-preset', '2', '-svtav1-params', INTRA_OFF),
    'filters-off-preset-5': NOISY + ('-c:v', 'libsvtav1', '-preset', '5', '-svtav1-params', INTRA_OFF),
    'filters-off-crf-5': FRACTAL + SVT + ('-crf', '5', '-svtav1-params', INTRA_OFF),
    'filters-off-crf-63': FRACTAL + SVT + ('-crf', '63', '-svtav1-params', INTRA_OFF),
    'filters-off-10-bit': NOISY + ('-pix_fmt', 'yuv420p10le', '-c:v', 'libsvtav1', '-preset', '3', '-crf', '20',
                                   '-svtav1-params', INTRA_OFF),
    'filters-off-quantizer-matrices': FRACTAL + SVT + (
        '-svtav1-params', INTRA_OFF + ':enable-qm=1:qm-min=0:qm-max=15'),
    'filters-off-lossless': NOISY + SVT + ('-svtav1-params', 'lossless=1:keyint=1:scm=0'),
    'filters-off-superblock-128': GRAINY + AOM + ('-crf', '40', '-g', '1', '-aom-params',
                                                 'sb-size=128:loopfilter-control=0:enable-cdef=0:enable-restoration=0'),
    'filters-off-tiles': ('-f', 'lavfi', '-i', 'mandelbrot=size=1280x720:rate=25', '-frames:v', '2') + SVT + (
        '-svtav1-params', INTRA_OFF + ':tile-columns=2:tile-rows=2'),
    'filters-off-odd-size': ('-f', 'lavfi', '-i', 'mandelbrot=size=342x270:rate=25', '-frames:v', '3') + SVT + (
        '-svtav1-params', INTRA_OFF),
    'filters-off-tiny': ('-f', 'lavfi', '-i', 'testsrc2=size=66x34:rate=25', '-frames:v', '3') + SVT + (
        '-svtav1-params', INTRA_OFF),
    'filters-off-delta-q': NOISY + SVT + ('-svtav1-params', INTRA_OFF + ':aq-mode=1'),
    'filters-off-aom': SMALL_NOISY + ('-c:v', 'libaom-av1', '-cpu-used', '2') + AOM_INTRA_OFF,
    'filters-off-444': SMALL_NOISY + ('-pix_fmt', 'yuv444p') + AOM + AOM_INTRA_OFF,
    'filters-off-gbr': SMALL_NOISY + ('-pix_fmt', 'gbrp') + AOM + AOM_INTRA_OFF,
    'filters-off-422-10-bit': SMALL_NOISY + ('-pix_fmt', 'yuv422p10le') + AOM + AOM_INTRA_OFF,
    'filters-off-12-bit': SMALL_NOISY + ('-pix_fmt', 'yuv420p12le') + AOM + AOM_INTRA_OFF,
    'filters-off-monochrome': SMALL_NOISY + ('-pix_fmt', 'gray') + AOM + AOM_INTRA_OFF,
    'filters-off-screen-content': SOURCE + ('-c:v', 'libsvtav1', '-preset', '4', '-svtav1-params', SCREEN_OFF),
    'filters-off-screen-content-palette': SOURCE + ('-c:v', 'libsvtav1', '-preset', '8', '-svtav1-params',
                                                    SCREEN_OFF),
    'filters-off-screen-content-10-bit': SMALL + ('-pix_fmt', 'yuv420p10le', '-c:v', 'libsvtav1', '-preset', '4',
                                                  '-svtav1-params', SCREEN_OFF),
    'filters-off-palette-intrabc': SMALL + AOM + AOM_SCREEN_OFF,
    'filters-off-palette-intrabc-444': SMALL + ('-pix_fmt', 'yuv444p') + AOM + AOM_SCREEN_OFF,
    'filtered-deblock-cdef': SOURCE + SVT + ('-svtav1-params', INTRA),
    'filtered-preset-2': FRACTAL + ('-c:v', 'libsvtav1', '-preset', '2', '-svtav1-params', INTRA),
    'filtered-preset-5': GRAINY + ('-c:v', 'libsvtav1', '-preset', '5', '-svtav1-params', INTRA),
    'filtered-crf-45': FRACTAL + SVT + ('-crf', '45', '-svtav1-params', INTRA),
    'filtered-crf-63': SOURCE + SVT + ('-crf', '63', '-svtav1-params', INTRA),
    'filtered-sharpness': SOURCE + SVT + ('-crf', '50', '-svtav1-params', INTRA + ':sharpness=7'),
    'filtered-10-bit': FRACTAL + ('-pix_fmt', 'yuv420p10le', '-c:v', 'libsvtav1', '-preset', '3', '-crf', '40',
                               '-svtav1-params', INTRA),
    'filtered-superblock-128': GRAINY + AOM + ('-crf', '40', '-g', '1', '-aom-params',
                                              'sb-size=128:enable-restoration=0'),
    'filtered-tiles': ('-f', 'lavfi', '-i', 'mandelbrot=size=1280x720:rate=25', '-frames:v', '2') + SVT + (
        '-crf', '50', '-svtav1-params', INTRA + ':tile-columns=2:tile-rows=2'),
    'filtered-odd-size': ('-f', 'lavfi', '-i', 'mandelbrot=size=342x270:rate=25', '-frames:v', '3') + SVT + (
        '-crf', '50', '-svtav1-params', INTRA),
    'filtered-tiny': ('-f', 'lavfi', '-i', 'testsrc2=size=66x34:rate=25', '-frames:v', '3') + SVT + (
        '-svtav1-params', INTRA),
    'filtered-delta-q': NOISY + SVT + ('-svtav1-params', INTRA + ':aq-mode=1'),
    'filtered-aom': SMALL_NOISY + ('-c:v', 'libaom-av1', '-cpu-used', '2', '-crf', '50') + AOM_INTRA,
    'filtered-delta-lf': SMALL_GRAINY + AOM + ('-crf', '40', '-g', '1', '-aom-params',
                                            'enable-restoration=0:deltaq-mode=2:delta-lf-mode=1'),
    'filtered-segmentation': SMALL_GRAINY + AOM + ('-crf', '40', '-g', '1', '-aom-params',
                                                'enable-restoration=0:aq-mode=1'),
    'filtered-444': SMALL_NOISY + ('-pix_fmt', 'yuv444p') + AOM + ('-crf', '50') + AOM_INTRA,
    'filtered-gbr': SMALL_GRAINY + ('-pix_fmt', 'gbrp') + AOM + ('-crf', '50') + AOM_INTRA,
    'filtered-422-10-bit': SMALL_NOISY + ('-pix_fmt', 'yuv422p10le') + AOM + ('-crf', '50') + AOM_INTRA,
    'filtered-12-bit': SMALL_NOISY + ('-pix_fmt', 'yuv420p12le') + AOM + ('-crf', '50') + AOM_INTRA,
    'filtered-monochrome': SMALL_NOISY + ('-pix_fmt', 'gray') + AOM + ('-crf', '50') + AOM_INTRA,
    'filtered-restoration': GRAINY + ('-c:v', 'libsvtav1', '-preset', '4', '-svtav1-params', INTRA_LR),
    'filtered-restoration-preset-2': FRACTAL + ('-c:v', 'libsvtav1', '-preset', '2', '-svtav1-params', INTRA_LR),
    'filtered-restoration-10-bit': GRAINY + ('-pix_fmt', 'yuv420p10le', '-c:v', 'libsvtav1', '-preset', '3',
                                            '-crf', '40', '-svtav1-params', INTRA_LR),
    'filtered-superres': GRAINY + SVT + ('-svtav1-params', INTRA + ':superres-mode=1:superres-kf-denom=12'),
    'filtered-superres-restoration': GRAINY + ('-c:v', 'libsvtav1', '-preset', '4', '-svtav1-params',
                                              INTRA_LR + ':superres-mode=1:superres-kf-denom=12'),
    'filtered-superres-denominator-16': GRAINY + SVT + ('-svtav1-params',
                                                       INTRA + ':superres-mode=1:superres-kf-denom=16'),
    'filtered-superres-wide': ('-f', 'lavfi', '-i', 'mandelbrot=size=1280x720:rate=25', '-frames:v', '2') + (
        '-c:v', 'libsvtav1', '-preset', '6', '-crf', '50', '-svtav1-params',
        INTRA_LR + ':superres-mode=1:superres-kf-denom=9'),
    'filtered-film-grain': SOURCE + SVT + ('-svtav1-params', INTRA_LR + ':film-grain=10'),
    'filtered-film-grain-10-bit': GRAINY + ('-pix_fmt', 'yuv420p10le', '-c:v', 'libsvtav1', '-preset', '6',
                                           '-svtav1-params', INTRA_LR + ':film-grain=20'),
    'filtered-film-grain-444': SMALL_GRAINY + ('-pix_fmt', 'yuv444p') + AOM + ('-crf', '40') + AOM_GRAIN,
    'filtered-film-grain-12-bit': SMALL_GRAINY + ('-pix_fmt', 'yuv420p12le') + AOM + ('-crf', '40') + AOM_GRAIN,
    'filtered-film-grain-restricted': TINY + AOM + ('-g', '1', '-aom-params', 'film-grain-test=1'),
    'filtered-film-grain-luma-only': TINY + AOM + ('-g', '1', '-aom-params', 'film-grain-test=13'),
    'filtered-film-grain-from-luma': TINY + AOM + ('-g', '1', '-aom-params', 'film-grain-test=15'),
    'filtered-film-grain-scale-shift': TINY + AOM + ('-g', '1', '-aom-params', 'film-grain-test=16'),
    'filtered-inter-aom': MOVING + AOM + FILTERED_SINGLE_REF,
    'filtered-inter-aom-10-bit': MOVING + ('-pix_fmt', 'yuv420p10le') + AOM + FILTERED_SINGLE_REF,
    'filtered-inter-aom-restoration': MOVING + ('-c:v', 'libaom-av1', '-cpu-used', '2') + FILTERED_SINGLE_REF_LR,
    'filters-off-inter-aom': MOVING + AOM + AOM_SINGLE_REF,
    'filters-off-compound-aom': MOVING + AOM + AOM_COMPOUND,
    'filters-off-compound-aom-10-bit': MOVING + ('-pix_fmt', 'yuv420p10le') + AOM + AOM_COMPOUND,
    'filters-off-compound-aom-444': MOVING + ('-pix_fmt', 'yuv444p') + AOM + AOM_COMPOUND,
    'filtered-compound-aom': MOVING + AOM + FILTERED_COMPOUND,
    'filtered-compound-aom-12-bit': MOVING + ('-pix_fmt', 'yuv420p12le', '-profile:v', '2') + AOM + FILTERED_COMPOUND,
    'filters-off-inter-aom-10-bit': MOVING + ('-pix_fmt', 'yuv420p10le') + AOM + AOM_SINGLE_REF,
    'filters-off-inter-aom-444': MOVING + ('-pix_fmt', 'yuv444p') + AOM + AOM_SINGLE_REF,
    'filters-off-inter-aom-resize': MOVING + AOM + (
        '-lag-in-frames', '0', '-aom-params', SINGLE_REF + ':resize-mode=2'),
}
# The streams, by name, whose every frame must be final and every output
# frame equal to the oracle's: those whose in-loop filters are off and whose
# inter frames use only the prediction tools the decoder predicts (gates G3
# and G5a), and the intra streams that use only the in-loop filters the
# decoder applies (gate G4).
REQUIRED_PREFIXES = ('filters-off', 'filtered-')
REQUIRED = {name for name in RECIPES if name.startswith(REQUIRED_PREFIXES)}
# What the recipes whose names match each pattern must reach: groups of
# frame header elements, of each of which the oracle's trace must show one
# with a value other than 0.
WITNESSES = {
    'filtered-*': (('loop_filter_level[0]', 'loop_filter_level[1]'),),
    'filtered-delta-lf': (('delta_lf_present',),),
    'filtered-segmentation': (('segmentation_enabled',),),
    'filtered-restoration*': (('lr_type[0]', 'lr_type[1]', 'lr_type[2]'),),
    'filtered-superres*': (('use_superres',),),
    'filtered-superres-restoration': (('lr_type[0]', 'lr_type[1]', 'lr_type[2]'),),
    'filtered-superres-wide': (('lr_type[0]', 'lr_type[1]', 'lr_type[2]'),),
    'filtered-inter-aom-restoration': (('lr_type[0]', 'lr_type[1]', 'lr_type[2]'),),
    '*-compound-aom*': (('reference_select',), ('skip_mode_present',)),
    '*superblock-128': (('use_128x128_superblock',),),
    'filtered-film-grain*': (('apply_grain',),),
    'filtered-film-grain-restricted': (('clip_to_restricted_range',),),
    'filtered-film-grain-from-luma': (('chroma_scaling_from_luma',),),
    'filtered-film-grain-scale-shift': (('grain_scale_shift',),),
}

# Native names that the oracle's trace prints with a value of its own
# derivation, under the name given: only their position and bits are
# compared.
ALIASES = {
    'increment_tile_cols_log2': 'tile_cols_log2',
    'increment_tile_rows_log2': 'tile_rows_log2',
    'tx_mode_select': 'tx_mode',
    'lr_unit_shift': 'lr_unit_shift',
    'subexp_more_bits': 'subexp_more_bits',
}
# Native names that the oracle's trace spells otherwise, with the same value.
RENAMED = {
    'tile_size_bytes_minus_1': 'tile_size_bytes_minus1',
    'delta_frame_id_minus_1': 'delta_frame_id_minus1',
    'gold_frame_idx': 'golden_frame_idx',
}
# Native elements the oracle's trace does not print: the tile sizes, which
# it reads with the tile data.
UNTRACED = {'tile_size_minus_1'}
# Elements the specification reads one bit at a time and the oracle's trace
# prints as one element of all their bits.
JOINED = {'increment_tile_cols_log2', 'increment_tile_rows_log2', 'subexp_more_bits'}
# Elements the oracle's trace prints without their indices.
UNINDEXED = {'subexp_final_bits', 'subexp_more_bits', 'subexp_bits'}
# Elements the oracle's trace prints as the last bits of the element before.
FOLDED = {'lr_unit_extra_shift': 'lr_unit_shift'}

# The values of `frame_type` whose frames are intra frames (6.8.2).
KEY_FRAME = 0
INTRA_ONLY_FRAME = 2

TRACE_LINE = re.compile(r'^\[trace_headers @ 0x[0-9a-f]+\] (.*)$')
ELEMENT = re.compile(r'^(\d+)\s+(\S+)\s+([01]+)\s+=\s+(-?\d+)$')
FRAME = re.compile(r'^Frame \d+:\s+size (\d+)x(\d+)\s+upscaled (\d+)\s+render (\d+)x(\d+)\s+'
                   r'subsample (\d)x(\d)\s+bitdepth (\d+)\s+tiles (\d+)x(\d+)\.$')


def run(command):
    return subprocess.run(command, check=True, capture_output=True, timeout=TIMEOUT)


def oracle(directory):
    directory = pathlib.Path(directory)
    problems = list(oracle_pin.verify_bin(directory))
    if problems:
        raise SystemExit('; '.join(problems))
    return directory / 'ffmpeg', directory / 'ffprobe'


def sha256(path):
    return hashlib.sha256(pathlib.Path(path).read_bytes()).hexdigest()


def fetch(args):
    manifest = json.loads(MANIFEST.read_text())
    out = pathlib.Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    count = 0
    for vector in manifest['vectors']:
        for name, digest in ((vector['name'], vector['sha256']),
                             (vector['name'] + '.md5', vector['md5_sha256'])):
            path = out / name
            if not (path.exists() and sha256(path) == digest):
                for attempt in range(4):
                    try:
                        with urllib.request.urlopen(manifest['source'] + name, timeout=60) as response:
                            path.write_bytes(response.read())
                        break
                    except OSError:
                        if attempt == 3:
                            raise
                        time.sleep(5 * (attempt + 1))
            if sha256(path) != digest:
                raise SystemExit(f'{name}: SHA-256 differs from the manifest')
            count += 1
    print(f'{count} files match the manifest')


def generate(args):
    ffmpeg, _ = oracle(args.oracle_bin)
    out = pathlib.Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    names = {}
    for name, recipe in RECIPES.items():
        path = out / f'{name}.ivf'
        run([str(ffmpeg), '-hide_banner', '-nostdin', '-loglevel', 'error', '-y', *recipe,
             '-f', 'ivf', str(path)])
        digest = sha256(path)
        print(f'{name}: {digest}')
        names.setdefault(digest, []).append(name)
    same = [', '.join(group) for group in names.values() if len(group) > 1]
    if same:
        raise SystemExit(f'recipes that encode the same stream, so one of them reaches nothing of its own: '
                         f'{"; ".join(same)}')


def stream_key(stream):
    return sha256(stream)[:16]


def record_oracle(args):
    ffmpeg, ffprobe = oracle(args.oracle_bin)
    out = pathlib.Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    for stream in args.streams:
        key = stream_key(stream)
        trace = run([str(ffmpeg), '-hide_banner', '-nostdin', '-loglevel', 'debug', '-i', stream,
                     '-map', '0:v:0', '-c', 'copy', '-bsf:v', 'trace_headers', '-f', 'null', '-'])
        (out / f'{key}.trace').write_bytes(trace.stderr)
        frames = run([str(ffprobe), '-v', 'error', '-select_streams', 'v:0', '-show_entries',
                      'frame=width,height,pix_fmt', '-of', 'json', stream])
        (out / f'{key}.frames.json').write_bytes(frames.stdout)
        md5s = run([str(ffmpeg), '-hide_banner', '-nostdin', '-loglevel', 'error', *AUDIO_DECODE_INPUT, '-i', stream,
                    '-map', '0:v:0', '-fps_mode', 'passthrough', '-noautoscale', '-f', 'framemd5', '-'])
        (out / f'{key}.framemd5').write_bytes(md5s.stdout)
        if stream.endswith('.mkv'):
            # The native reader takes IVF; the packets are copied unchanged.
            run([str(ffmpeg), '-hide_banner', '-nostdin', '-loglevel', 'error', '-y', '-i', stream,
                 '-map', '0:v:0', '-c', 'copy', '-f', 'ivf', str(out / f'{key}.ivf')])


KEY_FRAME, INTRA_ONLY_FRAME = 0, 2
SHOWN_EXISTING = 'shown only by show_existing_frame'


def oracle_trace(text):
    """The elements and frame summaries of every packet, after the
    extradata the demuxer traces first, and the oracle's facts of each
    summarised frame: whether it is an intra frame (`FrameIsIntra`), from a
    `frame_type` of KEY_FRAME or INTRA_ONLY_FRAME or a reduced still picture
    header, which has no `frame_type` and only key frames; whether it is
    output, from `show_frame` or a reduced still picture header, which shows
    every frame, unless a later frame of its packet is shown: with spatial
    layers, the oracle outputs only the last frame a temporal unit shows
    (section 7.18.1 leaves the choice to the application); and
    SHOWN_EXISTING for a frame output only when a later
    `show_existing_frame` names the reference slot holding it (section
    7.20). A frame header copy, with no `frame_type` of its own, is the
    frame before it; a fact the headers do not give is None. Last, by
    packet, the frame the oracle outputs for the packet and whether it is
    output at its frame header (or by `show_existing_frame`)."""
    elements, frames, facts = [], [], []
    origins, key_frames, slots, last_shown = [], [], [None] * 8, {}
    packet = -1
    started = False
    frame_type = None
    reduced = False
    shown = None
    refresh = None
    existing = False
    for raw in text.splitlines():
        match = TRACE_LINE.match(raw)
        if not match:
            continue
        line = match.group(1).strip()
        if line.startswith('Packet:'):
            started = True
            packet += 1
            continue
        element = ELEMENT.match(line)
        if element:
            position, name, bits, value = element.groups()
            name = name.rsplit('.', 1)[-1]
            if name == 'reduced_still_picture_header':
                reduced = int(value) == 1
            elif name == 'frame_type':
                frame_type = int(value)
            elif name == 'show_frame':
                shown = int(value) == 1
            elif name == 'refresh_frame_flags':
                refresh = int(value)
            elif name == 'show_existing_frame':
                existing = started and int(value) == 1
            elif name == 'frame_to_show_map_idx' and existing and 0 <= int(value) < len(slots):
                origin = slots[int(value)]
                last_shown[packet] = (origin, False)
                if origin is not None and key_frames[origin]:
                    slots = [origin] * len(slots)
                existing = False
            if started:
                elements.append((int(position), name, bits, int(value)))
            continue
        if not started:
            continue
        frame = FRAME.match(line)
        if frame:
            # The oracle prints subsampling as the divisor and tiles as rows by columns.
            w, h, up, rw, rh, sx, sy, depth, rows, cols = (int(v) for v in frame.groups())
            frames.append((w, h, up, rw, rh, sx.bit_length() - 1, sy.bit_length() - 1, depth, cols, rows))
            if frame_type is not None or reduced:
                key = frame_type in (None, KEY_FRAME)
                intra = frame_type in (None, KEY_FRAME, INTRA_ONLY_FRAME)
                facts.append((intra, True if reduced else shown))
                origins.append(len(facts) - 1)
                key_frames.append(key)
                if key and (reduced or shown):
                    refresh = 0xFF
                for slot in range(len(slots)):
                    if (refresh or 0) >> slot & 1:
                        slots[slot] = len(facts) - 1
                if facts[-1][1]:
                    last_shown[packet] = (len(facts) - 1, True)
            else:
                facts.append(facts[-1] if facts else (None, None))
                origins.append(origins[-1] if origins else None)
                key_frames.append(key_frames[-1] if key_frames else False)
            frame_type = None
            shown = None
            refresh = None
    direct = {origin for origin, at_header in last_shown.values() if at_header}
    existing = {origin for origin, at_header in last_shown.values() if not at_header} - direct
    for i, (intra, shown) in enumerate(facts):
        if origins[i] in existing:
            facts[i] = (intra, SHOWN_EXISTING)
        elif origins[i] is not None and shown is not None:
            facts[i] = (intra, origins[i] in direct)
    return elements, frames, facts, last_shown


def native_output(text, delimiters=True):
    """The native reader's record; without the temporal delimiters' elements
    if not `delimiters`. Each shown frame comes with the index of the frame
    header it completes, or None when `show_existing_frame` shows it, and
    then with the samples that frame header reports; each completed frame's
    samples are its state and the MD5 of final samples."""
    elements, frames, shown, tiles, samples = [], [], [], [], {}
    error = None
    unit = -1
    obu = None
    existing = None
    for line in text.splitlines():
        kind, _, rest = line.partition(' ')
        if kind == 'unit':
            unit += 1
        elif kind == 'obu':
            obu = rest.split(' ')[0]
            existing = None
        elif kind == 'element':
            if not delimiters and obu == 'temporal_delimiter':
                continue
            position, name, width, raw, value = rest.split(' ')
            width = int(width)
            bits = format(int(raw), f'0{width}b') if 0 < width <= 64 else None
            elements.append((int(position), name, bits, int(value), width))
        elif kind == 'frame':
            frames.append(tuple(int(v) for v in rest.split(' ')))
        elif kind == 'shown':
            fields = tuple(int(v) for v in rest.split(' '))
            shown.append((unit, fields, None if fields[6] else len(frames) - 1, existing if fields[6] else None))
        elif kind == 'tiles':
            first, last, data = rest.split(' ')
            tiles.append((len(frames) - 1, int(last) - int(first) + 1, data))
        elif kind == 'samples':
            state, _, md5 = rest.partition(' ')
            # Only a frame header that shows an existing frame reports
            # samples in a frame header OBU.
            if obu == 'frame_header':
                existing = (state, md5 or None)
            else:
                samples[len(frames) - 1] = (state, md5 or None)
        elif kind == 'error':
            error = rest
    return elements, frames, shown, tiles, samples, error


def pixel_format(bit_depth, ssx, ssy, mono, matrix):
    suffix = '' if bit_depth == 8 else f'{bit_depth}le'
    if mono:
        return 'gray' + suffix
    if (ssx, ssy) == (0, 0) and matrix == 0:
        return 'gbrp' + suffix
    layout = {(1, 1): '420', (1, 0): '422', (0, 0): '444'}.get((ssx, ssy), '440')
    return f'yuv{layout}p{suffix}'


def join_runs(elements):
    """Consecutive elements of a JOINED name, and a FOLDED element with the
    one before it, as one element of their bits."""
    joined = []
    for element in elements:
        position, name, bits, value, width = element
        last = joined[-1] if joined else None
        into = name if re.sub(r'\[.*$', '', name) in JOINED else FOLDED.get(name)
        if into and last and last[1] == into and last[0] + last[4] == position:
            joined[-1] = (last[0], into, last[2] + bits, value, last[4] + width)
        else:
            joined.append(element)
    return joined


def compare_elements(native, theirs):
    """The first difference between the native elements and the oracle's,
    or None. Elements of no bits are dropped from both."""
    native = join_runs([e for e in native if e[4] > 0 and re.sub(r'\[.*$', '', e[1]) not in UNTRACED])
    theirs = [e for e in theirs if e[2]]
    for index, (mine, other) in enumerate(zip(native, theirs)):
        position, name, bits, value, _ = mine
        o_position, o_name, o_bits, o_value = other
        base = re.sub(r'\[.*$', '', name)
        alias = ALIASES.get(base)
        renamed = alias or RENAMED.get(base)
        expected_name = (renamed or base) + ('' if base in UNINDEXED else name[len(base):])
        if (position, expected_name) != (o_position, o_name) or (bits is not None and bits != o_bits) \
                or (alias is None and value != o_value):
            return (f'element {index}: native {position} {name} {bits} = {value}, '
                    f'oracle {o_position} {o_name} {o_bits} = {o_value}')
    if len(native) != len(theirs):
        return f'{len(native)} native elements, {len(theirs)} in the oracle trace'
    return None


def tile_dispositions(frames, tiles):
    """What happened to the tiles of each frame: {frame: disposition} and the
    problems found. Every frame's tile groups must cover its tile count
    (`TileCols * TileRows`) with one disposition."""
    counts, kinds, problems = {}, {}, []
    for frame, count, data in tiles:
        if not 0 <= frame < len(frames):
            problems.append(f'tile records before any frame header: {count} tiles {data}')
            continue
        counts[frame] = counts.get(frame, 0) + count
        kinds.setdefault(frame, set()).add(data)
    dispositions = {}
    for frame, f in enumerate(frames):
        want = f[8] * f[9]
        got = counts.get(frame, 0)
        kind = kinds.get(frame, set())
        if got != want:
            problems.append(f'frame {frame}: tile records for {got} of its {want} tiles')
        elif len(kind) != 1:
            problems.append(f'frame {frame}: tiles both {" and ".join(sorted(kind))}')
        else:
            dispositions[frame] = next(iter(kind))
    return dispositions, problems


def frame_dispositions(dispositions, intra):
    """The intra and inter frames decoded, by whether the oracle's trace
    makes each an intra frame (`intra`, from `oracle_trace`), and the
    problems: every frame's tiles must be decoded."""
    decoded, problems = [0, 0], []
    for frame, data in sorted(dispositions.items()):
        is_intra = intra[frame] if frame < len(intra) else None
        if is_intra is None:
            problems.append(f'frame {frame}: the oracle trace gives no frame type')
        elif data != 'decoded':
            problems.append(f'frame {frame} not decoded: {data}')
        else:
            decoded[0 if is_intra else 1] += 1
    return decoded[0], decoded[1], problems


def shown_frames(shown):
    """The frame the oracle outputs for each temporal unit: the last one
    shown, which is the highest spatial layer, with the index of the frame
    header it completes (None for `show_existing_frame`), the samples of a
    frame shown by `show_existing_frame`, and the temporal unit."""
    by_unit = {}
    for unit, frame, source, existing in shown:
        by_unit[unit] = (frame, source, existing, unit)
    return [by_unit[u] for u in sorted(by_unit)]


def framemd5(text):
    """The MD5 of each frame of a `framemd5` list, in order."""
    return [line.rsplit(',', 1)[-1].strip() for line in text.splitlines() if line.strip() and not line.startswith('#')]


def output_events(outputs, oracle_outputs):
    """The problems of the output frames, given as (temporal unit, index of
    the frame header a frame is given out at or None for one shown again)
    in order: each must be the frame the oracle outputs for that temporal
    unit (`oracle_outputs`, from oracle_trace), given out at its frame
    header where the oracle outputs it there and shown again where the
    oracle shows it again."""
    def describe(output):
        if output is None:
            return 'no frame'
        frame, at_header = output
        return f'frame {frame} at its frame header' if at_header else f'frame {frame} again'

    problems = []
    for i, (unit, source) in enumerate(outputs):
        theirs = oracle_outputs.get(unit)
        ours = (source, True) if source is not None else None
        if source is not None and theirs != ours:
            problems.append(f'output {i} (frame {source}) in temporal unit {unit}: the oracle outputs '
                            f'{describe(theirs)} there')
        elif source is None and (theirs is None or theirs[1]):
            problems.append(f'output {i}, shown again in temporal unit {unit}: the oracle outputs '
                            f'{describe(theirs)} there')
    return problems


def picture_dispositions(samples, decoded, outputs, oracle_md5s, required, facts):
    """The number of output frames whose samples equal the oracle's, the
    output frames not compared with why, and the problems found. `samples`
    are the states the decoder reports by frame, and every frame of
    `decoded`, the frames whose tiles were decoded, must have one;
    `outputs` are the output frames (shown_frames) as (source, samples of a
    frame shown again, the frame the oracle shows again), whose MD5s are
    `oracle_md5s` in order; `facts` are the oracle's facts of each frame
    (oracle_trace). An intra frame must be final; an inter frame may be
    unpredicted, except in a `required` stream, where every frame decoded
    must be final and every output frame compared. A frame given out at its
    frame header must be one the oracle outputs there, and one the oracle
    outputs there must be given out. A frame shown again must be one the
    oracle shows again, with the samples state of that frame."""
    equal, listed, problems = 0, [], []
    given_out = {source for source, _, _ in outputs if source is not None}
    for frame in sorted(set(decoded) - set(samples)):
        problems.append(f'frame {frame}: tiles decoded, but no samples reported')
    for frame, (state, _) in sorted(samples.items()):
        intra, output = facts[frame] if frame < len(facts) else (None, None)
        if output is True and frame not in given_out:
            problems.append(f'frame {frame}: samples not given out, but the oracle outputs the frame')
        if state == 'unpredicted' and intra:
            problems.append(f'frame {frame}: an intra frame\'s samples unpredicted')
        elif state not in ('final', 'unpredicted'):
            problems.append(f'frame {frame}: tiles decoded but samples {state}')
        elif state != 'final' and required:
            problems.append(f'frame {frame}: samples {state} in a stream whose every frame must be compared')
    for i, (source, existing, origin) in enumerate(outputs):
        state, md5 = (existing or (None, None)) if source is None else samples.get(source, (None, None))
        output = facts[source][1] if source is not None and source < len(facts) else None
        shown_state = samples.get(origin, (None, None))[0]
        if source is None and (origin is None or state != shown_state):
            problems.append(f'output {i}: shown again with samples {state}, but the oracle shows again '
                            + ('no frame' if origin is None else f'frame {origin}, whose samples are {shown_state}'))
        elif output is False or output == SHOWN_EXISTING:
            why = 'not output' if output is False else SHOWN_EXISTING
            problems.append(f'output {i} (frame {source}): given out, but the oracle does not output the frame at '
                            f'its frame header ({why})')
        elif state == 'final':
            theirs = oracle_md5s[i] if i < len(oracle_md5s) else None
            if md5 is not None and md5 == theirs:
                equal += 1
            else:
                problems.append(f'output {i} (frame {source}): samples MD5 {md5}, oracle {theirs}')
        elif state != 'unpredicted':
            problems.append(f'output {i} (frame {source}): samples {state}')
        elif required:
            problems.append(f'output {i} (frame {source}): prediction in a stream whose every frame must be compared')
        else:
            listed.append((i, 'prediction'))
    return equal, listed, problems


def missing_witnesses(name, elements):
    """The groups of WITNESSES that the recipe `name` must reach and of
    which no element has a value other than 0 among the oracle's trace
    `elements` (oracle_trace); none for a stream that is not a recipe."""
    if name not in RECIPES:
        return []
    reached = {element[1] for element in elements if element[3] != 0}
    groups = [group for pattern, groups in WITNESSES.items() if fnmatch.fnmatchcase(name, pattern) for group in groups]
    return [group for group in groups if not reached.intersection(group)]


def compare_stream(native_bin, oracle_out, stream):
    key = stream_key(stream)
    trace_text = (oracle_out / f'{key}.trace').read_text(errors='replace')
    probe = json.loads((oracle_out / f'{key}.frames.json').read_text())
    # A Matroska stream is read from its IVF copy, whose muxer adds the
    # temporal delimiters Matroska leaves out.
    remuxed = oracle_out / f'{key}.ivf'
    native_input = str(remuxed) if remuxed.exists() else stream
    result = subprocess.run([str(native_bin), native_input], capture_output=True, timeout=TIMEOUT, text=True)
    elements, frames, shown, tiles, samples, error = native_output(result.stdout, delimiters=not remuxed.exists())
    problems = []
    if result.returncode != 0 or error:
        problems.append(f'native reader refused the stream: {error or result.stderr.strip()[:200]}')
    dispositions, tile_problems = tile_dispositions(frames, tiles)
    problems += tile_problems
    o_elements, o_frames, o_facts, o_outputs = oracle_trace(trace_text)
    if not o_elements:
        problems.append('the oracle trace holds no elements')
    for group in missing_witnesses(pathlib.Path(stream).stem, o_elements):
        problems.append(f'the oracle trace shows no {" or ".join(group)} other than 0, which the recipe must reach')
    mismatch = compare_elements(elements, o_elements)
    if mismatch:
        problems.append(mismatch)
    if not o_frames:
        problems.append('the oracle trace holds no frame summaries')
    elif frames != o_frames:
        first = next((i for i, (a, b) in enumerate(zip(frames, o_frames)) if a != b),
                     min(len(frames), len(o_frames)))
        problems.append(f'frame headers: {len(frames)} native, {len(o_frames)} oracle; first difference '
                        f'at {first}: {frames[first:first + 1]} against {o_frames[first:first + 1]}')
    intra_decoded, inter_decoded, type_problems = frame_dispositions(dispositions, [f[0] for f in o_facts])
    problems += type_problems
    outputs = shown_frames(shown)
    got = [(f[0], f[1], pixel_format(f[2], f[3], f[4], f[5], f[9])) for f, _, _, _ in outputs]
    expected = [(f['width'], f['height'], f['pix_fmt']) for f in probe.get('frames', [])]
    if got != expected:
        first = next((i for i, (a, b) in enumerate(zip(got, expected)) if a != b),
                     min(len(got), len(expected)))
        problems.append(f'shown frames: {len(got)} native, {len(expected)} oracle; first difference '
                        f'at {first}: {got[first:first + 1]} against {expected[first:first + 1]}')
    oracle_md5s = framemd5((oracle_out / f'{key}.framemd5').read_text())
    if len(oracle_md5s) != len(expected):
        problems.append(f'{len(oracle_md5s)} frame MD5s from the oracle, {len(expected)} frames')
    required = pathlib.Path(stream).stem.startswith(REQUIRED_PREFIXES)
    decoded = [frame for frame, data in dispositions.items() if data == 'decoded']
    problems += output_events([(unit, source) for _, source, _, unit in outputs], o_outputs)
    shown_again = {unit: frame for unit, (frame, at_header) in o_outputs.items() if not at_header}
    pictures = [(source, existing, None if source is not None else shown_again.get(unit))
                for _, source, existing, unit in outputs]
    equal, not_compared, picture_problems = picture_dispositions(
        samples, decoded, pictures, oracle_md5s, required, o_facts)
    problems += picture_problems
    if required and not equal:
        problems.append('no frame compared in a stream whose every frame must be compared')
    return {
        'stream': pathlib.Path(stream).name,
        'sha256': sha256(stream),
        'elements': len([e for e in elements if e[4] > 0]),
        'frame_headers': len(frames),
        'oracle_frame_summaries': len(o_frames),
        'shown': len(got),
        'tiles_decoded': sum(count for _, count, data in tiles if data == 'decoded'),
        'intra_frames_decoded': intra_decoded,
        'inter_frames_decoded': inter_decoded,
        'required': required,
        'pictures_equal': equal,
        'outputs_not_compared': not_compared,
        'problems': problems,
    }


def compare(args):
    oracle_out = pathlib.Path(args.oracle_out)
    results = [compare_stream(args.native, oracle_out, s) for s in args.streams]
    failed = [r for r in results if r['problems']]
    summary = {
        'streams': len(results),
        'failed': len(failed),
        'elements': sum(r['elements'] for r in results),
        'frame_headers': sum(r['frame_headers'] for r in results),
        'shown': sum(r['shown'] for r in results),
        'tiles_decoded': sum(r['tiles_decoded'] for r in results),
        'intra_frames_decoded': sum(r['intra_frames_decoded'] for r in results),
        'inter_frames_decoded': sum(r['inter_frames_decoded'] for r in results),
        'pictures_equal': sum(r['pictures_equal'] for r in results),
        'pictures_equal_required': sum(r['pictures_equal'] for r in results if r['required']),
        'outputs_not_compared': sum(len(r['outputs_not_compared']) for r in results),
        'results': results,
    }
    out = pathlib.Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(summary, indent=1) + '\n')
    for r in failed:
        print(f"{r['stream']}: " + '; '.join(r['problems']))
    print(f"{len(results) - len(failed)} of {len(results)} streams agree: {summary['elements']} elements, "
          f"{summary['frame_headers']} frame headers, {summary['shown']} shown frames")
    print(f"tiles: {summary['tiles_decoded']} decoded in {summary['intra_frames_decoded']} intra and "
          f"{summary['inter_frames_decoded']} inter frames")
    for r in results:
        for output, why in r['outputs_not_compared']:
            print(f"{r['stream']}: output frame {output} not compared: {why}")
    print(f"samples: {summary['pictures_equal']} output frames equal the oracle's MD5 "
          f"({summary['pictures_equal_required']} in streams whose every frame must be compared); "
          f"{summary['outputs_not_compared']} output frames not compared")
    no_pictures = args.require_pictures and not summary['pictures_equal_required']
    return 1 if failed or not results or not summary['tiles_decoded'] or no_pictures else 0


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest='command', required=True)
    f = sub.add_parser('fetch')
    f.add_argument('--out', required=True)
    g = sub.add_parser('generate')
    g.add_argument('--oracle-bin', required=True)
    g.add_argument('--out', required=True)
    o = sub.add_parser('oracle')
    o.add_argument('--oracle-bin', required=True)
    o.add_argument('--out', required=True)
    o.add_argument('streams', nargs='+')
    c = sub.add_parser('compare')
    c.add_argument('--native', required=True)
    c.add_argument('--oracle-out', required=True)
    c.add_argument('--out', required=True)
    c.add_argument('--require-pictures', action='store_true',
                   help='fail when no frame of a stream whose every frame must be compared was compared')
    c.add_argument('streams', nargs='+')
    args = parser.parse_args()
    if args.command == 'fetch':
        fetch(args)
        return 0
    if args.command == 'generate':
        generate(args)
        return 0
    if args.command == 'oracle':
        record_oracle(args)
        return 0
    return compare(args)


if __name__ == '__main__':
    sys.exit(main())
