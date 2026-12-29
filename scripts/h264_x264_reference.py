#!/usr/bin/env python3
"""Compare the native H.264 encoder with the x264 program on inputs A to E.

The method is the one in docs/design/h264-encoder-redesign.md, "Method":
sixty prepared pictures per input, deblocking for the native encoder, and
three x264 anchors given the same raw samples:

    matched      medium preset, PSNR tuning, Main profile (CABAC, 4x4 transform
                 only), fixed QP, one reference, no B pictures, no scene cuts,
                 the native IDR interval (the native settings)
    medium       medium preset at CRF Q with every other default
    medium-psnr  medium preset with PSNR tuning at CRF Q

The native encoder runs twice, at CRF Q and at fixed QP Q. CRF is what a
command without a rate option uses, so it is compared with the two medium
anchors, CRF on both sides, and those are the headline figures. The arm at
fixed QP is compared with all three; only `matched` uses a fixed QP as well.

--gop selects the IDR interval basis. `default` (the default) codes the
native encoder with the interval `coreav ffmpeg` uses without -g, libx264's
250, and leaves x264's keyint at its default, 250. `32` codes both with an
IDR interval of 32: the native encoder, and x264 medium with --keyint 32 and
its other defaults (as `ffmpeg -c:v libx264 -g 32`), the basis of earlier
runs' native arms.

Speed is judged against `medium`, BD-rate against `medium-psnr`; `matched`
is measured at every step as well.

    prepare WORK --oracle-bin DIR     download and prepare A to E (R2 credentials)
    measure WORK --bin DIR --out DIR --candidate SHA [--baseline SHA] [--profile] [--gop default|32]
    summarize RESULTS                 print the Markdown summary
    check-result RESULTS --expected-candidate SHA

`measure` expects `native-candidate` (and `native-baseline` with --baseline),
`x264`, `ffmpeg` and `ffprobe` in --bin. A baseline whose driver takes no CRF
runs at fixed QP only. Every native stream is decoded by the
pinned FFmpeg without pixel-format conversion and must equal the encoder's
reconstruction, and the stream must not depend on the worker count; a failure
stops the run. Every call starts with its outputs removed and must write them. Quality uses QP or
CRF 22, 28, 34 and 40; timing uses 22 and 28 at one and the default thread
count, one warm-up and five retained calls per arm in shuffled order. Timed and
profiled calls of both encoders read the input, encode it and write the stream;
the native reconstruction is left out of them and checked in the quality calls. With
--profile, Callgrind counts instructions of the native arms and of x264
matched and medium at one thread, with x264 capped at AVX2 because Valgrind
exposes no AVX-512. A count is kept only when the profiled call wrote the stream
its arm writes outside Valgrind, and function reports are kept for the native
arms only.
"""
import argparse
import hashlib
import json
import os
import platform
import random
import re
import resource
import statistics
import subprocess
import sys
import time
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPTS))
import h264_quantizer_report as quantizer  # noqa: E402

INPUTS = {
    'A': ('0639188c8624cc0b91d71ffec43ea67aebe6a0b414f57c6d8d3e820a6c55e3a0', 'fps=30', 640, 480,
          '756fa818691a60fa95f987bc606b00c95776a81142e7500cb39fac263cae9583'),
    'B': ('8d78eeaf2f396f1b090b86e068e04247ed81f3008bfda6f6cd08c1a715917d77', 'fps=30,scale=368:800', 368, 800,
          '927826f9a28494d3e5230cead67555bbf20aab63817b94bbd595eb8b11f99efd'),
    'C': ('de7348e23632ef363b4ec9516454784fb508209d4747ebc8ff34e7e848c6ac69',
          'fps=30,scale=480:406,pad=480:416:0:0:color=black', 480, 416,
          '9e988d8b0d5cb127ff7deac970c9f5657457ee21e51f10878ace941532d7da45'),
    'D': ('81b00f13a401575279a777593957ba8d42a38d90eab3826dabfab9a3e3643f25',
          'fps=30,scale=640:360,pad=640:368:0:0:color=black', 640, 368,
          '5ae66071812260dd7efa10adcbe1a687a3a5c9cfd5084266a7514a6451544ca3'),
    'E': ('af234b239540e894ac419669e80eeca534e00abcbe27b80b861ec5f292d62ca1',
          'fps=30,scale=640:360,pad=640:368:0:0:color=black', 640, 368,
          '1ae5e766dfa9852948c7b1e5c22908a328684fc1b8d496ef084f7e81707f735c'),
}
FRAMES = 60
GOPS = {'default': (250, None), '32': (32, 32)}
QUALITY_QPS = tuple(int(q) for q in quantizer.QPS)
TIMING_QPS = (22, 28)
THREADS = ('1', 'default')
ANCHORS = ('matched', 'medium', 'medium-psnr')
CRF_ANCHORS = ('medium', 'medium-psnr')
SPEED_ANCHOR = 'medium'
BD_ANCHOR = 'medium-psnr'
AVX2_ONLY = 'MMX2,SSE2Fast,SSSE3,SSE4.2,AVX,FMA3,BMI2,AVX2'
TIMED_X264 = ('matched', 'medium', 'medium-psnr', 'matched-avx2', 'medium-avx2')
PROFILED_X264 = ('matched', 'medium')
RETAINED = 5
# The RECON of a native call that nothing checks: the driver then neither asks
# the encoder for its reconstruction nor writes it.
UNREAD = Path('/dev/null')
SHA = re.compile(r'[0-9a-f]{40}')


