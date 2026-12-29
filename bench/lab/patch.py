"""Lab only: count the time inside the CRF activity pass. patch.py TREE DRIVER"""
import sys
from pathlib import Path
tree, driver = Path(sys.argv[1]), Path(sys.argv[2])
crate = tree / 'crates/coreav-h264-encoder'
rate = crate / 'src/rate.rs'
s = rate.read_text()
start = '    let lab = std::time::Instant::now();\n'
stop = '    PASS_NS.fetch_add(lab.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);\n'
api = crate / 'src/api.rs'
t = api.read_text()
call = 'Some(crate::rate::activity(picture.y)?)'
if call in t:
    assert t.count(call) == 1
    api.write_text(t.replace(call, '{ let lab = std::time::Instant::now(); let activity = crate::rate::activity(picture.y)?; crate::rate::PASS_NS.fetch_add(lab.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed); Some(activity) }'))
elif 'match activity(luma)? {' in s:
    assert s.count('match activity(luma)? {') == 1
    s = s.replace('match activity(luma)? {', 'match { let lab = std::time::Instant::now(); let activity = activity(luma)?; PASS_NS.fetch_add(lab.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed); activity } {')
else:
    assert s.count('    let mut sad = 0u64;\n') == 1
    s = s.replace('    let mut sad = 0u64;\n', start + '    let mut sad = 0u64;\n').replace('    let correction = match activity {', stop + '    let correction = match activity {')
rate.write_text(s + '\npub static PASS_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);\n')
lib = crate / 'src/lib.rs'
lib.write_text(lib.read_text() + '\n#[cfg(feature = "full")]\npub use rate::PASS_NS;\n')
d = driver.read_text()
assert d.count('println!("{seconds}");') == 1
(crate / 'examples/x264_reference.rs').write_text(d.replace('println!("{seconds}");',
    'println!("{seconds} {}", coreav_h264_encoder::PASS_NS.load(std::sync::atomic::Ordering::Relaxed));'))
