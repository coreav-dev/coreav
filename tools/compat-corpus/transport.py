"""What an MPEG transport stream states beside its decoded output (ITU-T H.222.0)."""
import json

import decoded_output

PACKET = 188
# 100 ms between two clocks (2.7.2), and one second from the arrival of data to its decode time (2.4.2.6).
INTERVAL, DELAY = 9_000, 90_000
# 0.5 s between two program tables (ETSI TR 101 290, 5.2.1).
TABLES = 45_000


def listing(path, ffprobe, env):
    code, data, err = decoded_output.invoke(
        [ffprobe, '-v', 'error', '-f', 'mpegts', '-i', str(path), '-show_programs', '-show_streams',
         '-show_packets', '-show_data_hash', 'sha256', '-of', 'json'], env)
    if code != 0 or err:
        return None
    result = json.loads(data)
    streams = [{k: s.get(k) for k in ('index', 'id', 'codec_name', 'codec_tag', 'tags', 'disposition')}
               for s in result['streams']]
    programs = [{k: p.get(k) for k in ('program_id', 'pmt_pid', 'pcr_pid', 'tags')} for p in result['programs']]
    # The place of a packet among those of other streams is not compared: the clock says whether it is in time.
    packets = [[[p.get(k) for k in ('pts', 'dts', 'flags', 'data_hash')] for p in result['packets']
                if p['stream_index'] == s['index']] for s in result['streams']]
    return streams, programs, packets


def ticks(field):
    return (field[0] >> 1 & 7) << 30 | field[1] << 22 | field[2] >> 1 << 15 | field[3] << 7 | field[4] >> 1


def misread(packet, payload, kind):
    """What is wrong with a packet of a program table, or `None`. CoreAV and the pinned FFmpeg write one section
    that is in force, whole in one packet, with only stuffing after it (2.4.4)."""
    if packet[1] & 128 or packet[3] & 192:
        return 'a table marked as damaged or scrambled'
    end = 4 + (int.from_bytes(payload[2:4], 'big') & 0xfff)
    if not packet[1] & 64 or len(payload) < max(end, 9) or payload[0]:
        return 'a table split over packets'
    if payload[end:].strip(b'\xff'):
        return 'a second table in a packet'
    crc = 0xffffffff
    for byte in payload[1:end]:
        crc ^= byte << 24
        for _ in range(8):
            crc = (crc << 1 ^ (0x04c11db7 if crc >> 31 else 0)) & 0xffffffff
    if crc:
        return 'a wrong table checksum'
    if payload[1] != kind:
        return 'a wrong table ID'
    if not payload[6] & 1:
        return 'a table not yet in force'
    if payload[7] or payload[8]:
        return 'a table of several sections'
    return None


def tables(path, program_map):
    """What is wrong with the program association and map tables, or `None`, and the longest time by the clock
    without one of them. Each has to stay as it is first, which is what FFprobe reads."""
    data = path.read_bytes()
    clocks, seen, first = [], {0: [], program_map: []}, {}
    for at in range(0, len(data), PACKET):
        packet = data[at:at + PACKET]
        pid, control = (packet[1] & 31) << 8 | packet[2], packet[3] >> 4 & 3
        adapted = packet[4] if control & 2 else 0
        if adapted and packet[5] & 16:
            clocks.append(int.from_bytes(packet[6:10], 'big') << 1 | packet[10] >> 7)
        if pid not in seen or not control & 1:
            continue
        payload = packet[5 + adapted if control & 2 else 4:]
        wrong = misread(packet, payload, 2 if pid else 0)
        if wrong is None and first.setdefault(pid, payload.rstrip(b'\xff')) != payload.rstrip(b'\xff'):
            wrong = 'a table that changes'
        if wrong:
            return wrong, None
        seen[pid].append(max(len(clocks) - 1, 0))
    if not clocks or not all(seen.values()):
        return 'a missing table', None
    times = [[clocks[0], *(clocks[index] for index in found), clocks[-1]] for found in seen.values()]
    return None, max(b - a for found in times for a, b in zip(found, found[1:]))