def digest(path):
    with open(path, 'rb') as f:
        return hashlib.file_digest(f, 'sha256').hexdigest()


def x264_options(anchor, q, threads, gop):
    native, keyint = GOPS[gop]
    if anchor == 'matched':
        options = ['--preset', 'medium', '--tune', 'psnr', '--profile', 'main', '--level', '3.0', '--qp', str(q),
                   '--keyint', str(native), '--min-keyint', str(native), '--no-scenecut', '--bframes', '0',
                   '--weightp', '0', '--ref', '1', '--rc-lookahead', '0', '--sync-lookahead', '0', '--ipratio', '1',
                   '--pbratio', '1', '--chroma-qp-offset', '0']
    elif anchor in ('medium', 'medium-psnr'):
        options = ['--preset', 'medium', *(['--tune', 'psnr'] if anchor == 'medium-psnr' else []), '--crf', str(q),
                   *(['--keyint', str(keyint)] if keyint else [])]
    else:
        raise ValueError(f'unknown x264 anchor {anchor}')
    return options + (['--threads', '1'] if threads == '1' else [])


def command(bins, arm, label, q, threads, source, stream, recon, gop):
    """The process for one call; one-thread calls are pinned to CPU 0."""
    _, _, w, h, _ = INPUTS[label]
    if arm.startswith('native-'):
        driver = arm.removesuffix('-crf')
        argv = [str(bins / driver), str(w), str(h), str(q) if arm == driver else f'crf:{q}', str(FRAMES), str(source), str(stream), str(recon),
                str(GOPS[gop][0]), '1' if threads == '1' else '0']
    else:
        anchor = arm.removeprefix('x264-').removesuffix('-avx2')
        argv = [str(bins / 'x264'), *x264_options(anchor, q, threads, gop)]
        if arm.endswith('-avx2'):
            argv += ['--asm', AVX2_ONLY]
        argv += ['--input-res', f'{w}x{h}', '--fps', '30', '--input-csp', 'i420', '--input-range', 'tv', '--range', 'tv',
                 '--colorprim', 'bt709', '--transfer', 'bt709', '--colormatrix', 'bt709', '--frames', str(FRAMES),
                 '--no-progress', '-o', str(stream), str(source)]
    return (['taskset', '-c', '0'] if threads == '1' else []) + argv


def takes_crf(driver):
    """Whether a native driver's usage line, printed for a call without arguments, names CRF."""
    return 'crf:' in subprocess.run([str(driver)], capture_output=True, text=True, timeout=60).stderr


def decode_command(ffmpeg, stream, decoded):
    """Strict oracle decode: no pixel-format conversion, no frame-rate change, stop on any error."""
    return [str(ffmpeg), '-nostdin', '-v', 'error', '-xerror', '-err_detect', 'explode', '-hwaccel', 'none',
            '-threads', '1', '-c:v', 'h264', '-i', str(stream), '-an', '-c:v', 'rawvideo', '-pix_fmt', '+yuv420p',
            '-fps_mode', 'passthrough', '-f', 'rawvideo', str(decoded)]


def fresh(*paths):
    for path in paths:
        path.unlink(missing_ok=True)


