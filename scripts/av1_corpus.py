#!/usr/bin/env python3
"""Bar C2 of docs/design/av1-decoder.md: the AV1 files of corpus v1 through
CoreAV's native AV1 backend, by the method of bar 1 of docs/design/decode.md.

    av1_corpus.py fetch --dest DIR --shard I/N
        With the corpus store's read-only credentials: the `real` files of
        corpus v1 with an AV1 video stream and no encryption (Common
        Encryption samples are not AV1 until decrypted), in SHA-256 order,
        every Nth from the
        Ith, fetched into DIR as SHA256.EXT and checked against the SHA-256
        of the manifest.

    av1_corpus.py run --files DIR --decode-oracle PATH --ffmpeg PATH
                      --ffprobe PATH --out FILE [--timeout SECONDS]
        Needs no credentials. Of each file whose default video stream (the
        one bar 1 compares) is AV1, the others recorded as `other_codec`
        and counted in neither denominator, the first 120 packets go through
        `decode-oracle --backend native`; the frames it returns below the
        cutoff must equal, in order, the first as many frames of the pinned
        FFmpeg's `framemd5` of the stream (scripts/thumbnail_oracle.py). A
        file CoreAV fails to decode, gets no frame from or does not finish
        within the timeout disagrees in full. Writes one record per file,
        named by its SHA-256, and prints the counts.

    av1_corpus.py summarize --records DIR --shards N
        Fails unless the records of every shard are there and every stream
        and every compared frame agrees.
"""
import argparse
import json
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'scripts'))
import test_oracle  # noqa: E402
import thumbnail_oracle  # noqa: E402

EXTS = ('mp4', 'mov', 'm4v', 'mkv', 'webm')


def shard(value):
    index, _, count = value.partition('/')
    index, count = int(index), int(count)
    if not 0 <= index < count:
        raise SystemExit(f'invalid shard {value}')
    return index, count


def selected(manifest):
    """The unencrypted `real` files of the manifest whose video is AV1, by
    SHA-256."""
    files = [e for e in manifest
             if e.get('set') == 'real' and 'v:av1' in e.get('tags', ()) and 'encrypted' not in e.get('tags', ())
             and e.get('ext') in EXTS]
    for e in files:
        key = e.get('key')
        if not isinstance(key, str) or not key or '..' in key.split('/'):
            raise SystemExit('a manifest entry has an invalid object key')
    return sorted(files, key=lambda e: e['sha256'])


def fetch(args):
    sys.path.insert(0, str(ROOT / 'tools/compat-corpus'))
    import round_files
    index, count = shard(args.shard)
    files = selected(round_files.manifest('v1', None))
    if not files:
        raise SystemExit('the manifest has no AV1 file')
    wanted = [dict(e, family=e.get('family', 'av1'),
                   key=e['key'] if e['key'].startswith('corpus/') else f"corpus/v1/{e['key']}")
              for e in files[index::count]]
    round_files.fetch(wanted, pathlib.Path(args.dest))
    print(json.dumps({'selected': len(files), 'fetched': len(wanted)}))


def default_video_codec(path, args):
    """The codec of the video stream FFmpeg and CoreAV decode by default
    (scripts/thumbnail_oracle.py, `default_video`) and None, or None and
    why the probe does not name one."""
    stream = thumbnail_oracle.default_video(path, args.ffmpeg, args.ffprobe)
    if stream is None:
        return None, 'no default video stream'
    try:
        r = subprocess.run([args.ffprobe, '-v', 'error', '-select_streams', str(stream), '-show_entries',
                            'stream=codec_name', '-of', 'json', str(path)], capture_output=True,
                           text=True, timeout=120, check=False, env=thumbnail_oracle.ENV)
    except subprocess.TimeoutExpired:
        return None, 'timeout'
    try:
        streams = json.loads(r.stdout or '{}').get('streams', [])
    except ValueError:
        streams = []
    codec = streams[0].get('codec_name') if len(streams) == 1 else None
    if r.returncode == 0 and isinstance(codec, str) and re.fullmatch(r'[a-z0-9_]+', codec):
        return codec, None
    return None, f'exit {r.returncode}, {len(streams)} streams'