def clocked(path, program):
    """Whether data comes before the first clock, the longest and the shortest time between two clocks, the
    least and the most time from the arrival of data to its decode time, and the random access marks of each
    stream with whether an H.264 IDR picture is there."""
    data = path.read_bytes()
    if not data or len(data) % PACKET or any(data[i] != 0x47 for i in range(0, len(data), PACKET)):
        return None
    clocks, leads, units, starts, early = [], [], {}, {}, False
    for at in range(0, len(data), PACKET):
        packet = data[at:at + PACKET]
        pid, control = (packet[1] & 31) << 8 | packet[2], packet[3] >> 4 & 3
        adapted = packet[4] if control & 2 else 0
        if pid == program and adapted and packet[5] & 16:
            clocks.append(int.from_bytes(packet[6:10], 'big') << 1 | packet[10] >> 7)
        payload = packet[5 + adapted if control & 2 else 4:] if control & 1 else b''
        if packet[1] & 64 and payload[:3] == b'\0\0\1':
            starts[pid] = ticks(payload[14:19] if payload[7] >> 6 == 3 else payload[9:14])
            units.setdefault(pid, []).append([bool(adapted and packet[5] & 64), bytearray()])
        if payload and pid in starts:
            units[pid][-1][1] += payload
            if clocks:
                leads.append(starts[pid] - clocks[-1])
            else:
                early = True
    if not leads:
        return None
    intervals = [b - a for a, b in zip(clocks, clocks[1:])]
    marks = {pid: [(mark, any(unit[i + 3:i + 4] and unit[i + 3] & 31 == 5 for i in codes(unit)))
                   for mark, unit in found] for pid, found in units.items()}
    return early, max(intervals, default=0), min(intervals, default=1), min(leads), max(leads), marks


def codes(unit):
    at = unit.find(b'\0\0\1')
    while at >= 0:
        yield at
        at = unit.find(b'\0\0\1', at + 3)


def compare(mine, reference, ffprobe, env):
    """Whether `mine` states what `reference` does. It may keep rules of H.222.0 that the reference breaks: a
    clock often enough, and data in time."""
    ours, theirs = listing(mine, ffprobe, env), listing(reference, ffprobe, env)
    if theirs is None or len(theirs[1]) != 1:
        return 'unverified', 'reference transport stream'
    if ours is None or ours[:2] != theirs[:2]:
        return 'failed', 'transport streams or tags'
    if ours[2] != theirs[2]:
        return 'failed', 'transport packets'
    program = theirs[1][0]['pcr_pid']
    actual, expected = clocked(mine, program), clocked(reference, program)
    if expected is None:
        return 'unverified', 'reference clock'
    if actual is None or actual[0] and not expected[0]:
        return 'failed', 'transport clock'
    _, longest, shortest, least, most, marks = actual
    if longest > max(INTERVAL, expected[1]) or shortest <= 0:
        return 'failed', 'transport clock interval'
    if least < min(1, expected[3]) or most > max(DELAY, expected[4]):
        return 'failed', 'transport arrival'
    if set(marks) != set(expected[5]):
        return 'failed', 'transport streams or tags'
    program_map = theirs[1][0]['pmt_pid']
    wrong, rarest = tables(reference, program_map)
    if wrong:
        return 'unverified', f'reference program tables: {wrong}'
    wrong, longest = tables(mine, program_map)
    if wrong or longest > max(TABLES, rarest):
        return 'failed', f"transport program tables: {wrong or 'too far apart'}"
    video = {int(s['id'], 16) for s in theirs[0] if s['codec_name'] == 'h264'}
    for pid, found in marks.items():
        wanted = expected[5][pid]
        if pid not in video:
            if {mark for mark, _ in found} != {mark for mark, _ in wanted}:
                return 'failed', 'random access marks'
        # FFmpeg also marks some I pictures that are not IDR pictures.
        elif any(idr and not mark for mark, idr in found) or len(found) != len(wanted) or any(
                mark and not theirs for (mark, _), (theirs, _) in zip(found, wanted)):
            return 'failed', 'random access marks'
    return 'verified', 'exact transport packets'