def produced(path):
    if not path.is_file() or path.stat().st_size == 0:
        raise RuntimeError(f'the call wrote no {path.name}')
    return digest(path)


def run(argv, timeout=900):
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    start = time.perf_counter()
    result = subprocess.run(argv, capture_output=True, text=True, timeout=timeout)
    wall = time.perf_counter() - start
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    if result.returncode != 0:
        raise RuntimeError(f'{Path(argv[0]).name} exited {result.returncode}: {result.stderr[-600:]}')
    cpu = after.ru_utime - before.ru_utime + after.ru_stime - before.ru_stime
    return dict(wall=wall, cpu=cpu, stdout=result.stdout, stderr=result.stderr)


def encode_seconds(arm, call):
    if arm.startswith('native-'):
        return float(call['stdout'].strip())
    match = re.search(rf'encoded {FRAMES} frames, ([0-9.]+) fps', call['stderr'])
    return FRAMES / float(match.group(1)) if match else None


def x264_info(stderr):
    return [line.removeprefix('x264 [info]: ') for line in stderr.splitlines() if line.startswith('x264 [info]: ')]


def i_positions(ffprobe, stream):
    """Presented positions of the stream's I pictures, IDR or not."""
    frames = subprocess.run([str(ffprobe), '-v', 'error', '-select_streams', 'v:0', '-show_entries', 'frame=pict_type',
                             '-of', 'json', str(stream)], capture_output=True, text=True, check=True, timeout=600)
    return [i for i, frame in enumerate(json.loads(frames.stdout)['frames']) if frame.get('pict_type') == 'I']


def plane_errors(source, decoded, w, h):
    import numpy
    frame = w * h * 3 // 2
    a = numpy.fromfile(source, dtype=numpy.uint8)
    b = numpy.fromfile(decoded, dtype=numpy.uint8)
    if a.size != FRAMES * frame or b.size != a.size:
        raise RuntimeError(f'{decoded.name}: {b.size} samples, expected {FRAMES * frame}')
    a = a.reshape(FRAMES, frame).astype(numpy.int64)
    b = b.reshape(FRAMES, frame).astype(numpy.int64)
    luma, chroma = w * h, w * h // 4
    planes = {}
    for plane, (start, end) in dict(y=(0, luma), u=(luma, luma + chroma), v=(luma + chroma, frame)).items():
        sse = int(((a[:, start:end] - b[:, start:end]) ** 2).sum())
        samples = FRAMES * (end - start)
        planes[plane] = dict(sse=sse, psnr=10 * numpy.log10(255 * 255 * samples / sse) if sse else None)
    return planes


def prepare(args):
    import boto3
    import test_oracle
    ffmpeg = str(test_oracle.require(args.oracle_bin / 'ffmpeg', args.oracle_bin / 'ffprobe').ffmpeg)
    clean = {k: v for k, v in os.environ.items() if not k.startswith('R2_')}
    client = boto3.client('s3', endpoint_url=os.environ['R2_ENDPOINT'], aws_access_key_id=os.environ['R2_ACCESS_KEY_ID'],
                          aws_secret_access_key=os.environ['R2_SECRET_ACCESS_KEY'], region_name='auto')
    wanted = {spec[0] for spec in INPUTS.values()}
    keys = {}
    for page in client.get_paginator('list_objects_v2').paginate(Bucket=os.environ['R2_BUCKET']):
        for item in page.get('Contents', []):
            name = item['Key'].rsplit('/', 1)[-1]
            for stem in (name.split('.')[0], hashlib.sha256(name.encode()).hexdigest()):
                if stem in wanted:
                    keys[stem] = item['Key']
    if set(keys) != wanted:
        raise SystemExit('missing reference sources')
    args.work.mkdir(parents=True, exist_ok=True)
    for label, (stem, chain, _, _, prepared) in INPUTS.items():
        original = args.work / 'original'
        client.download_file(os.environ['R2_BUCKET'], keys[stem], str(original))
        if stem not in (digest(original), hashlib.sha256(keys[stem].rsplit('/', 1)[-1].encode()).hexdigest()):
            raise SystemExit(f'source {label} does not match its identity')
        out = args.work / f'{label}.yuv'
        subprocess.run([ffmpeg, '-nostdin', '-v', 'error', '-y', '-i', str(original), '-vf', chain,
                        '-frames:v', str(FRAMES), '-pix_fmt', 'yuv420p', '-f', 'rawvideo', str(out)],
                       check=True, timeout=600, env=clean)
        original.unlink()
        if digest(out) != prepared:
            raise SystemExit(f'prepared {label} does not match its digest')
    print('prepared A to E with matching digests')


