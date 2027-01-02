"""cases.py MAIN TRIAL ORACLE_DIR OUT SHARD SHARDS: cuts of H.264 development recordings at keyframes with earlier pictures behind them, encoded and decoded by three programs."""
import collections, hashlib, json, os, pathlib, shutil, subprocess, sys, tempfile
sys.path.insert(0, 'tools/compat-corpus'); sys.path.insert(0, 'scripts')
import round_files
B = {'main': sys.argv[1], 'trial': sys.argv[2]}; O, OUT = pathlib.Path(sys.argv[3]), pathlib.Path(sys.argv[4]); SHARD, SHARDS = int(sys.argv[5]), int(sys.argv[6])
FF, FP = str(O / 'ffmpeg'), str(O / 'ffprobe')
EXT = {'mp4', 'mov', 'm4v', '3gp', 'mkv', 'ts', 'm2ts', 'mts', 'flv'}
env = {k: v for k, v in os.environ.items() if not k.startswith('R2_')}; env['COREAV_FALLBACK'] = '/nonexistent'
def sh(*c, cwd=None, t=600): return subprocess.run(c, cwd=cwd, capture_output=True, stdin=subprocess.DEVNULL, env=env, timeout=t)
def packets(f, *x):
    r = sh(FP, '-v', 'error', *x, '-select_streams', 'v:0', '-show_entries', 'stream=codec_name,profile,pix_fmt,field_order,has_b_frames,width,height,r_frame_rate,time_base:packet=pts,pts_time,flags', '-of', 'json', str(f))
    try: d = json.loads(r.stdout)
    except ValueError: return None, []
    return (d.get('streams') or [None])[0], d.get('packets', [])
def leading(p, i):
    n = 0
    k = p[i].get('pts')
    for q in p[i + 1:]:
        if q.get('pts') is None or k is not None and q['pts'] < k: n += 1
        else: break
    return n
def one(f, name, args):
    d = pathlib.Path(tempfile.mkdtemp(dir=f.parent))
    try:
        r = sh(*({'ffmpeg': [FF, '-nostdin']}.get(name) or [B[name], 'ffmpeg']), '-v', 'error', '-y', '-i', '../' + f.name, '-an', *args, cwd=d, t=1200)
        if r.returncode: return {'rc': r.returncode, 'err': r.stderr.decode(errors='replace')[:300]}
        o = next(d.iterdir()); s, p = packets(o) if o.suffix == '.mp4' else (None, [])
        return {'rc': 0, 'md5': hashlib.md5(o.read_bytes()).hexdigest(), 'size': o.stat().st_size, 'ticks': sorted(q['pts'] for q in p if 'pts' in q), 'clock': s and [s['time_base'], s['r_frame_rate']]}
    except subprocess.TimeoutExpired: return {'rc': 'timeout'}
    finally: shutil.rmtree(d, ignore_errors=True)
def verdict(a, b):
    if b['rc'] != 0: return 'FFmpeg fails'
    if a['rc'] != 0: return f"exit {a['rc']}"
    if b['ticks']: return 'equal' if (a['ticks'], a['clock']) == (b['ticks'], b['clock']) else 'count %+d' % (len(a['ticks']) - len(b['ticks'])) if len(a['ticks']) != len(b['ticks']) else 'ticks differ'
    return 'equal' if a['md5'] == b['md5'] else 'differs, size %+d' % (a['size'] - b['size'])
pool = round_files.pool()
size, etag = pool.head('corpus/v1/manifest.json'); files = json.loads(pool.get('corpus/v1/manifest.json', size, etag))['files']; pool.close()
rows = [e for e in files if e.get('holdout') is False and e['ext'] in EXT and e['size'] < 400_000_000]
rows.sort(key=lambda e: e['sha256']); print('selected', collections.Counter((e['category'], e['ext']) for e in rows))
OUT.mkdir(parents=True, exist_ok=True); details = open(OUT / 'details.jsonl', 'w'); seen, counts = collections.Counter(), collections.Counter()
for e in rows[SHARD::SHARDS]:
    d = pathlib.Path(tempfile.mkdtemp())
    try:
        for _ in range(4):
            fresh = round_files.pool()
            try: src = round_files.fetch_one(fresh, {k: e[k] for k in ('sha256', 'ext', 'size', 'key')}, d); break
            except (Exception, SystemExit) as error: failed = type(error).__name__
            finally: fresh.close()
        else: seen['fetch ' + failed] += 1; continue
        s, p = packets(src, '-read_intervals', '%+120')
        if not s or s.get('codec_name') != 'h264': seen['not H.264'] += 1; continue
        keys = [i for i, q in enumerate(p) if i and 'K' in q.get('flags', '')]
        open_ = [i for i in keys if leading(p, i)]
        seen['H.264, field order ' + str(s.get('field_order')) + (', open groups' if open_ else ', closed' if keys else ', one keyframe')] += 1
        pick = [open_[j] for j in sorted({0, len(open_) // 2, len(open_) - 1})] if open_ else []
        for i in pick:
            for g in ('mkv', 'mp4'):
                c = d / f'c.{g}'; t = p[i].get('pts_time')
                if t is None: continue
                r = sh(FF, '-nostdin', '-v', 'error', '-y', '-ss', str(float(t) + 0.0005), '-i', str(src), '-t', '5', '-map', '0:v:0', '-c', 'copy', str(c))
                if r.returncode: seen['cut fails'] += 1; continue
                _, q = packets(c); rec = {'id': e['sha256'], 'category': e['category'], 'ext': e['ext'], 'stream': s, 'cut': g, 'at': t, 'leading': leading(q, 0) if q else None, 'packets': len(q), 'out': {}}
                for case, args in (('mp4', ['-c:v', 'libx264', '-preset', 'ultrafast', 'o.mp4']), ('raw', ['-f', 'rawvideo', '-pix_fmt', 'yuv420p', 'o.yuv'])):
                    o = {n: one(c, n, args) for n in ('main', 'trial', 'ffmpeg')}; rec['out'][case] = o
                    counts[g, case, 'leading' if rec['leading'] else 'none', s.get('field_order'), verdict(o['main'], o['ffmpeg']), verdict(o['trial'], o['ffmpeg']), 'same bytes' if o['main'].get('md5') and o['main'].get('md5') == o['trial'].get('md5') else '', (o['trial'].get('err') or '').split('ffmpeg: ')[-1][:150].strip()] += 1
                details.write(json.dumps(rec) + '\n'); details.flush(); c.unlink()
    except subprocess.TimeoutExpired: seen['timeout'] += 1
    finally: shutil.rmtree(d, ignore_errors=True)
details.close()
for k, v in sorted(seen.items()): print('FILES', k, v, sep='\t')
for k, v in sorted(counts.items(), key=str): print('CUTS', v, *k, sep='\t')
