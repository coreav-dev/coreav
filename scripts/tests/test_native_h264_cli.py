import pathlib
import ast
import contextlib
from fractions import Fraction
import io
import struct
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest import mock

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / 'scripts'))
import native_h264_cli as cli
import native_h264_matroska as mkv
import oracle_audio


def element(kind, body):
    identifier = kind.to_bytes((kind.bit_length() + 7) // 8, 'big')
    width = next(width for width in range(1, 9) if len(body) < (1 << (7 * width)) - 1)
    return identifier + ((1 << (7 * width)) | len(body)).to_bytes(width, 'big') + body


def integer(kind, value):
    return element(kind, value.to_bytes(max(1, (value.bit_length() + 7) // 8), 'big'))


def ue(value):
    code = f'{value + 1:b}'
    return '0' * (len(code) - 1) + code


REFERENCES = ue(cli.syntax.reference_frames(2))


def generated_sps(rate=Fraction(30), sar=Fraction(1)):
    aspect = '0' if sar == 1 else '1' + f'{255:08b}{sar.numerator:016b}{sar.denominator:016b}'
    bits = (f'{0x640033:024b}' + '1' + '0101100' + '11010' + REFERENCES + '0' + '11' + '1101' + aspect
            + '0110101' + f'{0x010101:024b}' + '1111'
            + f'{rate.denominator:032b}{2 * rate.numerator:032b}' + '1000' + '111100011100001100011' + REFERENCES + '1')
    bits += '0' * (-len(bits) % 8)
    escaped = bytearray()
    for value in int(bits, 2).to_bytes(len(bits) // 8, 'big'):
        if escaped[-2:] == b'\0\0' and value <= 3:
            escaped.append(3)
        escaped.append(value)
    return b'\x67' + escaped


def generated_matroska(*, rate=Fraction(30), sar=Fraction(1), scale=1_000_000,
                       duration=None, pts=None, block_duration=False, wrong_key=False,
                       private_suffix=b'', changed_picture=False, display=None, duplicate_duration=False,
                       sps_rate=None, sps_sar=None, lacing=False, group=False):
    sps = generated_sps(sps_rate or rate, sps_sar or sar)
    pps = b'\x68\x80'
    private = b'\x01\x64\x00\x33\xff\xe1' + struct.pack('>H', len(sps)) + sps + b'\x01\x00\x02' + pps + b'\xfd\xf8\xf8\x00'
    pictures = [b'\x65\x80', b'\x41\x80', b'\x41\x80', b'\x41\x80']
    packets = [struct.pack('>I', len(picture)) + picture for picture in pictures]
    period = duration if duration is not None else mkv.round_half_up(Fraction(1_000_000_000) / rate)
    dimensions = integer(0xb0, 18) + integer(0xba, 34)
    dw, dh = display or ((Fraction(18, 34) * sar).numerator, (Fraction(18, 34) * sar).denominator)
    dimensions += integer(0x54b2, 3) + integer(0x54b0, dw) + integer(0x54ba, dh)
    track = (integer(0xd7, 2) + integer(0x83, 1) + element(0x86, b'V_MPEG4/ISO/AVC')
             + element(0x63a2, private + private_suffix) + integer(0x23e383, period) + element(0xe0, dimensions))
    if duplicate_duration:
        track += integer(0x23e383, period)
    tracks = element(0xae, integer(0xd7, 1) + integer(0x83, 2)) + element(0xae, track)
    blocks = integer(0xe7, 0)
    pts = pts if pts is not None else [mkv.round_half_up(Fraction(i, 1) / rate * 1000) for i in range(4)]
    for index, timestamp in enumerate(pts):
        key = index == 0
        flags = (0x80 if key != (wrong_key and index == 0) else 0) | (2 if lacing else 0)
        payload = packets[index] + (b'\0' if changed_picture and index == 1 else b'')
        block = b'\x82' + struct.pack('>hB', timestamp, flags) + payload
        if group or block_duration:
            contents = element(0xa1, block)
            if not key:
                contents += element(0xfb, b'\xff')
            if block_duration:
                contents += integer(0x9b, 33)
            blocks += element(0xa0, contents)
        else:
            blocks += element(0xa3, block)
    body = (element(0x1549a966, integer(0x2ad7b1, scale)) + element(0x1654ae6b, tracks)
            + element(0x1f43b675, blocks))
    data = element(0x1a45dfa3, b'') + element(0x18538067, body)
    return data, (private, packets, [1, 0, 0, 0])


def generated_opus_mp4(*, media_start=0, edit_duration=63936, pre_skip=312):
    def box(kind, body):
        return struct.pack('>I4s', len(body) + 8, kind) + body

    entry = bytearray(28)
    struct.pack_into('>H', entry, 16, 1)
    struct.pack_into('>I', entry, 24, 48_000 << 16)
    entry += box(b'dOps', struct.pack('>BBHIhB', 0, 1, pre_skip, 48_000, 0, 0))
    table = box(b'stsd', struct.pack('>II', 0, 1) + box(b'Opus', entry))
    table += box(b'stts', struct.pack('>IIII', 0, 1, 9, 960))
    table += box(b'stsz', struct.pack('>III', 0, 2, 9))
    table += box(b'stsc', struct.pack('>IIIII', 0, 1, 1, 9, 1))
    table += box(b'stco', struct.pack('>III', 0, 1, 8))
    media = box(b'mdhd', struct.pack('>IIIIIHH', 0, 0, 0, 48_000, 8640, 0, 0))
    media += box(b'hdlr', bytes(8) + b'soun') + box(b'minf', box(b'stbl', table))
    edit = box(b'elst', struct.pack('>IIIihh', 0, 1, edit_duration, media_start, 1, 0))
    track = box(b'tkhd', struct.pack('>IIIIII', 0, 0, 0, 1, 0, edit_duration))
    track += box(b'edts', edit) + box(b'mdia', media)
    movie = box(b'mvhd', struct.pack('>IIIII', 0, 0, 0, 384_000, edit_duration)) + box(b'trak', track)
    return box(b'mdat', b'\xf8\0' * 9) + box(b'moov', movie)


def generated_opus_matroska(*, delay=6_500_000, padding=13_500_000):
    private = struct.pack('<8sBBHIhB', b'OpusHead', 1, 1, 312, 48_000, 0, 0)
    track = (integer(0xd7, 1) + integer(0x83, 2) + element(0x86, b'A_OPUS')
             + element(0x63a2, private) + integer(0x56aa, delay))
    blocks = integer(0xe7, 0)
    for index in range(9):
        block = element(0xa1, b'\x81' + struct.pack('>hB', index * 20 + int(index > 0), 0) + b'\xf8\0')
        if index == 8:
            block += element(0x75a2, padding.to_bytes(8, 'big', signed=True))
        blocks += element(0xa0, block)
    segment = (element(0x1549a966, integer(0x2ad7b1, 1_000_000))
               + element(0x1654ae6b, element(0xae, track)) + element(0x1f43b675, blocks))
    return element(0x1a45dfa3, b'') + element(0x18538067, segment)



def nal(header, *fields):
    bits = ''
    for kind, value in fields:
        if kind == 'ue':
            code = format(value + 1, 'b')
            bits += '0' * (len(code) - 1) + code
        else:
            bits += format(value, f'0{kind}b')
    bits += '1'
    bits += '0' * (-len(bits) % 8)
    return bytes([header]) + int(bits, 2).to_bytes(len(bits) // 8, 'big')


def sps_nal():
    return nal(0x67, (24, 0x4d4033), ('ue', 0), ('ue', 0), ('ue', 0), ('ue', 0))


def idr_slice(identity):
    return nal(0x65, ('ue', 0), ('ue', 7), ('ue', 0), (4, 0), ('ue', identity), (4, 0))


def slice_nal(reference, frame_num, lsb):
    return nal(0x41 if reference else 0x01, ('ue', 0), ('ue', 5 if reference else 6), ('ue', 0), (4, frame_num),
               (4, lsb))

class NativeCli(unittest.TestCase):
    def test_actual_driver_audio_commands_follow_the_shared_oracle_input_policy(self):
        driver = ROOT / 'scripts/native_h264_cli.py'
        self.assertEqual(list(oracle_audio.python_problems(driver.read_text(), 'scripts/native_h264_cli.py')), [])

    def test_edited_opus_preservation_command_copies_audio_and_matches_all_build_modes(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)

            def executable(name, mode):
                path = root / name
                path.write_text(f'#!{sys.executable}\nimport json, pathlib, sys\n'
                                f'pathlib.Path(sys.argv[-1]).write_text(json.dumps([{mode!r}, sys.argv[1:-1]]))\n')
                path.chmod(0o755)
                return path

            args = SimpleNamespace(candidate=executable('candidate', 'native-decoder'),
                                   baseline_external=executable('baseline-external', 'native-decoder'),
                                   default_candidate=executable('default-candidate', 'default-decoder'),
                                   baseline_default=executable('baseline-default', 'default-decoder'))
            command = ['-c:v', 'libx264', '-c:a', 'copy', '-fps_mode', 'passthrough']
            source = root / 'audio-mp4-opus-source.mp4'
            skip = {('mkv', 'unselected')}
            groups = cli.unchanged_outputs(args, root, source, None, None,
                                          commands=[('opus-source-edit', command)], skip=skip)
            compared = [('mp4', 'unselected'), ('mp4', 'default'), ('mkv', 'default')]
            self.assertEqual(cli.byte_groups(groups), {
                f'{container}-{mode}': {'count': 1, 'cases': ['opus-source-edit']} for container, mode in compared})
            for container, mode in compared:
                marker = 'native-decoder' if mode == 'unselected' else 'default-decoder'
                for suffix in ('', '-base'):
                    output = root / f'opus-source-edit-{mode}{suffix}.{container}'
                    self.assertEqual(cli.json.loads(output.read_text()),
                                     [marker, ['ffmpeg', '-i', str(source), *command]])
            self.assertFalse((root / 'opus-source-edit-unselected.mkv').exists())
            args.baseline_external = args.baseline_default
            with self.assertRaisesRegex(ValueError, 'actual-base/mp4/opus-source-edit/unselected/whole bytes differs'):
                cli.unchanged_outputs(args, root, source, None, None,
                                      commands=[('opus-source-edit', command)], skip=skip)

    def test_ordinary_matroska_opus_copy_must_present_the_source_edit(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            source = root / 'audio-mp4-opus-source.mp4'
            command = ['-c:v', 'libx264', '-c:a', 'copy', '-fps_mode', 'passthrough']
            args = SimpleNamespace(candidate='candidate')
            facts = {'declared_samples': 2, 'channels': 1, 'start_samples': 0, 'pre_skip': 312}
            expected = bytes(8)
            runs = []

            def decode(_, output, __):
                return outputs[output.name]

            outputs = {'opus-source-edit-unselected.mkv': expected}
            patches = (mock.patch.object(cli, 'opus_source_pcm', return_value=(expected, facts)),
                       mock.patch.object(cli, 'run', side_effect=lambda command, env: runs.append((command, env))),
                       mock.patch.object(cli, 'oracle_audio_pcm', side_effect=decode))
            with patches[0], patches[1], patches[2]:
                result = cli.edited_opus_matroska(args, 'ffmpeg', 'ffprobe', root, source, command, 'env')
                self.assertEqual(result, dict(mode='unselected', declared_samples=2, start_samples=0, pre_skip=312))
                self.assertEqual(runs, [(['candidate', 'ffmpeg', '-i', source, *command,
                                          root / 'opus-source-edit-unselected.mkv'], 'env')])
                outputs['opus-source-edit-unselected.mkv'] = expected[4:]
                with self.assertRaisesRegex(ValueError, 'ordinary-matroska/opus-source-edit/unselected: '
                                                        'copied Opus: original declared sample count differs'):
                    cli.edited_opus_matroska(args, 'ffmpeg', 'ffprobe', root, source, command, 'env')

    def test_opus_source_oracle_uses_original_edit_and_only_zeroes_clone_informative_preskip(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            source = root / 'original.mp4'
            original = generated_opus_mp4()
            source.write_bytes(original)
            raw = b''.join(struct.pack('<f', sample) for sample in range(8640))
            commands = []

            def decode(command):
                commands.append(command)
                self.assertEqual(command[command.index('-ignore_editlist') + 1], '1')
                clone = pathlib.Path(command[command.index('-i') + 1])
                self.assertNotEqual(clone, source)
                expected_clone = original.replace(struct.pack('>BBHIhB', 0, 1, 312, 48_000, 0, 0),
                                                  struct.pack('>BBHIhB', 0, 1, 0, 48_000, 0, 0), 1)
                self.assertEqual(clone.read_bytes(), expected_clone)
                pathlib.Path(command[-1]).write_bytes(raw)

            with mock.patch.object(cli, 'run', side_effect=decode):
                expected, facts = cli.opus_source_pcm(source, root / 'reference', 'pinned-ffmpeg', 'pinned-ffprobe')
            self.assertEqual(len(commands), 1)
            self.assertEqual(source.read_bytes(), original)
            self.assertEqual(facts['original_edit'], [63936, 0, 1])
            self.assertEqual((facts['declared_samples'], facts['pre_skip']), (7992, 312))
            self.assertEqual(facts['oracle_decoded_samples'], 8640)
            self.assertEqual(expected, raw[:7992 * 4])
            self.assertEqual(len(facts['packet_sha256']), 9)

    def test_opus_source_pcm_rejects_double_preskip_shortfall_wrong_edit_and_changed_samples(self):
        with tempfile.TemporaryDirectory() as directory:
            source = pathlib.Path(directory) / 'original.mp4'
            source.write_bytes(generated_opus_mp4())
            facts = mkv.opus_mp4_source(source)
            raw = b''.join(struct.pack('<f', sample) for sample in range(8640))
            expected = mkv.opus_presentation_slice(raw, facts)
            mkv.compare_opus_pcm(expected, expected, facts)
            for actual, reason in [(expected[312 * 4:], 'declared sample count'),
                                   (raw[312 * 4:(312 + 7992) * 4], 'original-source PCM'),
                                   (expected[:-4] + b'fail', 'original-source PCM')]:
                with self.subTest(reason=reason), self.assertRaisesRegex(ValueError, reason):
                    mkv.compare_opus_pcm(actual, expected, facts)
            with self.assertRaisesRegex(ValueError, 'reference does not match original'):
                mkv.compare_opus_pcm(expected, expected[312 * 4:], facts)
            source.write_bytes(generated_opus_mp4(media_start=312))
            wrong_edit = mkv.opus_mp4_source(source)
            with self.assertRaisesRegex(ValueError, 'original-source PCM'):
                mkv.compare_opus_pcm(mkv.opus_presentation_slice(raw, wrong_edit), expected, facts)
            for change in ({'media_start': -1}, {'edit_duration': 63935}):
                source.write_bytes(generated_opus_mp4(**change))
                with self.subTest(change=change), self.assertRaisesRegex(ValueError, 'source Opus'):
                    mkv.opus_mp4_source(source)

    def test_original_matroska_opus_pcm_uses_declared_delay_padding_without_header_mutation(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            source = root / 'original.mkv'
            original = generated_opus_matroska()
            source.write_bytes(original)
            raw = bytes(7680 * 4)

            def decode(command):
                if command[0] == 'pinned-ffprobe':
                    return SimpleNamespace(stdout=cli.json.dumps({'streams': [{'time_base': '1/1000'}],
                                                                 'packets': [{'pts': value} for value in (-7, 14, 34, 54, 74, 94, 114, 134, 154)]}).encode())
                self.assertNotIn('-ignore_editlist', command)
                self.assertEqual(command[command.index('-i') + 1], source)
                pathlib.Path(command[-1]).write_bytes(raw)

            with mock.patch.object(cli, 'run', side_effect=decode):
                expected, facts = cli.opus_source_pcm(source, root / 'reference', 'pinned-ffmpeg', 'pinned-ffprobe')
            self.assertEqual(source.read_bytes(), original)
            self.assertEqual(expected, raw)
            self.assertEqual((facts['declared_samples'], facts['codec_delay_samples'], facts['discard_padding_samples']),
                             (7680, 312, 648))
            self.assertEqual(facts['clocks'][0], Fraction(-312, 48_000))
            self.assertEqual(facts['reference_method'], 'original-matroska-declared-presentation')
            self.assertEqual(facts['reported_pts'][:3], ['-7/1000', '7/500', '17/500'])
            for change in ({'delay': 0}, {'padding': 0}):
                wrong = mkv.opus_matroska_source(generated_opus_matroska(**change))
                with self.subTest(change=change), self.assertRaisesRegex(ValueError, 'reference does not match original'):
                    mkv.compare_opus_pcm(expected, expected, wrong)

    def test_original_matroska_opus_clock_preserves_true_delay_and_source_probe_readback(self):
        source = mkv.opus_matroska_source(generated_opus_matroska())
        self.assertEqual(source['clocks'][:3], [Fraction(value, 2000) for value in (-13, 29, 69)])
        source['reported_pts'] = [str(Fraction(value, 1000)) for value in (-7, 14, 34, 54, 74, 94, 114, 134, 154)]
        output = {**source, 'clocks': list(source['clocks'])}
        reported = [Fraction(value) for value in source['reported_pts']]
        mkv.compare_opus_matroska_timeline(output, reported, source)
        guessed = [Fraction(mkv.round_timestamp(value * 1000), 1000) for value in source['clocks']]
        self.assertEqual(guessed[:3], [Fraction(value, 1000) for value in (-7, 15, 35)])
        with self.assertRaisesRegex(ValueError, 'oracle PTS readback'):
            mkv.compare_opus_matroska_timeline(output, guessed, source)
        for field, changed in [('clocks', [Fraction(-7, 1000), *source['clocks'][1:]]),
                               ('codec_delay_samples', 0), ('declared_samples', 7368),
                               ('discard_padding_samples', 0), ('pre_skip', 0)]:
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, field):
                mkv.compare_opus_matroska_timeline({**output, field: changed}, reported, source)

    def test_source_opus_reference_is_prepared_before_native_peer_outputs(self):
        tree = ast.parse((ROOT / 'scripts/native_h264_cli.py').read_text())
        matrix, = [node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name == 'matroska_matrix']
        source_at, = [index for index, node in enumerate(matrix.body) if isinstance(node, ast.Assign)
                      and isinstance(node.targets[0], ast.Name) and node.targets[0].id == 'opus_sources']
        native_loop_at, = [index for index, node in enumerate(matrix.body) if isinstance(node, ast.For)
                           and ast.unparse(node.target) == '(label, path, rate, extra)']
        self.assertLess(source_at, native_loop_at)

    def test_oracle_field_clock_exception_is_limited_to_29_over_7_with_exact_average(self):
        self.assertEqual(cli.oracle_rates({'r_frame_rate': '58/7', 'avg_frame_rate': '29/7'}, Fraction(29, 7), False),
                         {'oracle_r_frame_rate': '58/7', 'oracle_avg_frame_rate': '29/7',
                          'oracle_rate_interpretation': 'known-29/7-sps-field-clock'})
        for rate, r_frame_rate, average, common in [
            (Fraction(29, 7), '58/7', '30/7', False),
            (Fraction(29, 7), '116/7', '29/7', False),
            (Fraction(25, 2), '25/1', '25/2', False),
            (Fraction(29, 7), '58/7', '29/7', True),
            (Fraction(29, 7), '58/7', str(Fraction(29, 7) + Fraction(1, 10**12)), False),
        ]:
            with self.subTest(rate=rate, r_frame_rate=r_frame_rate, average=average, common=common):
                with self.assertRaisesRegex(ValueError, 'oracle'):
                    cli.oracle_rates({'r_frame_rate': r_frame_rate, 'avg_frame_rate': average}, rate, common)

    def test_oracle_nominal_rates_retain_common_exactness_and_unusual_period_bounds(self):
        for text, common in [('25/1', True), ('30/1', True), ('24000/1001', True),
                             ('30000/1001', True), ('25/2', False), ('1000/33', False), ('29/7', False)]:
            result = cli.oracle_rates({'r_frame_rate': text, 'avg_frame_rate': text}, Fraction(text), common)
            self.assertEqual(result['oracle_rate_interpretation'], 'nominal-frame-rate')
        for field in ('r_frame_rate', 'avg_frame_rate'):
            for value in ('0/1', '31/1'):
                with self.subTest(field=field, value=value), self.assertRaisesRegex(ValueError, 'oracle'):
                    cli.oracle_rates({**dict(r_frame_rate='1000/33', avg_frame_rate='1000/33'), field: value},
                                     Fraction(1000, 33), False)

    def test_copied_audio_axes_include_every_admitted_container_codec_pair(self):
        root = pathlib.Path('/generated')
        with mock.patch.object(cli, 'run') as run:
            sources = cli.copied_audio_sources(root, 'pinned-ffmpeg', 'video30.mp4', 'video25.mp4')
        pairs = set()
        for (label, path, rate), call in zip(sources, run.call_args_list):
            command, = call.args
            self.assertEqual(command[0], 'pinned-ffmpeg')
            encoder = command[command.index('-c:a') + 1]
            pairs.add((path.suffix, encoder))
            self.assertEqual(command[command.index('-c:v') + 1], 'copy')
            self.assertEqual(command[command.index('-i') + 1], 'video25.mp4' if path.suffix == '.mkv' else 'video30.mp4')
            self.assertEqual(rate, 25 if path.suffix == '.mkv' else 30)
        self.assertEqual(pairs, {('.mp4', 'aac'), ('.mp4', 'libmp3lame'), ('.mp4', 'libopus'),
                                 ('.mkv', 'aac'), ('.mkv', 'libopus')})
        self.assertEqual(len(sources), 7)
        tree = ast.parse((ROOT / 'scripts/native_h264_cli.py').read_text())
        matrix, = [node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name == 'matroska_matrix']
        append_loop, = [node for node in matrix.body if isinstance(node, ast.For)
                        and ast.unparse(node.iter) == 'audio_sources']
        self.assertEqual(ast.unparse(append_loop.target), '(label, path, rate)')
        self.assertIn("axes.append((label, path, rate, ['-c:a', 'copy', '-fps_mode', 'passthrough']))",
                      ast.unparse(append_loop))

    def test_default_and_unselected_whole_bytes_use_matching_baseline_build_modes(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)

            def executable(name, marker):
                path = root / name
                path.write_text(f'#!{sys.executable}\nimport json, pathlib, sys\n'
                                f'pathlib.Path(sys.argv[-1]).write_text({marker!r} + json.dumps(sys.argv[1:-1]))\n')
                path.chmod(0o755)
                return path

            args = SimpleNamespace(candidate=executable('candidate', 'native-decoder:'),
                                   baseline_external=executable('baseline-external', 'native-decoder:'),
                                   default_candidate=executable('default-candidate', 'default-decoder:'),
                                   baseline_default=executable('baseline-default', 'default-decoder:'))
            groups = cli.unchanged_outputs(args, root, root / 'source.mp4', None, None)
            self.assertEqual(cli.byte_groups(groups), {
                f'{container}-{mode}': {'count': 2, 'cases': ['default-copy', 'external']}
                for container in ('mp4', 'mkv') for mode in ('unselected', 'default')})
            for container in ('mp4', 'mkv'):
                for label in ('default-copy', 'external'):
                    for mode, marker in (('unselected', 'native-decoder:'), ('default', 'default-decoder:')):
                        previous = root / f'{label}-{mode}-base.{container}'
                        current = root / f'{label}-{mode}.{container}'
                        self.assertTrue(previous.read_text().startswith(marker))
                        self.assertEqual(current.read_bytes(), previous.read_bytes())
            args.default_candidate = executable('default-candidate', 'changed-default:')
            with self.assertRaisesRegex(ValueError, 'actual-base/mp4/default-copy/default/whole bytes differs'):
                cli.unchanged_outputs(args, root, root / 'source.mp4', None, None)

    def test_a_matroska_output_may_change_only_its_tags(self):
        def el(kind, body):
            return bytes.fromhex(kind) + (len(body) | 1 << 56).to_bytes(8, 'big') + body

        def copy(tags=b'', title=b'', name=b'', *, payload=b'packet', language=b'und', cue=0, seek=0, order=1):
            info = el('1549a966', el('2ad7b1', b'\x0f\x42\x40') + title)
            tracks = el('1654ae6b', el('ae', el('d7', b'\1') + name + el('22b59c', language)))
            cluster = el('1f43b675', el('e7', b'\0') + el('a3', payload))

            def cues(position):
                return el('1c53bb6b', el('bb', el('b3', b'\0') + el('b7', el('f7', b'\1') + el(
                    'f1', position.to_bytes(8, 'big')))))

            def head(*positions):
                return el('114d9b74', b''.join(
                    el('4dbb', el('53ab', bytes.fromhex(kind)) + el('53ac', position.to_bytes(8, 'big')))
                    for kind, position in positions))

            kinds = ['1549a966', '1654ae6b', *(['1254c367'] if tags else []), '1c53bb6b'][::order]
            parts = {'1549a966': info, '1654ae6b': tracks, '1254c367': tags, '1c53bb6b': cues(0)}
            at, positions = len(head(*((kind, 0) for kind in kinds))), {}
            for kind, part in parts.items():
                positions[kind] = at
                at += len(part)
            seeks = head(*((kind, positions[kind] + (seek if kind == '1549a966' else 0)) for kind in kinds))
            return el('1a45dfa3', el('4282', b'matroska')) + el(
                '18538067', seeks + info + tracks + tags + cues(at + cue) + cluster)

        tagged = copy(el('1254c367', b'tags'), el('7ba9', b'Title'), el('536e', b'Name'))
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)

            def compare(candidate, commands=(('default-copy', ['-c', 'copy']),)):
                outputs = {'candidate': candidate, 'base': copy()}

                def write(command, env):
                    matroska_output = pathlib.Path(command[-1]).suffix == '.mkv'
                    pathlib.Path(command[-1]).write_bytes(outputs[command[0]] if matroska_output else b'mp4')

                args = SimpleNamespace(candidate='candidate', default_candidate='candidate',
                                       baseline_external='base', baseline_default='base')
                with mock.patch.object(cli, 'run', side_effect=write):
                    cli.unchanged_outputs(args, root, root / 'source.mp4', None, None, commands=list(commands))

            compare(tagged)
            for changed in (copy(payload=b'pocket'), copy(language=b'eng'), copy(el('1254c367', b't'), payload=b'p'),
                            copy(order=-1)):
                with self.assertRaisesRegex(ValueError, 'mkv/default-copy/unselected/elements without tags differs'):
                    compare(changed)
            with self.assertRaisesRegex(ValueError, 'Cues: position of another element'):
                compare(copy(el('1254c367', b'tags'), cue=1))
            for moved in (1, len(el('1549a966', el('2ad7b1', bytes(3))))):
                with self.assertRaisesRegex(ValueError, 'SeekHead: position of another element'):
                    compare(copy(seek=moved))
            encode = [('external', ['-c:v', 'libx264'])]
            compare(tagged, encode)
            for changed in (copy(payload=b'pocket'), copy(language=b'eng'), copy(el('1254c367', b't'), payload=b'p')):
                with self.assertRaisesRegex(ValueError, 'mkv/external/unselected/elements without tags differs'):
                    compare(changed, encode)

    def test_a_matroska_copy_or_encode_may_add_only_the_oracles_frame_duration(self):
        def el(kind, body):
            return bytes.fromhex(kind) + (len(body) | 1 << 56).to_bytes(8, 'big') + body

        def copy(default=0, *, lasts=33, time=33, late=b'late', language=b'und', simple=True, key=False,
                 refers=0, flags=b'\0', lacing=0):
            info = el('1549a966', el('2ad7b1', b'\x0f\x42\x40'))
            stated = el('23e383', default.to_bytes(4, 'big')) if default else b''
            tracks = el('1654ae6b', el('ae', el('d7', b'\1') + el('83', b'\1') + stated + el('22b59c', language)))
            first, second = b'\x81\0\0', b'\x81' + time.to_bytes(2, 'big')
            if default and simple:
                blocks = el('a3', first + b'\x80key') + el(
                    'a3', second + bytes([(0x80 if key else 0) | lacing]) + late)
            else:
                own = b'' if default else el('9b', bytes([lasts]))
                blocks = el('a0', own + el('a1', first + b'\0key')) + el(
                    'a0', own + el('fb', refers.to_bytes(8, 'big')) + el('a1', second + flags + late))
            return el('1a45dfa3', el('4282', b'matroska')) + el(
                '18538067', info + tracks + el('1f43b675', el('e7', b'\0') + blocks))

        stated = 33_333_333
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            current, previous = root / 'current.mkv', root / 'previous.mkv'

            def paced(candidate, base=copy(), oracle=copy(stated), options=('-i', 'in.mp4', '-c', 'copy')):
                current.write_bytes(candidate)
                previous.write_bytes(base)
                with mock.patch.object(cli, 'run', side_effect=lambda command: command[-1].write_bytes(oracle)):
                    return cli.paced('ffmpeg', root, current, previous, options)

            self.assertTrue(paced(copy(stated)))
            self.assertTrue(paced(copy(stated, simple=False)))
            for changed in (copy(stated + 1), copy(stated, time=34), copy(stated, late=b'lame'),
                            copy(stated, language=b'eng'), copy(stated, key=True), copy()):
                self.assertFalse(paced(changed))
            for changed in (copy(stated, simple=False, refers=999), copy(stated, simple=False, flags=b'\x80')):
                self.assertFalse(paced(changed))
            for lacing in (b'\2', b'\4', b'\6'):
                laced = copy(flags=lacing, late=b'\1\1ab')
                for simple in (True, False):
                    self.assertFalse(paced(copy(stated, simple=simple, flags=lacing, lacing=lacing[0], late=b'\1\1ab'),
                                           base=laced))
            self.assertFalse(paced(copy(stated), base=copy(lasts=34)))
            self.assertFalse(paced(copy(stated), base=copy(stated + 1)))
            encode = ('-i', 'in.mp4', '-an', '-c:v', 'libx264', '-crf', '23')
            self.assertTrue(paced(copy(stated), options=encode))
            for changed in (copy(stated + 1), copy(stated, time=34), copy(stated, late=b'lame'), copy()):
                self.assertFalse(paced(changed, options=encode))
            self.assertFalse(paced(copy(stated), options=('-i', 'in.mp4', '-c:v', 'ffv1')))
            self.assertFalse(paced(mkv.with_other_frame_duration(copy(stated))))

    def test_unchanged_matroska_uses_deterministic_full_fallback_without_changing_native_encoder(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            oracle = root / 'oracle.py'
            oracle.write_text(f'#!{sys.executable}\nimport json, pathlib, sys\n'
                              'pathlib.Path(sys.argv[-1]).write_text(json.dumps(sys.argv[1:-1]))\n')
            oracle.chmod(0o755)
            adapter = cli.deterministic_fallback(oracle, root / 'fallback-bin')

            def executable(name, full_fallback):
                path = root / name
                path.write_text(f'#!{sys.executable}\nimport os, pathlib, subprocess, sys\n'
                                'if "-c:v" not in sys.argv:\n'
                                '    pathlib.Path(sys.argv[-1]).write_bytes(b"native copy bytes")\n'
                                'else:\n'
                                f'    program = os.environ[{"COREAV_FALLBACK" if full_fallback else "COREAV_FFMPEG"!r}]\n'
                                '    subprocess.run([program, *sys.argv[2:]], check=True)\n')
                path.chmod(0o755)
                return path

            args = SimpleNamespace(candidate=executable('candidate', False),
                                   baseline_external=executable('baseline-external', False),
                                   default_candidate=executable('default-candidate', True),
                                   baseline_default=executable('baseline-default', True))
            environment = {**cli.os.environ, 'COREAV_FFMPEG': str(oracle), 'COREAV_FALLBACK': str(oracle)}
            fallback_environment = {**environment, 'COREAV_FALLBACK': str(adapter)}
            groups = cli.unchanged_outputs(args, root, root / 'source.mp4', environment, fallback_environment)
            self.assertEqual(sum(map(len, groups.values())), 8)
            for container in ('mp4', 'mkv'):
                for mode in ('default', 'unselected'):
                    for suffix in ('', '-base'):
                        actual = cli.json.loads((root / f'external-{mode}{suffix}.{container}').read_text())
                        expected = ['-i', str(root / 'source.mp4'), '-an', '-c:v', 'libx264', '-crf', '23']
                        if container == 'mkv' and mode == 'default':
                            expected.extend(['-fflags', '+bitexact'])
                        self.assertEqual(actual, expected)

    def test_baseline_revision_receipt_requires_a_full_sha_and_reaches_verification(self):
        arguments = ['native_h264_cli.py']
        for name in ('candidate', 'default-candidate', 'baseline-default', 'baseline-external',
                     'baseline-native', 'driver', 'baseline-driver', 'ffmpeg', 'output'):
            arguments.extend(['--' + name, name])
        revision = '796acf71b7629e1406b2b79dbba6b0f9f83ab5fd'
        with mock.patch.object(sys, 'argv', [*arguments, '--baseline-revision', revision]), mock.patch.object(cli, 'verify') as verify:
            cli.main()
            self.assertEqual(verify.call_args.args[0].baseline_revision, revision)
            self.assertTrue(verify.call_args.args[0].baseline_native.is_absolute())
            self.assertTrue(verify.call_args.args[0].baseline_driver.is_absolute())
        for invalid in ('796acf71', 'not a revision', ''):
            with mock.patch.object(sys, 'argv', [*arguments, '--baseline-revision', invalid]), contextlib.redirect_stderr(io.StringIO()):
                with self.assertRaises(SystemExit) as error:
                    cli.main()
                self.assertEqual(error.exception.code, 2)

    def test_existing_axes_are_wired_to_actual_base_not_candidate_self_comparisons(self):
        tree = ast.parse((ROOT / 'scripts/native_h264_cli.py').read_text())
        verify, = [node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name == 'verify']
        calls = [node for node in ast.walk(verify) if isinstance(node, ast.Call)
                 and isinstance(node.func, ast.Name) and node.func.id == 'native']
        self.assertEqual({node.args[1].value for node in calls},
                         {'quality-and-threads', 'metadata-and-threads', 'legacy', 'gop', 'cavlc-fallback', 'size-cap'})
        bound, = [node for node in verify.body if isinstance(node, ast.FunctionDef) and node.name == 'native']
        pair, = [node for node in ast.walk(bound) if isinstance(node, ast.Call)
                 and isinstance(node.func, ast.Name) and node.func.id == 'native_pair']
        self.assertEqual(ast.unparse(pair.args[0]), 'args.candidate')
        self.assertEqual(ast.unparse(pair.args[1]), 'args.baseline_native')
        self.assertEqual({word.arg: ast.unparse(word.value) for word in pair.keywords}['changed'],
                         'None if clock else lambda output: pictures_changed(command, output)')
        matrix, = [node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name == 'matroska_matrix']
        matrix_calls = [node for node in ast.walk(matrix) if isinstance(node, ast.Call)
                        and isinstance(node.func, ast.Name) and node.func.id == 'native']
        self.assertEqual({node.args[1].value for node in matrix_calls}, {'source-audio-selection', 'matroska-peer'})

    def test_unchanged_output_preflight_runs_before_the_native_media_matrix(self):
        tree = ast.parse((ROOT / 'scripts/native_h264_cli.py').read_text())
        verify, = [node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name == 'verify']
        assignments = {node.targets[0].id: index for index, node in enumerate(verify.body)
                       if isinstance(node, ast.Assign) and isinstance(node.targets[0], ast.Name)}
        self.assertLess(assignments['source_info'], assignments['fallback_environment'])
        self.assertEqual(assignments['unchanged_groups'], assignments['fallback_environment'] + 1)
        self.assertLess(assignments['unchanged_groups'], assignments['raw'])
        self.assertLess(assignments['unchanged_groups'], next(index for index, node in enumerate(verify.body)
                                                            if isinstance(node, ast.For)))
        calls = [node for node in ast.walk(verify) if isinstance(node, ast.Call)
                 and isinstance(node.func, ast.Name) and node.func.id == 'deterministic_fallback']
        self.assertEqual(len(calls), 1)

    def test_optional_mapping_is_an_explicit_fallback_not_a_native_axis(self):
        tree = ast.parse((ROOT / 'scripts/native_h264_cli.py').read_text())
        matrix, = [node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name == 'matroska_matrix']
        self.assertNotIn('0:v:0?', ast.unparse(matrix))
        verify, = [node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name == 'verify']
        fallback, = [node for node in ast.walk(verify) if isinstance(node, ast.Call)
                     and isinstance(node.func, ast.Name) and node.func.id == 'compare'
                     and len(node.args) > 2 and isinstance(node.args[2], ast.Constant)
                     and node.args[2].value == 'optional-map']
        self.assertEqual(ast.literal_eval(fallback.args[1]), ('-map', '0:v:0?'))

    def test_matroska_fallback_adapter_preserves_arguments_and_only_pins_oracle_output(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            executable = root / 'oracle.py'
            receipt = root / 'arguments.json'
            executable.write_text(f'#!{sys.executable}\nimport json, pathlib, sys\n'
                                  'pathlib.Path(sys.argv[-1]).write_text(json.dumps(sys.argv[1:]))\n')
            executable.chmod(0o755)
            adapter = cli.deterministic_fallback(executable, root / 'fallback-bin')
            cli.run([adapter, '-hide_banner', '-i', 'source with spaces.mp4', '-an', receipt])
            self.assertEqual(cli.json.loads(receipt.read_text()),
                             ['-hide_banner', '-i', 'source with spaces.mp4', '-an', '-fflags', '+bitexact', str(receipt)])

    def test_fallback_adapter_structurally_uses_the_recognized_ffmpeg_program_name(self):
        with tempfile.TemporaryDirectory() as directory:
            directory = pathlib.Path(directory) / 'arbitrary-directory-name.py'
            adapter = cli.deterministic_fallback(pathlib.Path('/qualified/ffmpeg'), directory)
            self.assertTrue(directory.is_dir())
            self.assertEqual(adapter, directory / 'ffmpeg')
            self.assertTrue(adapter.is_file())
            self.assertTrue(cli.os.access(adapter, cli.os.X_OK))

    def test_supported_fallback_requires_success_and_replaced_destination(self):
        cli.require_fallback_success(0, b'complete Matroska', 'matroska-high-rate')
        for status, contents in ((4, b'preserved destination'), (0, b'preserved destination'), (1, b'partial output')):
            with self.subTest(status=status, contents=contents):
                with self.assertRaisesRegex(ValueError, 'fallback/matroska-high-rate/expected successful oracle output'):
                    cli.require_fallback_success(status, contents, 'matroska-high-rate')

    def test_actual_base_comparison_executes_both_binaries_without_external_encoders(self):
        with tempfile.TemporaryDirectory() as directory:
            output = pathlib.Path(directory) / 'out.mp4'
            calls = []

            def execute(argv, *, env):
                calls.append((argv, env))
                pathlib.Path(argv[-1]).write_bytes(b'complete MP4')

            groups = {}
            environment = {'PATH': '/nonexistent', 'COREAV_X264': '/nonexistent',
                           'COREAV_FFMPEG': '/nonexistent', 'COREAV_FALLBACK': '/nonexistent'}
            with mock.patch.object(cli, 'run', side_effect=execute):
                cli.native_pair('candidate', 'actual-base', ['-i', 'source', '-an', '-c:v', 'libx264', output],
                                env=environment, group='quality', label='crf23-t2', groups=groups)
            self.assertEqual([call[0][0] for call in calls], ['candidate', 'actual-base'])
            self.assertEqual(calls[0][0][1:-1], calls[1][0][1:-1])
            self.assertEqual(calls[0][0][1:3], ['--native-h264-encoder', 'ffmpeg'])
            self.assertEqual([call[1] for call in calls], [environment] * 2)
            self.assertEqual(cli.byte_groups(groups), {'quality': {'count': 1, 'cases': ['crf23-t2']}})

    def test_actual_base_comparison_rejects_changed_bytes_and_does_not_count_a_pass(self):
        with tempfile.TemporaryDirectory() as directory:
            output = pathlib.Path(directory) / 'out.mp4'
            groups = {}

            def execute(argv, *, env):
                pathlib.Path(argv[-1]).write_bytes(str(argv[0]).encode())

            with mock.patch.object(cli, 'run', side_effect=execute):
                with self.assertRaisesRegex(ValueError, 'actual-base/metadata/rate25/whole MP4 bytes differs'):
                    cli.native_pair('candidate', 'base', [output], env={}, group='metadata', label='rate25', groups=groups)
            self.assertEqual(groups, {})

    def test_a_late_source_is_compared_with_the_base_of_the_same_video_on_time(self):
        with tempfile.TemporaryDirectory() as directory:
            output = pathlib.Path(directory) / 'out.mp4'
            command = ['-i', 'late', '-an', output]
            for base, passes in ((b'from 0', True), (b'from 2', False)):
                ran = []

                def execute(argv, *, env):
                    ran.append(argv[:-1])
                    pathlib.Path(argv[-1]).write_bytes(base if argv[0] == 'base' else b'from 0')

                with self.subTest(base=base), mock.patch.object(cli, 'run', side_effect=execute):
                    with contextlib.nullcontext() if passes else self.assertRaisesRegex(ValueError, 'whole MP4 bytes'):
                        cli.native_pair('candidate', 'base', command, env={}, group='axis', label='origin',
                                        groups={}, base_input='on time')
                self.assertEqual(ran, [['candidate', '--native-h264-encoder', 'ffmpeg', '-i', 'late', '-an'],
                                       ['base', '--native-h264-encoder', 'ffmpeg', '-i', 'on time', '-an']])

    def test_the_base_is_compared_with_the_brands_of_ffmpeg_and_nothing_else_changed(self):
        def box(kind, body):
            return struct.pack('>I4s', len(body) + 8, kind) + body

        def movie(brands, media=b'coded', shift=0):
            ftyp = box(b'ftyp', b'isom\0\0\2\0' + brands)
            table = box(b'stco', struct.pack('>4I', 0, 2, 200 + shift, 300 + shift))
            for kind in (b'stbl', b'minf', b'mdia', b'trak'):
                table = box(kind, table)
            return ftyp + box(b'moov', table * 2) + box(b'mdat', media)

        wanted = b'isomiso2avc1mp41'
        copied, matroska = movie(b'isomiso2mp41avc1'), movie(b'isomiso2mp41')
        cases = [(movie(wanted), copied, True), (movie(wanted, shift=-4), movie(b'isomiso2mp41avc1Opus'), True),
                 (movie(wanted, shift=4), matroska, True), (movie(wanted), movie(wanted), True),
                 (movie(wanted), matroska, False), (movie(wanted, b'other'), copied, False),
                 (copied, copied, False), (copied, movie(wanted), False), (matroska, matroska, False),
                 (movie(b'isomavc1iso2mp41'), copied, False),
                 (movie(wanted + b'Opus'), movie(b'isomiso2mp41avc1Opus'), False)]
        with tempfile.TemporaryDirectory() as directory:
            output = pathlib.Path(directory) / 'out.mp4'
            for index, (candidate, base, passes) in enumerate(cases):
                files = {'candidate': candidate, 'base': base}

                def execute(argv, *, env):
                    pathlib.Path(argv[-1]).write_bytes(files[argv[0]])

                with self.subTest(index=index), mock.patch.object(cli, 'run', side_effect=execute):
                    with contextlib.nullcontext() if passes else self.assertRaisesRegex(ValueError, 'whole MP4 bytes'):
                        cli.native_pair('candidate', 'base', [output], env={}, group='gop', label='251', groups={})

    def test_changed_encoder_output_compares_container_facts_instead_of_bytes(self):
        with tempfile.TemporaryDirectory() as directory:
            output = pathlib.Path(directory) / 'out.mp4'

            def execute(argv, *, env):
                pathlib.Path(argv[-1]).write_bytes(str(argv[0]).encode())

            for base_facts, passes in (('same', True), ('other', False)):
                groups = {}
                facts = lambda path: 'other' if path.name == 'out.baseline.mp4' and base_facts == 'other' else 'same'
                with self.subTest(base_facts=base_facts), mock.patch.object(cli, 'run', side_effect=execute):
                    if passes:
                        cli.native_pair('candidate', 'base', [output], env={}, group='gop', label='251',
                                        groups=groups, facts=facts)
                        self.assertEqual(groups, {'gop': ['251']})
                    else:
                        with self.assertRaisesRegex(ValueError, 'actual-base/gop/251/MP4 container facts differs'):
                            cli.native_pair('candidate', 'base', [output], env={}, group='gop', label='251',
                                            groups=groups, facts=facts)
                        self.assertEqual(groups, {})

    def test_only_an_output_whose_own_pictures_changed_may_differ_in_its_bytes(self):
        with tempfile.TemporaryDirectory() as directory:
            output = pathlib.Path(directory) / 'out.mp4'
            for files, changed, compared in ((('one', 'other'), True, True), (('one', 'other'), False, None),
                                             (('one', 'one'), False, False)):
                def execute(argv, *, env):
                    pathlib.Path(argv[-1]).write_text(files[argv[0] == 'base'])

                asked, groups = [], {}
                pair = lambda: cli.native_pair('candidate', 'base', [output], env={}, group='gop', label='251',
                                               groups=groups, facts=lambda path: 'same',
                                               changed=lambda path: asked.append(path) or changed)
                with self.subTest(files=files, changed=changed), mock.patch.object(cli, 'run', side_effect=execute):
                    if compared is None:
                        with self.assertRaisesRegex(ValueError, 'actual-base/gop/251/whole MP4 bytes differs'):
                            pair()
                    else:
                        self.assertIs(pair(), compared)
                    self.assertEqual((asked, groups), ([output], {} if compared is None else {'gop': ['251']}))

    def test_facts_refuse_media_bytes_of_no_sample_and_keep_what_stands_beside_the_slices(self):
        def box(kind, *parts):
            body = b''.join(parts)
            return struct.pack('>I4s', len(body) + 8, kind) + body

        def words(*values):
            return struct.pack(f'>{len(values)}I', *values)

        def movie(units, before=b'', between=b'', after=b'', sound=b'sound'):
            samples = [b''.join(struct.pack('>I', len(unit)) + unit for unit in sample) for sample in units]
            at = 24 + len(before)
            starts = []
            for sample in samples:
                starts.append(at)
                at += len(sample) + len(between)

            def track(number, handler, entry, sizes, offsets):
                table = box(b'stbl', box(b'stsd', words(0, 1), entry), box(b'stts', words(0, 1, len(sizes), 512)),
                            box(b'stsc', words(0, 1, 1, 1, 1)), box(b'stsz', words(0, 0, len(sizes), *sizes)),
                            box(b'stco', words(0, len(offsets), *offsets)))
                return box(b'trak', box(b'tkhd', words(0, 0, 0, number, 0, 1), bytes(60)),
                           box(b'mdia', box(b'mdhd', words(0, 0, 0, 12800, 1024, 0)),
                               box(b'hdlr', words(0, 0), handler, bytes(13)), box(b'minf', table)))

            media = b''.join([before, *(sample + between for sample in samples), sound, after])
            return b''.join([box(b'ftyp', b'isom', bytes(4)), box(b'mdat', media),
                             box(b'moov', box(b'mvhd', words(0, 0, 0, 1000, 80), bytes(80)),
                                 track(1, b'vide', box(b'avc1', bytes(78)), [len(s) for s in samples], starts),
                                 track(2, b'soun', box(b'mp4a', bytes(28)), [len(sound)], [at]))])

        slices = [[b'\x65idr'], [b'\x41p slice']]
        with tempfile.TemporaryDirectory() as directory:
            path = pathlib.Path(directory) / 'out.mp4'
            for units, beside in ((slices, []), ([[b'\x65another idr'], [b'\x01b']], []),
                                  ([[b'\x06sei', b'\x65idr'], [b'\x41p slice', b'\x0cfiller']],
                                   [(0, b'\x06sei'), (1, b'\x0cfiller')])):
                path.write_bytes(movie(units))
                self.assertEqual(cli.beside_pictures(path), beside)
            for change in ('before', 'between', 'after'):
                with self.subTest(change=change):
                    path.write_bytes(movie(slices, **{change: b'unreferenced media bytes'}))
                    with self.assertRaisesRegex(ValueError, 'out.mp4: end of the samples in mdat differs'):
                        cli.beside_pictures(path)
            whole = movie(slices)
            path.write_bytes(whole.replace(b'\0\0\0\x04\x65idr', b'\0\0\0\x03\x65idr'))
            with self.assertRaises((ValueError, IndexError, struct.error)):
                cli.beside_pictures(path)

    def test_container_facts_drop_only_what_the_coded_samples_decide(self):
        report = {'format': {'size': '10', 'bit_rate': '5', 'duration': '0.1', 'tags': {'major_brand': 'isom'}},
                  'streams': [{'index': 0, 'codec_name': 'h264', 'profile': 'Main', 'bit_rate': '4',
                               'extradata_size': 40, 'width': 18, 'time_base': '1/15360', 'has_b_frames': 1},
                              {'index': 1, 'codec_name': 'aac', 'bit_rate': '3'}],
                  'packets': [{'stream_index': 0, 'pts': 0, 'dts': -512, 'flags': 'K__', 'size': '9', 'pos': '48',
                               'data_hash': 'SHA256:aa'},
                              {'stream_index': 1, 'pts': 0, 'dts': 0, 'size': '7', 'pos': '57',
                               'data_hash': 'SHA256:bb'},
                              {'stream_index': 0, 'pts': 1024, 'dts': 0, 'flags': '___', 'size': '3', 'pos': '64',
                               'data_hash': 'SHA256:cc'},
                              {'stream_index': 0, 'pts': 512, 'dts': 512, 'flags': '___', 'size': '2', 'pos': '67',
                               'data_hash': 'SHA256:dd'}]}
        result = mock.Mock(stdout=cli.json.dumps(report))
        with mock.patch.object(cli, 'run', return_value=result) as run:
            facts = cli.container_facts('ffprobe', 'out.mp4')
        self.assertIn('-show_data_hash', run.call_args.args[0])
        self.assertEqual(facts, {
            'format': {'duration': '0.1', 'tags': {'major_brand': 'isom'}},
            'streams': [{'index': 0, 'codec_name': 'h264', 'width': 18, 'time_base': '1/15360'},
                        {'index': 1, 'codec_name': 'aac', 'bit_rate': '3'}],
            'packets': [{'stream_index': 0, 'flags': 'K__'},
                        {'stream_index': 1, 'pts': 0, 'dts': 0, 'size': '7', 'data_hash': 'SHA256:bb'},
                        {'stream_index': 0, 'flags': '___'}, {'stream_index': 0, 'flags': '___'}],
            'presentation': {0: [0, 512, 1024]}})

    def test_clock_facts_excuse_another_clock_but_no_other_time(self):
        def info(clock, times, rate='25/1'):
            packets = [{'stream_index': 0, 'pts': time, 'duration': clock // 25, 'duration_time': '0.040000',
                        'flags': 'K__'} for time in times]
            stream = {'index': 0, 'codec_name': 'h264', 'time_base': f'1/{clock}', 'start_pts': 0,
                      'duration_ts': clock * len(times) // 25, 'duration': '0.120000', 'r_frame_rate': rate}
            return SimpleNamespace(stdout=cli.json.dumps(dict(format={}, streams=[stream], packets=packets)))

        def facts(*args):
            with mock.patch.object(cli, 'run', return_value=info(*args)):
                return cli.clock_facts('ffprobe', 'output.mp4')

        milliseconds = facts(1000, [0, 80, 40])
        self.assertEqual(milliseconds, facts(12800, [0, 1024, 512]))
        self.assertNotEqual(milliseconds, facts(12800, [0, 1025, 512]))
        self.assertNotEqual(milliseconds, facts(12800, [0, 512]))
        self.assertNotEqual(milliseconds, facts(12800, [0, 1024, 512], '50/1'))

    def test_a_corrected_shape_excuses_no_other_difference(self):
        def box(kind, body):
            return struct.pack('>I', 8 + len(body)) + kind + body

        def track(kind, header, media, entry):
            return box(b'trak', box(b'tkhd', header) + box(b'mdia', box(b'hdlr', bytes(8) + kind + bytes(13)) + box(
                b'minf', box(media, bytes(8)) + box(b'stbl', box(b'stsd', bytes(4) + struct.pack('>I', 1) + entry)))))

        def read(shape=(1, 1), size=(64 << 16, 48 << 16), matrix=b'matrix', volume=b'volume', sound=True,
                 brand=b'isom', codec=b'code', times=(80, 0), content='aa'):
            ratio = '%d:%d' % shape
            video = track(b'vide', matrix + struct.pack('>II', *size), b'vmhd', box(
                b'avc1', bytes(78) + box(b'pasp', struct.pack('>II', *shape))))
            audio = track(b'soun', volume + bytes(8), b'smhd', box(b'mp4a', codec)) if sound else b''
            streams = [{'index': 0, 'codec_name': 'h264', 'width': 64, 'sample_aspect_ratio': ratio,
                        'display_aspect_ratio': ratio}, {'index': 1, 'codec_name': 'aac'}][:2 if sound else 1]
            packets = [{'stream_index': 0, 'pts': times[0], 'dts': times[1], 'pos': str(shape), 'data_hash': content}]
            report = {'format': {'tags': {'major_brand': brand.decode()}}, 'streams': streams, 'packets': packets}
            with tempfile.TemporaryDirectory() as directory:
                path = pathlib.Path(directory) / 'out.mp4'
                path.write_bytes(box(b'ftyp', brand) + box(b'moov', video + audio))
                with mock.patch.object(cli, 'run', return_value=mock.Mock(stdout=cli.json.dumps(report))):
                    return cli.unshaped_facts('ffprobe', path), cli.container_shape(path)

        original, square = read()
        corrected = dict(shape=(4, 3), size=((64 << 18) // 3, 48 << 16))
        facts, shape = read(**corrected)
        self.assertEqual(facts, original)
        self.assertFalse(cli.same_container_shape(shape, square))
        rounded = read(shape=(8, 6), size=((64 << 18) // 3 + 1, 48 << 16))[1]
        self.assertTrue(cli.same_container_shape(shape, rounded))
        for wrong in (dict(size=(1 << 16, 1 << 16)), dict(size=(corrected['size'][0], 1 << 16)), dict(shape=(1, 1))):
            with self.subTest(wrong=wrong):
                self.assertFalse(cli.same_container_shape(read(**{**corrected, **wrong})[1], shape))
        for change in (dict(sound=False), dict(brand=b'mp42'), dict(matrix=b'turned'), dict(volume=b'silent'),
                       dict(codec=b'edoc'), dict(times=(80, 1)), dict(times=(81, 0)), dict(content='bb')):
            with self.subTest(change=change):
                self.assertNotEqual(read(**corrected, **change)[0], original)

    def test_a_corrected_shape_excuses_no_other_h264_byte(self):
        delimiter, video_format = b'\0\0\0\1\x09\xf0', b'video_format=2'

        def accepts(picture=b'', parameters=b'', index=True, shape='4:3', display=(384, 192, 0), kept=(384, 192, 0)):
            files = {'now.mkv': (shape, picture, parameters), 'base.mkv': ('1:1', b'', b''),
                     'reshaped.mkv': ('4:3', b'', b'')}

            def run(argv, **_):
                argv = [str(part) for part in argv]
                output = pathlib.Path(argv[-1])
                if 'copy' in argv:
                    ratio, extra, sets = files[pathlib.Path(argv[argv.index('-i') + 1]).name]
                    filters = argv[argv.index('-bsf:v') + 1].split(',') if '-bsf:v' in argv else ['h264_mp4toannexb']
                    if 'h264_metadata=sample_aspect_ratio=1/1' in filters:
                        ratio = '1:1'
                    # As FFmpeg does, which leaves the sets in the container without this filter.
                    parameter_sets = ratio.encode() + sets if 'h264_mp4toannexb' in filters else b''
                    output.write_bytes(parameter_sets + b'\n' + extra + b'picture')
                elif 'stream=sample_aspect_ratio' in argv:
                    return mock.Mock(stdout=output.read_bytes()[:3])
                elif 'framemd5' in argv:
                    return mock.Mock(stdout=b'#header\n0, 0, 0, 1, 6144, picture\n')
                elif '-show_packets' in argv:
                    return mock.Mock(stdout=cli.json.dumps({'format': {}, 'streams': [], 'packets': []}))
                return None

            with tempfile.TemporaryDirectory() as directory, mock.patch.object(cli, 'run', side_effect=run):
                root = pathlib.Path(directory)
                for name in files:
                    width, height, unit = display if name == 'now.mkv' else kept
                    video = element(0xe0, integer(0xb0, 64) + integer(0xba, 48) + integer(0x54b0, width)
                                    + integer(0x54ba, height) + integer(0x54b2, unit))
                    tracks = element(0x1654ae6b, element(0xae, integer(0x83, 1) + video))
                    cues = element(0x1c53bb6b, b'') if index or name != 'now.mkv' else b''
                    (root / name).write_bytes(element(0x18538067, tracks + cues))
                return cli.reshaped('ffmpeg', 'ffprobe', root, root / 'now.mkv', root / 'base.mkv',
                                    ['-i', 'in.mp4', '-c:v', 'libx264'])

        self.assertTrue(accepts())
        self.assertTrue(accepts(display=(3, 4, 3), kept=(3, 4, 3)))
        for change in (dict(picture=delimiter), dict(parameters=video_format), dict(index=False), dict(shape='3:2'),
                       dict(shape='1:1'), dict(display=(192, 96, 0)), dict(display=(3, 4, 1), kept=(3, 4, 3))):
            with self.subTest(change=change):
                self.assertFalse(accepts(**change))

    def test_a_bit_rate_excuses_only_the_pictures_of_ffmpeg(self):
        def box(kind, body=b''):
            return struct.pack('>I', 8 + len(body)) + kind + body

        def mp4(size, moov=b'', tail=b'', padding=0):
            return box(b'ftyp', b'isom') + box(b'moov', moov) + box(b'mdat', bytes(size + padding)) + tail

        def accepts(now=b'ours', oracle=b'ours', base=b'other', options=('-b:v', '100k'), size=40, wanted=40,
                    suffix='mp4', file=None, units=b'units', base_sets='sets', **changed):
            names = [f'{name}.{suffix}' for name in ('now', 'base', 'respent')]
            pictures = dict(zip(names, (now, base, oracle)))
            sizes = dict(zip(names, (size, 90, wanted)))

            def run(argv, **_):
                argv = [str(part) for part in argv]
                reads = 'framemd5' in argv or '-bsf:v' in argv
                name = pathlib.Path(argv[argv.index('-i') + 1] if reads else argv[-1]).name
                if '-bsf:v' in argv:
                    return mock.Mock(stdout=b'\0\0\0\1\x67' + (units if name == names[0] else b'units'))
                if 'framemd5' in argv:
                    return mock.Mock(stdout=b'#header\n' + pictures[name])
                if '-show_packets' in argv:
                    self.assertEqual(argv[argv.index('-show_data_hash') + 1], 'md5')
                    fields = dict(pts=0, flags='K__', level=11, start_time='0.0',
                                  sets=base_sets if name == names[1] else 'sets',
                                  packet=pictures[name].decode(), sound='sound')
                    if name == names[0]:
                        fields.update(changed)
                    packet = dict(stream_index=0, pts=fields['pts'], flags=fields['flags'], pos=name,
                                  size=str(sizes[name]), data_hash=fields['packet'])
                    sound = dict(stream_index=1, pts=0, pos=name, size='4', data_hash=fields['sound'])
                    return mock.Mock(stdout=cli.json.dumps(dict(
                        format=dict(filename=name, size=name, bit_rate=name, start_time=fields['start_time']),
                        streams=[dict(index=0, codec_type='video', level=fields['level'], bit_rate=name,
                                      extradata_hash=fields['sets']),
                                 dict(index=1, codec_type='audio', bit_rate=name)], packets=[packet, sound])))
                return None

            with tempfile.TemporaryDirectory() as directory, mock.patch.object(cli, 'run', side_effect=run):
                root = pathlib.Path(directory)
                for name in names:
                    (root / name).write_bytes(mp4(sizes[name]))
                if file is not None:
                    (root / names[0]).write_bytes(file)
                return cli.respent('ffmpeg', 'ffprobe', root, root / names[0], root / names[1],
                                   ['-i', 'in.mp4', '-c:v', 'libx264', *options])

        self.assertTrue(accepts())
        for change in (dict(oracle=b'third'), dict(base=b'ours'), dict(now=b'', oracle=b''),
                       dict(options=('-crf', '23')), dict(pts=1), dict(flags='___'), dict(level=12),
                       dict(start_time='0.1'), dict(size=41), dict(suffix='mkv'), dict(sets='a changed flag'),
                       dict(base_sets='other sets'), dict(units=b'other in-band units'),
                       dict(packet='another SEI message'), dict(sound='other sound'),
                       dict(file=mp4(40, tail=box(b'free', bytes(1 << 20)))), dict(file=mp4(40, tail=box(b'free'))),
                       dict(file=mp4(40, moov=box(b'free'))), dict(file=mp4(40, padding=1))):
            with self.subTest(change=str(change)[:80]):
                self.assertFalse(accepts(**change))

    def test_a_stated_rate_excuses_only_the_header_of_ffmpeg(self):
        def box(kind, body=b''):
            return struct.pack('>I', 8 + len(body)) + kind + body

        def accepts(sets='new', wanted='new', base_sets='old', options=('-crf', '23'), suffix='mp4', rows=(),
                    file=None, **changed):
            names = [f'{name}.{suffix}' for name in ('now', 'base', 'retimed')]
            headers = dict(zip(names, (sets, base_sets, wanted)))

            def run(argv, **_):
                argv = [str(part) for part in argv]
                if '-bsf:v' in argv:
                    now = argv[argv.index('-i') + 1].endswith(names[0])
                    fields = {**dict(level_idc=13 if now else 62, time_scale=2002 if now else 9, sps_id=0,
                                     rbsp_alignment_zero_bit=0), **dict(rows if now else ())}
                    return mock.Mock(stderr=''.join(f'[trace_headers @ 0x1] {8 if now else 9}  {name} 01 = {value}\n'
                                                    for name, value in fields.items()).encode())
                if '-show_packets' not in argv:
                    return None
                name = pathlib.Path(argv[-1]).name
                fields = dict(pts=0, flags='K__', packet='coded', sound='sound', extra=48)
                if name == names[0]:
                    fields.update(changed)
                video = dict(stream_index=0, pts=fields['pts'], flags=fields['flags'], size='40',
                             data_hash=fields['packet'])
                return mock.Mock(stdout=cli.json.dumps(dict(
                    format=dict(filename=name),
                    streams=[dict(index=0, codec_type='video', level=name, extradata_size=fields['extra'],
                                  extradata_hash=headers[name]), dict(index=1, codec_type='audio')],
                    packets=[video, dict(stream_index=1, size='4', data_hash=fields['sound'])])))

            with tempfile.TemporaryDirectory() as directory, mock.patch.object(cli, 'run', side_effect=run):
                root = pathlib.Path(directory)
                for name in names:
                    (root / name).write_bytes(box(b'ftyp', b'isom') + box(b'mdat', bytes(40)))
                if file is not None:
                    (root / names[0]).write_bytes(file)
                return cli.retimed('ffmpeg', 'ffprobe', root, root / names[0], root / names[1],
                                   ['-i', 'in.mp4', '-c:v', 'libx264', *options])

        self.assertTrue(accepts())
        for change in (dict(options=('-b:v', '100k')), dict(suffix='flv'), dict(wanted='other'), dict(base_sets='new'),
                       dict(rows=[('sps_id', 1)]), dict(rows=[('fixed_frame_rate_flag', 1)]), dict(pts=1),
                       dict(flags='___'), dict(packet='other pictures'), dict(sound='other sound'), dict(extra=47),
                       dict(file=box(b'ftyp', b'isom') + box(b'free') + box(b'mdat', bytes(40)))):
            with self.subTest(change=str(change)[:80]):
                self.assertFalse(accepts(**change))
        with mock.patch.object(cli, 'run', return_value=mock.Mock(stderr=b'')):
            with self.assertRaisesRegex(ValueError, 'no parameter sets'):
                cli.rateless_sets('ffmpeg', 'now.mp4')

    def test_matroska_elements_beside_the_coded_video(self):
        def el(kind, *body):
            body = b''.join(body)
            return bytes.fromhex(kind) + bytes([0x40 | len(body) >> 8, len(body) & 255]) + body

        def mkv_file(private=b'sets', coded=b'picture', sound=b'sound', block_time=b'\0\0', cue_time=b'\0',
                     scale=b'\x0f\x42\x40', language=b'und', shift=0, seek_shift=0, tail=b''):
            info = el('1549a966', el('2ad7b1', scale))
            tracks = el('1654ae6b', el('ae', el('d7', b'\1'), el('83', b'\1'), el('22b59c', language),
                                       el('63a2', private)), el('ae', el('d7', b'\2'), el('83', b'\2')))
            cluster = el('1f43b675', el('e7', b'\0'), el('a3', b'\x81' + block_time + b'\x80' + coded),
                         el('a0', el('a1', b'\x82\0\0\0' + sound)))

            def seek(at):
                return el('114d9b74', el('4dbb', el('53ab', bytes.fromhex('1c53bb6b')),
                                         el('53ac', at.to_bytes(2, 'big'))))

            before = len(seek(0)) + len(info) + len(tracks)
            cues = el('1c53bb6b', el('bb', el('b3', cue_time), el('b7', el('f7', b'\1'),
                                                                 el('f1', (before + shift).to_bytes(2, 'big')))))
            return el('1a45dfa3', b'') + el('18538067', seek(before + len(cluster) + seek_shift), info, tracks,
                                            cluster, cues) + tail

        kept = mkv.without_coded_video(mkv_file())
        self.assertEqual(mkv.without_coded_video(mkv_file(private=b'other sets', coded=b'another picture')), kept)
        for change in (dict(sound=b'other'), dict(block_time=b'\0\1'), dict(cue_time=b'\1'),
                       dict(scale=b'\x0f\x42\x41'), dict(language=b'eng')):
            with self.subTest(change=change):
                self.assertNotEqual(mkv.without_coded_video(mkv_file(**change)), kept)
        for data in (mkv_file(shift=1), mkv_file(seek_shift=1), mkv.with_broken_index(mkv_file())):
            with self.assertRaisesRegex(ValueError, 'position of another element'):
                mkv.without_coded_video(data)
        with self.assertRaises(ValueError):
            mkv.without_coded_video(mkv_file(tail=el('ec', b'')))

    def test_matroska_display_size_and_unit(self):
        def element(kind, body):
            return kind + bytes([0x80 | len(body)]) + body

        def shape(*fields):
            video = element(b'\xb0', b'\x40') + element(b'\xba', b'\x30') + b''.join(fields)
            track = element(b'\xae', element(b'\x83', b'\x01') + element(b'\xe0', video))
            return mkv.display(element(b'\x18\x53\x80\x67', element(b'\x16\x54\xae\x6b', track)))

        self.assertEqual(shape(), (64, 48, 0))
        self.assertEqual(shape(element(b'\x54\xb0', b'\x60')), (96, 48, 0))
        self.assertEqual(shape(element(b'\x54\xb0', b'\x10'), element(b'\x54\xba', b'\x09'),
                               element(b'\x54\xb2', b'\x03')), (16, 9, 3))
        self.assertEqual(shape(element(b'\x54\xb2', b'\x04')), (64, 48, 4))

    def test_mp4_structure_ignores_only_what_the_coded_samples_decide(self):
        def box(kind, body):
            return struct.pack('>I', 8 + len(body)) + kind + body

        def record(profile=77, reserved=0xFF, sps_profile=77, sets=((b'\x68\xce',),), fields=0xab, extension=b''):
            sps = bytes([0x67, sps_profile, 0x40, 0x33, fields, 0x80])
            pps = b''.join(struct.pack('>H', len(n)) + n for n in sets[0])
            return (bytes([1, profile, 0x40, 0x33, reserved, 0xE1]) + struct.pack('>H', len(sps)) + sps
                    + bytes([len(sets[0])]) + pps + extension)

        def high(fields=0b10101100, extension=b'\xfd\xf8\xf8\0'):
            return record(profile=100, sps_profile=100, fields=fields, extension=extension)

        def mp4(config=record(), sizes=(10, 20), offset=40, media=b'samples', video=b'vmhd', timing=1024,
                audio=b'audio', edits=None, composition=None):
            entry = box(b'avc1', bytes(78) + box(b'avcC', config) + box(b'pasp', struct.pack('>II', 1, 1)))
            edts = b'' if edits is None else box(b'edts', box(b'elst', struct.pack('>II', 0, len(edits)) + b''.join(
                struct.pack('>IiI', *edit) for edit in edits)))
            ctts = b'' if composition is None else box(b'ctts', struct.pack('>II', 0, len(composition)) + b''.join(
                struct.pack('>II', 1, value) for value in composition))
            stbl = box(b'stbl', box(b'stsd', bytes(4) + struct.pack('>I', 1) + entry)
                       + box(b'stts', struct.pack('>IIII', 0, 1, 2, timing)) + ctts
                       + box(b'stsz', struct.pack('>III', 0, 0, len(sizes)) + struct.pack(f'>{len(sizes)}I', *sizes))
                       + box(b'stco', struct.pack('>III', 0, 1, offset)))
            track = box(b'trak', edts + box(b'mdia', box(b'hdlr', bytes(8) + b'vide' + bytes(13))
                                     + box(b'minf', box(video, bytes(12)) + stbl)))
            sound = box(b'trak', box(b'mdia', box(b'hdlr', bytes(8) + b'soun' + bytes(13))
                                     + box(b'minf', box(b'stbl', box(b'stsz', struct.pack('>IIII', 0, 0, 1, len(audio)))
                                                        + box(b'stco', struct.pack('>III', 0, 1, offset + 30))))))
            return box(b'ftyp', b'isom') + box(b'moov', track + sound) + box(b'mdat', media + audio)

        # An edit that only shifts the media leaves the structure, not the order.
        shifted, longer = (mp4(edits=[(length, 512, 65536)]) for length in (100, 101))
        self.assertEqual(cli.mp4_structure(shifted), cli.mp4_structure(longer))
        self.assertNotEqual(cli.frame_order(shifted), cli.frame_order(longer))
        self.assertNotEqual(cli.frame_order(mp4(composition=[0, 1])), cli.frame_order(mp4(composition=[1, 0])))
        original = cli.mp4_structure(mp4())
        self.assertEqual(cli.mp4_structure(mp4(config=record(sets=((b'\x68\xce', b'\x68\x4b\x01'),)),
                                               sizes=(11, 25), offset=52, media=b'other coded samples')), original)
        for config, reason in ((record(profile=66), 'profile, compatibility or level differs from its SPS'),
                               (record(reserved=0xFC | 1), 'length size'),
                               (record(reserved=3), 'reserved bits'),
                               (b'\x02' + record()[1:], 'configurationVersion'),
                               (record() + b'\0', 'bytes after the PPS list'),
                               (high(extension=b''), 'bytes after the PPS list'),
                               (high(extension=b'\xfd\xf9\xf8\0'), 'bytes after the PPS list'),
                               (high(extension=b'\xfd\xf8\xf8\1'), 'bytes after the PPS list'),
                               (high(fields=0b11110000), 'bytes after the PPS list')):
            with self.subTest(config=config):
                if reason == 'length size':
                    self.assertNotEqual(cli.mp4_structure(mp4(config=config)), original)
                else:
                    with self.assertRaisesRegex(ValueError, reason):
                        cli.mp4_structure(mp4(config=config))
        self.assertEqual(cli.mp4_structure(mp4(config=record(profile=66, sps_profile=66))), original)
        self.assertEqual(cli.mp4_structure(mp4(config=high())), original)
        self.assertEqual(cli.mp4_structure(mp4(edits=[(160, 512, 0x10000)], composition=(512, 1024))), original)
        self.assertEqual(cli.mp4_structure(mp4(edits=[(40, -1, 0x10000), (160, 512, 0x10000)])),
                         cli.mp4_structure(mp4(edits=[(40, -1, 0x10000), (160, 0, 0x10000)])))
        for change in (dict(video=b'free'), dict(timing=512), dict(sizes=(10, 20, 30)), dict(audio=b'longer audio'),
                       dict(edits=[(160, 512, 0x20000)]), dict(edits=[(40, -1, 0x10000), (160, 0, 0x10000)])):
            with self.subTest(change=change):
                self.assertNotEqual(cli.mp4_structure(mp4(**change)), original)

    def test_output_positions_follow_picture_order_counts_across_wraps_and_idr_pictures(self):
        slices = [idr_slice(0)] + [slice_nal(ref, frame, poc) for ref, frame, poc in (
            (True, 1, 4), (False, 2, 2), (True, 2, 8), (False, 3, 6), (True, 3, 12), (False, 4, 10),
            (True, 4, 0), (False, 5, 14), (True, 5, 4), (False, 6, 2))] + [idr_slice(1), slice_nal(True, 1, 2)]
        self.assertEqual(cli.output_positions([sps_nal()] + slices), [0, 2, 1, 4, 3, 6, 5, 8, 7, 10, 9, 11, 12])
        with self.assertRaisesRegex(ValueError, 'repeated picture order count'):
            cli.output_positions([sps_nal(), idr_slice(0), slice_nal(True, 1, 0)])

    def test_same_head_pictures_reject_other_or_damaged_coded_pictures(self):
        sps, pps, other_pps = sps_nal(), b'\x68\xce', b'\x68\x4b'
        idr, p_slice, b_slice = idr_slice(0), slice_nal(True, 1, 4), slice_nal(False, 2, 2)
        reference = b''.join(b'\0\0\0\1' + n for n in (sps, pps, other_pps, idr, p_slice, b_slice))
        changed_vui = sps + b'\x99'
        damaged = p_slice[:-1] + bytes([p_slice[-1] ^ 1])
        cases = [(reference, None, (0, 1024, 512)),
                 (b''.join(b'\0\0\0\1' + n for n in (changed_vui, pps, other_pps, idr, p_slice, b_slice)), None,
                  (0, 1024, 512)),
                 (reference, 'presentation time of each coded picture', (0, 512, 1024)),
                 (b''.join(b'\0\0\0\1' + n for n in (sps, pps, other_pps, idr, damaged, b_slice)), 'same-head coded slices',
                  (0, 1024, 512)),
                 (b''.join(b'\0\0\0\1' + n for n in (sps, pps, other_pps, idr, p_slice)), 'same-head coded slices',
                  (0, 1024, 512)),
                 (b''.join(b'\0\0\0\1' + n for n in (sps, pps, idr, p_slice, b_slice)),
                  'same-head picture parameter sets', (0, 1024, 512))]
        for stored, failure, times in cases:
            with tempfile.TemporaryDirectory() as directory, self.subTest(failure=failure, stored=stored[-4:]):
                root = pathlib.Path(directory)
                calls = []

                def execute(argv):
                    calls.append(argv)
                    if argv[0] == 'ffprobe' and 'packet=pts' in argv:
                        return mock.Mock(stdout=cli.json.dumps({'packets': [{'pts': t} for t in times]}))
                    if argv[0] == 'ffprobe':
                        return mock.Mock(stdout=cli.json.dumps(
                            {'streams': [{'width': 16, 'height': 16, 'nb_read_packets': '3'}]}))
                    if argv[0] == 'driver':
                        pathlib.Path(argv[6]).write_bytes(reference)
                    elif '-bsf:v' in argv:
                        pathlib.Path(argv[-1]).write_bytes(stored)
                    else:
                        pathlib.Path(argv[-1]).write_bytes(bytes(3 * 384))

                command = ['-i', root / 'source.mp4', '-an', '-c:v', 'libx264', '-qp', 30, root / 'out.mp4']
                with mock.patch.object(cli, 'run', side_effect=execute):
                    if failure is None:
                        cli.same_head_pictures('driver', 'ffmpeg', 'ffprobe', command, root / 'out.mp4', {})
                    else:
                        with self.assertRaisesRegex(ValueError, f'out.mp4: {failure} differs'):
                            cli.same_head_pictures('driver', 'ffmpeg', 'ffprobe', command, root / 'out.mp4', {})
                driver, = [c for c in calls if c[0] == 'driver']
                self.assertEqual(driver[1:5], [16, 16, '30', 3])
                self.assertEqual(driver[-2:], ['true', 250])

    def test_two_drivers_keep_their_reconstructions_apart(self):
        def execute(argv):
            if argv[0] == 'ffprobe':
                return mock.Mock(stdout=cli.json.dumps(
                    {'streams': [{'width': 16, 'height': 16, 'nb_read_packets': '1'}]}))
            for path in argv[6:8] if argv[0] != 'ffmpeg' else argv[-1:]:
                pathlib.Path(path).write_bytes(argv[0].encode() * 64)

        with tempfile.TemporaryDirectory() as directory, mock.patch.object(cli, 'run', side_effect=execute):
            output = pathlib.Path(directory) / 'out.mp4'
            found = [cli.driver_stream(driver, 'ffmpeg', 'ffprobe', ['-i', 'in.mp4', '-qp', 28, output], output, {})[1]
                     for driver in ('head', 'base')]
            self.assertEqual([path.read_bytes() for path in found], [b'head' * 64, b'base' * 64])

    def test_rate_argument_and_cavlc_slice_count_follow_the_command_and_stream(self):
        self.assertEqual(cli.rate_argument(['-i', 'in', '-crf', 16, 'out']), 'crf:16')
        self.assertEqual(cli.rate_argument(['-i', 'in', '-qp', '28', 'out']), '28')
        self.assertEqual(cli.rate_argument(['-i', 'in', 'out']), 'crf:23')
        cabac, cavlc = b'\x41\xf0', b'\x41\xd4'
        stream = b''.join(b'\0\0\0\1' + n for n in (b'\x67\x4d', b'\x65\xf0', cabac, cavlc, cavlc + b'\0\0\3'))
        self.assertEqual(cli.cavlc_slices(stream), 2)

    def test_changed_encoder_output_anchors_every_native_case_to_the_same_head_driver(self):
        tree = ast.parse((ROOT / 'scripts/native_h264_cli.py').read_text())
        verify, = [node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name == 'verify']
        bound, = [node for node in verify.body if isinstance(node, ast.FunctionDef) and node.name == 'native']
        anchored = [node for node in ast.walk(bound) if isinstance(node, ast.If)
                    and ast.unparse(node.test) == 'encoder_changed']
        self.assertEqual(len(anchored), 1)
        self.assertIn('same_head_pictures(args.driver', ast.unparse(anchored[0]))

    def test_encoder_identity_runs_both_drivers_on_the_same_sequences(self):
        for changed_call in (None, *range(1, 20, 2)):
            with tempfile.TemporaryDirectory() as directory, self.subTest(changed_call=changed_call):
                calls = []

                def execute(argv):
                    calls.append(argv)
                    pathlib.Path(argv[6]).write_bytes(b'other' if len(calls) - 1 == changed_call else b'stream')

                with mock.patch.object(cli, 'run', side_effect=execute):
                    self.assertEqual(cli.encoder_output_changed('candidate', 'base', pathlib.Path(directory) / 'identity'),
                                     changed_call is not None)
                identity = pathlib.Path(directory) / 'identity'
                self.assertEqual([c[0] for c in calls], ['candidate', 'base'] * 10)
                self.assertEqual([c[3] for c in calls], [quality for quality in ('crf:10', 'crf:23', 'crf:51', '10', '28', '51', '28', 'crf:23', '20', 'crf:23')
                                                          for _ in range(2)])
                self.assertEqual([(c[1], c[2], c[4], str(c[5])) for c in calls[::2]],
                                 [(18, 34, 4, str(identity / 'source.yuv'))] * 6
                                 + [(48, 32, 6, str(identity / 'noise.yuv'))] * 2
                                 + [(64, 48, 16, str(identity / 'moving.yuv'))] * 2)
                self.assertEqual((identity / 'noise.yuv').read_bytes(), cli.noise_pictures(48, 32, 6))
                self.assertEqual((identity / 'moving.yuv').read_bytes(), cli.moving_pictures(64, 48, 16))

    def test_actual_base_comparison_reports_the_case_when_a_binary_fails(self):
        with mock.patch.object(cli, 'run', side_effect=ValueError('no encoder program')):
            with self.assertRaisesRegex(ValueError, 'actual-base/gop/251: no encoder program'):
                cli.native_pair('candidate', 'base', [pathlib.Path('out.mp4')], env={}, group='gop', label='251', groups={})

    def test_matroska_reader_checks_common_and_unusual_exact_clocks_and_aspects(self):
        for rate in map(Fraction, ('25', '30', '24000/1001', '30000/1001', '25/2', '1000/33', '29/7', '1000')):
            for sar in map(Fraction, ('1', '12/11', '17/13', '65535/65534')):
                with self.subTest(rate=rate, sar=sar):
                    for group in (False, True):
                        data, mp4 = generated_matroska(rate=rate, sar=sar, group=group)
                        result = mkv.validate(data, rate=rate, sar=sar, width=18, height=34,
                                              times=[Fraction(i) / rate for i in range(4)],
                                              sps_reader=cli.sps_metadata, mp4=mp4)
                        self.assertEqual(result['duration'], mkv.round_half_up(Fraction(1_000_000_000) / rate))

    def test_matroska_mutations_reject_wrong_clocks_aspect_private_payload_and_key_flags(self):
        for change, reason in [
            ({'scale': 1}, 'TimestampScale'), ({'duration': 33_000_000}, 'DefaultDuration'),
            ({'pts': [0, 33, 66, 100]}, 'rounded PTS'),
            ({'block_duration': True}, 'conflicting BlockDuration'),
            ({'wrong_key': True}, 'keyframe flag'), ({'display': (1, 1)}, 'display DAR'),
            ({'private_suffix': b'\0'}, 'CodecPrivate: trailing'),
            ({'changed_picture': True}, 'access unit: truncated'),
            ({'duplicate_duration': True}, 'DefaultDuration: duplicate'),
            ({'sps_rate': Fraction(25)}, 'SPS: exact timing'),
            ({'sps_sar': Fraction(17, 13)}, 'SPS: exact timing'),
            ({'lacing': True}, 'unexpected lacing'),
        ]:
            with self.subTest(change=change):
                data, mp4 = generated_matroska(**change)
                with self.assertRaisesRegex(ValueError, reason):
                    mkv.validate(data, rate=Fraction(30), sar=Fraction(1), width=18, height=34,
                                 times=[Fraction(i, 30) for i in range(4)], sps_reader=cli.sps_metadata, mp4=mp4)

    def test_matroska_comparison_consumes_complete_access_units_not_only_coded_pictures(self):
        data, (private, packets, keys) = generated_matroska()
        for mp4, reason in [((private + b'\0', packets, keys), 'CodecPrivate: same-head MP4'),
                            ((private, [packets[0], *packets[1:-1]], keys), 'access units: same-head MP4'),
                            ((private, [packets[0] + b'\0', *packets[1:]], keys), 'access units: same-head MP4'),
                            ((private, packets, [1, 1, 0, 0]), 'MP4 key flags')]:
            with self.subTest(reason=reason):
                with self.assertRaisesRegex(ValueError, reason):
                    mkv.validate(data, rate=Fraction(30), sar=Fraction(1), width=18, height=34,
                                 times=[Fraction(i, 30) for i in range(4)], sps_reader=cli.sps_metadata, mp4=mp4)

    def test_matroska_reader_rejects_rounded_timestamp_collisions(self):
        rate = Fraction(2000)
        data, mp4 = generated_matroska(rate=rate)
        with self.assertRaisesRegex(ValueError, 'rounded PTS collision'):
            mkv.validate(data, rate=rate, sar=Fraction(1), width=18, height=34,
                         times=[Fraction(i) / rate for i in range(4)], sps_reader=cli.sps_metadata, mp4=mp4)

    def test_ebml_reader_rejects_truncated_and_unknown_size_elements(self):
        for data in (b'\0', b'\x81', b'\x81\xff', b'\x81\x82\0', b'\x01'):
            with self.subTest(data=data), self.assertRaisesRegex(ValueError, 'EBML'):
                list(mkv.elements(data))

    def test_nominal_duration_rounds_half_up_without_floating_point(self):
        self.assertEqual(mkv.round_half_up(Fraction(5, 2)), 3)
        self.assertEqual(mkv.round_half_up(Fraction(4_000_000_001, 2)), 2_000_000_001)
        self.assertEqual(mkv.round_half_up(Fraction(1_001_000_000_000, 30000)), 33_366_667)

    def test_timestamp_rounding_handles_negative_and_positive_half_millisecond_ties(self):
        for timestamp, expected in [(Fraction(-3, 2), -2), (Fraction(-1, 2), -1),
                                    (Fraction(-499, 1000), 0), (Fraction(499, 1000), 0),
                                    (Fraction(1, 2), 1), (Fraction(3, 2), 2)]:
            with self.subTest(timestamp=timestamp):
                self.assertEqual(mkv.round_timestamp(timestamp), expected)

    def test_terminal_duration_changes_only_the_last_generated_sample(self):
        def box(kind, body):
            return struct.pack('>I4s', len(body) + 8, kind) + body

        def movie(payload):
            for kind in (b'stbl', b'minf', b'mdia', b'trak', b'moov'):
                payload = box(kind, payload)
            return box(b'mdat', b'unchanged encoded pictures') + payload

        for count in (1, 4):
            original = movie(box(b'stts', struct.pack('>IIII', 0, 1, count, 512)))
            for duration in (0, 1024):
                pairs = (1, count, duration) if count == 1 else (2, count - 1, 512, 1, duration)
                expected = movie(box(b'stts', struct.pack('>' + 'I' * (len(pairs) + 1), 0, *pairs)))
                self.assertEqual(cli.terminal_duration(original, duration), expected)

    def test_explicit_sps_sample_aspect_rejects_zero_terms_with_a_label(self):
        def sps(width, height):
            bits = (f'{0x640033:024b}' + '1' + '0101100' + '11010' + REFERENCES + '0111101111111111'
                    + f'{width:016b}{height:016b}' + '0110101'
                    + f'{0x010101:024b}' + '1111' + f'{1:032b}{60:032b}' + '1000' + '111100011100001100011' + REFERENCES + '1')
            bits += '0' * (-len(bits) % 8)
            escaped = bytearray()
            for value in int(bits, 2).to_bytes(len(bits) // 8, 'big'):
                if escaped[-2:] == b'\0\0' and value <= 3:
                    escaped.append(3)
                escaped.append(value)
            return b'\x67' + escaped

        self.assertEqual(cli.sps_metadata(sps(17, 13)), (Fraction(30), Fraction(17, 13)))
        for width, height in ((0, 1), (1, 0), (0, 0)):
            with self.subTest(width=width, height=height):
                with self.assertRaisesRegex(ValueError, 'zero SPS sample aspect'):
                    cli.sps_metadata(sps(width, height))

    def test_sample_aspect_reader_uses_the_visual_entry_structure(self):
        def box(kind, body):
            return struct.pack('>I4s', len(body) + 8, kind) + body

        for ratio in (None, (16, 15), (65535, 65534)):
            body = bytes(78) + (box(b'pasp', struct.pack('>II', *ratio)) if ratio else b'')
            body = box(b'stsd', bytes(4) + struct.pack('>I', 1) + box(b'avc1', body))
            for kind in (b'stbl', b'minf', b'mdia', b'trak', b'moov'):
                body = box(kind, body)
            data = box(b'mdat', box(b'pasp', struct.pack('>II', 7, 9))) + body
            actual = cli.entry_aspect(data)
            self.assertEqual(struct.unpack_from('>II', data, actual[0]) if actual else None, ratio)
        with self.assertRaisesRegex(ValueError, 'missing generated video sample entry'):
            cli.entry_aspect(box(b'mdat', box(b'pasp', struct.pack('>II', 7, 9))))

    def test_oracle_annex_b_accepts_both_standard_delimiter_lengths(self):
        self.assertEqual(cli.annexb_units(b'\0\0\0\1\x67\x80\0\0\1\x68\x80\0\0\0\1\x65\x80'),
                         [b'\x67\x80', b'\x68\x80', b'\x65\x80'])
        for data in (b'', b'no delimiter', b'\0\0\1', b'\0\0\1\0\0\1\x65\x80'):
            with self.assertRaises(ValueError):
                cli.annexb_units(data)

    def test_byte_comparator_rejects_a_changed_output(self):
        cli.same(b'complete', b'complete', 'output')
        with self.assertRaisesRegex(ValueError, 'output differs'):
            cli.same(b'complete', b'changed', 'output')

    def test_workflow_builds_actual_base_and_candidate_modes(self):
        workflow = (ROOT / '.github/workflows/h264-encoder.yml').read_text()
        job = workflow.split('  native-h264-cli:', 1)[1].split('  h264-encoder-conformance:', 1)[0]
        for required in ('github.event.pull_request.base.sha || github.sha',
                         'cd ../baseline', 'default-base', 'external-base', 'default-candidate',
                         '--features native-h264-encoder,native-h264', '--features h264-native',
                         '--features full --example p', 'scripts/native_h264_cli.py',
                         'hostile_encoders_end_in_an_error_and_leave_nothing -- --exact',
                         '--test docs_site --test strict_safe_limit --test ffprobe_limits',
                         "for features in '' release-default release-full"):
            self.assertIn(required, job)
        base_step = job.split('- name: Preserve base-build byte references', 1)[1].split('- name:', 1)[0]
        self.assertIn('cd ../baseline', base_step)
        self.assertIn('cargo build --locked --release -p coreav-cli --features native-h264-encoder,native-h264\n'
                      '          cp target/release/coreav "$RUNNER_TEMP/native-base"', base_step)
        self.assertIn('--baseline-native "$RUNNER_TEMP/native-base"', job)
        self.assertIn('cargo build --locked --release -p coreav-h264-encoder --features full --example p\n'
                      '          cp target/release/examples/p "$RUNNER_TEMP/p-base"', base_step)
        self.assertIn('--baseline-driver "$RUNNER_TEMP/p-base"', job)
        self.assertIn('--baseline-revision "$(git -C ../baseline rev-parse HEAD)"', job)
        for event in ('push:', 'pull_request:'):
            selected = workflow.split('  ' + event, 1)[1].split('  workflow_dispatch:', 1)[0]
            for path in ('crates/coreav-cli/**', 'crates/coreav-transcode/**', 'scripts/native_h264_cli.py',
                         'scripts/native_h264_matroska.py', 'scripts/track_boxes.py'):
                self.assertIn(path, selected)

    def test_cli_oracles_install_nasm_before_x264(self):
        workflow = (ROOT / '.github/workflows/h264-encoder.yml').read_text()
        job = workflow.split('  native-h264-cli:', 1)[1].split('  h264-encoder-conformance:', 1)[0]
        self.assertLess(job.index('apt-get install -y --no-install-recommends nasm'),
                        job.index('scripts/install-x264.sh'))
        for stage in ('Installing pinned FFmpeg', 'Installing pinned x264',
                      'reason=pinned_ffmpeg_install_failed', 'reason=pinned_x264_install_failed'):
            self.assertIn(stage, job)


if __name__ == '__main__':
    unittest.main()