def quality(bins, work, natives, gop):
    cells = []
    scratch = work / 'scratch'
    scratch.mkdir(exist_ok=True)
    stream, recon, decoded = scratch / 'q.h264', scratch / 'q.rec', scratch / 'q.yuv'
    for label, (_, _, w, h, _) in INPUTS.items():
        source = work / f'{label}.yuv'
        for q in QUALITY_QPS:
            for arm in [*natives, *(f'x264-{a}' for a in ANCHORS)]:
                for threads in THREADS:
                    fresh(stream, recon, decoded)
                    call = run(command(bins, arm, label, q, threads, source, stream, recon, gop))
                    written = produced(stream)
                    subprocess.run(decode_command(bins / 'ffmpeg', stream, decoded), check=True, timeout=600)
                    cell = dict(input=label, q=q, arm=arm, threads=threads, bytes=stream.stat().st_size,
                                stream=written, decoded=produced(decoded), planes=plane_errors(source, decoded, w, h))
                    if arm.startswith('native-'):
                        cell['reconstruction_matches'] = produced(recon) == cell['decoded']
                    else:
                        cell['x264_info'] = x264_info(call['stderr'])
                        cell['i_positions'] = i_positions(bins / 'ffprobe', stream)
                    cells.append(cell)
            print(f'quality {label} {q}', flush=True)
    return cells


def timing(bins, work, natives, cells, seed, gop):
    expected = {(c['input'], c['q'], c['arm'], c['threads']): c['stream'] for c in cells}
    arms = [*natives, *(f'x264-{a}' for a in TIMED_X264)]
    order = random.Random(seed)
    stream = work / 'scratch' / 't.h264'
    calls = []
    for label in INPUTS:
        source = work / f'{label}.yuv'
        for q in TIMING_QPS:
            for threads in THREADS:
                for round_ in range(RETAINED + 1):
                    shuffled = arms[:]
                    order.shuffle(shuffled)
                    for arm in shuffled:
                        fresh(stream)
                        call = run(command(bins, arm, label, q, threads, source, stream, UNREAD, gop))
                        key = (label, q, arm.removesuffix('-avx2'), threads)
                        written = produced(stream)
                        calls.append(dict(input=label, q=q, arm=arm, threads=threads, warmup=round_ == 0,
                                          wall=call['wall'], cpu=call['cpu'], encode=encode_seconds(arm, call),
                                          stream=written, stream_matches=written == expected[key]))
            print(f'timing {label} {q}', flush=True)
    return calls


def collected(stderr):
    match = re.search(r'Collected : (\d+)', stderr)
    if not match:
        raise RuntimeError('Callgrind reported no instruction total')
    return int(match.group(1))


def profile(bins, work, natives, out, cells, calls, gop):
    """Instruction totals count only calls that wrote the stream their arm writes outside Valgrind.

    Valgrind exposes no AVX-512, so x264 is profiled with its instruction set capped at
    AVX2 and must reproduce a one-thread AVX2-capped timing stream; a native stream must
    equal its one-thread quality stream.
    """
    expected = {}
    for c in cells:
        if c['threads'] == '1' and c['arm'].startswith('native-'):
            expected[(c['input'], c['q'], c['arm'])] = {c['stream']}
    for c in calls:
        if c['threads'] == '1' and c['arm'].endswith('-avx2'):
            expected.setdefault((c['input'], c['q'], c['arm'].removesuffix('-avx2')), set()).add(c['stream'])
    rows = []
    reports = out / 'profiles'
    reports.mkdir(parents=True, exist_ok=True)
    stream = work / 'scratch' / 'p.h264'
    for label in INPUTS:
        source = work / f'{label}.yuv'
        for q in TIMING_QPS:
            for arm in [*natives, *(f'x264-{a}' for a in PROFILED_X264)]:
                keep = arm.startswith('native-')
                argv = command(bins, arm if keep else f'{arm}-avx2', label, q, '1', source, stream, UNREAD, gop)[3:]
                record = reports / f'{arm}-{label}-{q}.callgrind'
                fresh(stream)
                call = run(['valgrind', '--tool=callgrind', '--dump-instr=no',
                            f'--callgrind-out-file={record if keep else os.devnull}', *argv], timeout=3600)
                if produced(stream) not in expected.get((label, q, arm), ()):
                    raise RuntimeError(f'{arm} {label} {q}: the profiled stream differs from the stream it writes outside Valgrind')
                rows.append(dict(input=label, q=q, arm=arm, instructions=collected(call['stderr']),
                                 asm='native' if keep else 'x264 capped at AVX2'))
                if keep:
                    for inclusive in ('yes', 'no'):
                        report = subprocess.run(['callgrind_annotate', f'--inclusive={inclusive}', str(record)],
                                                capture_output=True, text=True, check=True).stdout
                        name = 'inclusive' if inclusive == 'yes' else 'exclusive'
                        (reports / f'{arm}-{label}-{q}.{name}.txt').write_text('\n'.join(report.splitlines()[:120]) + '\n', encoding='utf-8')
                    record.unlink()
            print(f'profile {label} {q}', flush=True)
    return rows