def frames(path, args):
    """Bar 1's comparison of one file, with a time limit on CoreAV's side.
    A file whose default video stream the probe names as another codec is
    `other_codec` and counts in neither denominator; one the probe names no
    codec for is `probe_failed` and disagrees."""
    ext = path.suffix.lstrip('.').lower()
    codec, failure = default_video_codec(path, args)
    if codec is None:
        return {'status': 'probe_failed', 'compared': 0, 'equal': 0, 'probe': failure}
    if codec != 'av1':
        return {'status': 'other_codec', 'compared': 0, 'equal': 0, 'codec': codec}
    try:
        r = subprocess.run([args.decode_oracle, str(path), '--packets', str(thumbnail_oracle.PACKETS),
                            '--backend', 'native'], capture_output=True, timeout=args.timeout,
                           env=thumbnail_oracle.ENV)
        ours = json.loads(r.stdout)
    except subprocess.TimeoutExpired:
        ours = {'error': 'timeout'}
    except ValueError:
        ours = {'error': 'no JSON output'}
    if 'error' in ours:
        stream = thumbnail_oracle.default_video(path, args.ffmpeg, args.ffprobe)
        theirs = [] if stream is None else thumbnail_oracle.framemd5(
            args.ffmpeg, args.ffprobe, path, ext, stream, thumbnail_oracle.PACKETS, 'native')
        status = 'timeout' if ours['error'] == 'timeout' else 'decode_failed'
        # CoreAV's errors carry static reasons, never bytes of the file.
        return {'status': status, 'compared': len(theirs), 'equal': 0, 'error': str(ours['error'])[:300]}
    cutoff = ours['cutoff']
    mine = [f for f in ours['frames'] if cutoff is None or (f['pts'] is not None and f['pts'] < cutoff)]
    if not mine:
        theirs = thumbnail_oracle.framemd5(args.ffmpeg, args.ffprobe, path, ext, ours['stream_index'],
                                           thumbnail_oracle.PACKETS, 'native')
        return {'status': 'no_frames', 'compared': len(theirs), 'equal': 0}
    theirs = thumbnail_oracle.framemd5(args.ffmpeg, args.ffprobe, path, ext, ours['stream_index'],
                                       len(mine), 'native')
    equal = sum(1 for a, b in zip(mine, theirs) if a['md5'] == b)
    agree = equal == len(mine) and len(theirs) >= len(mine)
    return {'status': 'agree' if agree else 'disagree', 'compared': len(mine), 'equal': equal,
            'format': mine[0].get('format')}


def run(args):
    qualified = test_oracle.require(args.ffmpeg, args.ffprobe)
    args.ffmpeg, args.ffprobe = str(qualified.ffmpeg), str(qualified.ffprobe)
    listing = json.loads((pathlib.Path(args.files) / 'files.json').read_text())
    records = []
    for entry in listing:
        record = {'sha256': entry['sha256'], **frames(pathlib.Path(entry['path']), args)}
        records.append(record)
        print(json.dumps(record), flush=True)
    pathlib.Path(args.out).write_text(json.dumps({'files': len(listing), 'records': records}, indent=1) + '\n')
    print(json.dumps(counts(records)))


def counts(records):
    records = [r for r in records if r['status'] != 'other_codec']
    return {
        'streams': len(records),
        'streams_agreeing': sum(r['status'] == 'agree' for r in records),
        'frames': sum(r['compared'] for r in records),
        'frames_agreeing': sum(r['equal'] for r in records if r['status'] in ('agree', 'disagree')),
    }


def summarize(args):
    paths = [pathlib.Path(args.records) / f'shard-{i}.json' for i in range(args.shards)]
    found = sorted(pathlib.Path(args.records).glob('*.json'))
    if found != sorted(paths):
        raise SystemExit(f'{len(found)} records, not shard-0.json to shard-{args.shards - 1}.json')
    records = []
    for path in paths:
        data = json.loads(path.read_text())
        if len(data['records']) != data['files']:
            raise SystemExit(f'{path.name}: {len(data["records"])} records of {data["files"]} files')
        records += data['records']
    total = counts(records)
    print(json.dumps(total))
    for r in records:
        if r['status'] not in ('agree', 'other_codec'):
            print(f"{r['sha256'][:12]}: {r['status']}, {r['equal']} of {r['compared']} frames equal"
                  + ''.join(f": {r[k]}" for k in ('error', 'probe') if r.get(k)))
    print(f"{sum(r['status'] == 'other_codec' for r in records)} files whose default video stream is not AV1")
    if not total['streams'] or total['streams_agreeing'] != total['streams'] or total['frames_agreeing'] != total['frames']:
        return 1
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest='command', required=True)
    p = commands.add_parser('fetch')
    p.add_argument('--dest', required=True)
    p.add_argument('--shard', required=True)
    p = commands.add_parser('run')
    p.add_argument('--files', required=True)
    p.add_argument('--decode-oracle', required=True)
    p.add_argument('--ffmpeg', required=True)
    p.add_argument('--ffprobe', required=True)
    p.add_argument('--out', required=True)
    p.add_argument('--timeout', type=int, default=1800)
    p = commands.add_parser('summarize')
    p.add_argument('--records', required=True)
    p.add_argument('--shards', type=int, required=True)
    args = parser.parse_args()
    return {'fetch': fetch, 'run': run, 'summarize': summarize}[args.command](args) or 0


if __name__ == '__main__':
    sys.exit(main())