def host():
    model = next((line.split(':', 1)[1].strip() for line in Path('/proc/cpuinfo').read_text(encoding='utf-8').splitlines()
                  if line.startswith('model name')), platform.processor())
    return dict(cpu=model, logical_cpus=os.cpu_count(), load=os.getloadavg(), kernel=platform.release())


def measure(args):
    for sha in [args.candidate, args.baseline]:
        if sha is not None and not SHA.fullmatch(sha):
            raise SystemExit('commit identities must be full lowercase SHA-1 values')
    if not takes_crf(args.bin / 'native-candidate'):
        raise SystemExit('the candidate has a driver without CRF')
    natives = ['native-candidate-crf', 'native-candidate']
    if args.baseline:
        natives += ['native-baseline-crf'] if takes_crf(args.bin / 'native-baseline') else []
        natives += ['native-baseline']
    args.out.mkdir(parents=True, exist_ok=True)
    version = subprocess.run([str(args.bin / 'x264'), '--version'], capture_output=True, text=True, check=True).stdout
    results = dict(method='docs/design/h264-encoder-redesign.md', candidate=args.candidate, baseline=args.baseline,
                   host=host(), x264=version.splitlines()[0], gop=args.gop, complete=False)
    results['quality'] = quality(args.bin, args.work, natives, args.gop)
    failures = [c for c in results['quality'] if c.get('reconstruction_matches') is False]
    for arm in natives:
        streams = {}
        for c in results['quality']:
            if c['arm'] == arm:
                streams.setdefault((c['input'], c['q']), set()).add(c['stream'])
        failures += [dict(arm=arm, input=k[0], q=k[1], reason='worker count changed the stream')
                     for k, v in streams.items() if len(v) != 1]
    if failures:
        (args.out / 'results.json').write_text(json.dumps(results, indent=1), encoding='utf-8')
        raise SystemExit(f'native output failed verification in {len(failures)} cells')
    results['timing'] = timing(args.bin, args.work, natives, results['quality'], args.seed, args.gop)
    if any(not c['stream_matches'] for c in results['timing'] if c['arm'].startswith('native-')):
        raise SystemExit('a timed native call produced a different stream')
    if args.profile:
        results['instructions'] = profile(args.bin, args.work, natives, args.out, results['quality'], results['timing'],
                                          args.gop)
    results['host_after'] = host()
    results['complete'] = True
    (args.out / 'results.json').write_text(json.dumps(results, indent=1), encoding='utf-8')
    summary = summarize(results)
    (args.out / 'summary.json').write_text(json.dumps(summary, indent=1), encoding='utf-8')
    (args.out / 'summary.md').write_text(markdown(summary), encoding='utf-8')


def curve(cells, arm, threads, label, plane):
    points = [(quantizer.quality(dict((p, v['psnr']) for p, v in c['planes'].items()), plane), c['bytes'])
              for c in cells if c['arm'] == arm and c['threads'] == threads and c['input'] == label]
    if len(points) != len(QUALITY_QPS):
        raise ValueError(f'{arm} {threads} {label}: {len(points)} quality points')
    return points


def bd(cells, reference, candidate, threads, label, plane):
    try:
        return quantizer.bd_rate(curve(cells, reference, threads, label, plane),
                                 curve(cells, candidate, '1', label, plane))
    except ValueError:
        return None


def require(kind, found, wanted):
    missing = [key for key in wanted if key not in found]
    if missing:
        more = f' ({len(missing)} cells missing)' if len(missing) > 1 else ''
        raise RuntimeError(f"no {kind} result for {' '.join(map(str, missing[0]))}{more}")


def compare(results, candidate, others):
    """BD-rate, whole-call time and instructions of one native arm against the other arms.

    A missing arm or cell stops the summary, because a mean over the others would hide it.
    """
    cells, arms = results['quality'], [candidate, *others]
    require('quality', {(c['arm'], c['input'], c['q'], c['threads']) for c in cells},
            [(arm, label, q, threads) for arm in arms if not arm.endswith('-avx2')
             for label in INPUTS for q in QUALITY_QPS for threads in THREADS])
    out = dict(bd_rate={}, speed={}, instructions={})
    for arm in others:
        if arm.endswith('-avx2'):
            continue
        for threads in THREADS if arm.startswith('x264-') else ('1',):
            rows = {label: {plane: bd(cells, arm, candidate, threads, label, plane)
                            for plane in quantizer.PLANES} for label in INPUTS}
            rows['mean'] = {plane: statistics.mean(rows[label][plane] for label in INPUTS)
                            if all(rows[label][plane] is not None for label in INPUTS) else None
                            for plane in quantizer.PLANES}
            out['bd_rate'][f'{arm}@{threads}'] = rows
    retained = {}
    for call in results['timing']:
        if not call['warmup']:
            retained.setdefault((call['arm'], call['input'], call['q'], call['threads']), []).append(call['wall'])
    require('timing', retained, [(arm, label, q, threads) for arm in arms for label in INPUTS for q in TIMING_QPS for threads in THREADS])
    for threads in THREADS:
        for arm in sorted(others):
            walls = [statistics.median(retained[(candidate, label, q, threads)]) / statistics.median(retained[(arm, label, q, threads)])
                     for label in INPUTS for q in TIMING_QPS]
            out['speed'][f'{arm}@{threads}'] = dict(wall=statistics.mean(walls), wall_range=[min(walls), max(walls)], cells=len(walls))
    if 'instructions' in results:
        counts = {(r['arm'], r['input'], r['q']): r['instructions'] for r in results['instructions']}
        profiled = [arm for arm in others if arm.startswith('native-') or arm.removeprefix('x264-') in PROFILED_X264]
        require('instruction', counts, [(arm, label, q) for arm in [candidate, *profiled] for label in INPUTS for q in TIMING_QPS])
        for arm in sorted(profiled):
            out['instructions'][arm] = statistics.mean(
                counts[(candidate, label, q)] / counts[(arm, label, q)] for label in INPUTS for q in TIMING_QPS)
    return out


def summarize(results):
    """The comparison with CRF on both sides, and under `fixed_qp` the native encoder at fixed QP."""
    def anchors(names):
        return [f'x264-{name}' for name in names] + [f'x264-{name}-avx2' for name in names if f'{name}-avx2' in TIMED_X264]
    measured = {c['arm'] for c in results['quality']} | {c['arm'] for c in results['timing']}
    summary = dict(candidate=results['candidate'], baseline=results['baseline'], host=results['host'],
                   gop=results['gop'], speed_anchor=SPEED_ANCHOR, bd_anchor=BD_ANCHOR,
                   **compare(results, 'native-candidate-crf',
                             anchors(CRF_ANCHORS) + (['native-baseline-crf'] if 'native-baseline-crf' in measured else [])),
                   fixed_qp=compare(results, 'native-candidate',
                                    anchors(ANCHORS) + (['native-baseline'] if results['baseline'] else [])),
                   x264_i_pictures={})
    for c in results['quality']:
        if 'i_positions' in c:
            positions = summary['x264_i_pictures'].setdefault(c['arm'], {}).setdefault(c['input'], [])
            if c['i_positions'] not in positions:
                positions.append(c['i_positions'])
                positions.sort()
    summary['x264_timing_stream_mismatches'] = sum(
        not c['stream_matches'] for c in results['timing'] if c['arm'].startswith('x264-'))
    return summary


def rate_modes(native, arm):
    """How the native arm and the arm it is compared with choose their quantizers."""
    other = 'CRF' if arm.startswith(('x264-medium', 'native-baseline-crf')) else 'fixed QP'
    return f'{native} / {other}'


def markdown(summary):
    def number(value, sign=True):
        return 'n/a' if value is None else (f'{value:+.2f}' if sign else f'{value:.3f}')
    native, keyint = GOPS[summary['gop']]
    lines = [f"# H.264 encoder against x264 at `{summary['candidate']}`", '',
             f"Host: {summary['host']['cpu']}, {summary['host']['logical_cpus']} logical CPUs.", '',
             f"IDR interval: native {native}, x264 medium anchors {keyint or 'default (250)'}, matched {native}.", '',
             f"## Speed (native time / x264 time; the target is `{summary['speed_anchor']}`, CRF on both sides)", '',
             '| Against | Threads | Whole call | Range | Rate modes (native / other) |', '|---|---|---:|---|---|']
    sides = [('CRF', summary), ('fixed QP', summary['fixed_qp'])]
    for native_rate, side in sides:
        for key, row in side['speed'].items():
            arm, threads = key.split('@')
            lines.append(f"| {arm} | {threads} | {number(row['wall'], False)} | {row['wall_range'][0]:.2f} to "
                         f"{row['wall_range'][1]:.2f} | {rate_modes(native_rate, arm)} |")
    if summary['instructions'] or summary['fixed_qp']['instructions']:
        lines += ['', '## Instructions (native / other, one thread, x264 capped at AVX2)', '',
                  '| Against | Ratio | Rate modes (native / other) |', '|---|---:|---|']
        lines += [f'| {arm} | {ratio:.3f} | {rate_modes(native_rate, arm)} |'
                  for native_rate, side in sides for arm, ratio in side['instructions'].items()]
    lines += ['', f"## BD-rate of the native encoder, percent (the target is `{summary['bd_anchor']}`, CRF on both sides)", '',
              '| Against | Input | Y | U | V | Weighted | Rate modes (native / other) |', '|---|---|---:|---:|---:|---:|---|']
    for native_rate, side in sides:
        for key, rows in side['bd_rate'].items():
            for label, row in rows.items():
                lines.append(f'| {key} | {label} | ' + ' | '.join(number(row[p]) for p in quantizer.PLANES)
                             + f' | {rate_modes(native_rate, key)} |')
    lines += ['', '## Presented positions of x264 I pictures (each input; distinct sets over its quality points and threads)', '',
              '| Anchor | ' + ' | '.join(INPUTS) + ' |', '|---|' + '---:|' * len(INPUTS)]
    for arm, rows in summary['x264_i_pictures'].items():
        lines.append(f'| {arm} | ' + ' | '.join(' / '.join(','.join(map(str, p)) for p in rows.get(label, [])) or 'n/a'
                                               for label in INPUTS) + ' |')
    lines += ['', f"x264 timing calls whose stream differs from its quality call: {summary['x264_timing_stream_mismatches']}."]
    return '\n'.join(lines) + '\n'


def check_result(args):
    if not SHA.fullmatch(args.expected_candidate):
        raise SystemExit('expected candidate requires a full SHA-1')
    results = json.loads(args.results.read_text(encoding='utf-8'))
    if results.get('candidate') != args.expected_candidate:
        raise SystemExit('results belong to another candidate')
    if results.get('complete') is not True:
        raise SystemExit('results are incomplete')
    print('results bound to', args.expected_candidate)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest='command', required=True)
    p = commands.add_parser('prepare')
    p.add_argument('work', type=Path)
    p.add_argument('--oracle-bin', type=Path, required=True)
    p.set_defaults(handler=prepare)
    m = commands.add_parser('measure')
    m.add_argument('work', type=Path)
    m.add_argument('--bin', type=Path, required=True)
    m.add_argument('--out', type=Path, required=True)
    m.add_argument('--candidate', required=True)
    m.add_argument('--baseline')
    m.add_argument('--profile', action='store_true')
    m.add_argument('--seed', type=int, default=0)
    m.add_argument('--gop', choices=sorted(GOPS), default='default')
    m.set_defaults(handler=measure)
    s = commands.add_parser('summarize')
    s.add_argument('results', type=Path)
    s.set_defaults(handler=lambda a: print(markdown(summarize(json.loads(a.results.read_text(encoding='utf-8')))), end=''))
    c = commands.add_parser('check-result')
    c.add_argument('results', type=Path)
    c.add_argument('--expected-candidate', required=True)
    c.set_defaults(handler=check_result)
    args = parser.parse_args()
    args.handler(args)


if __name__ == '__main__':
    main()
