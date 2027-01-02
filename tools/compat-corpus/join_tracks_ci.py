"""Current fixture CI policy for the joins of `coreav join`, which place each
file by its video and its audio. Never use this adapter to judge a frozen
round.

The registered oracle moves both tracks of a file by one offset, that of its
video, which starts at a whole tick. Here the audio is judged at the offset
the manifest states for it, which can lie between two of those ticks: less
than one before the video's.
Everything else is judged by the registered oracle.
"""
import contextlib
from pathlib import Path
import sys

HERE = Path(__file__).resolve().parent
sys.path[:0] = [str(HERE), str(HERE.parents[1] / 'scripts')]

import join_check

REGISTERED = join_check.check


def audio_inputs(entry):
    """The inputs at the offsets of their audio."""
    return [{**item, 'offset': item.get('audio_offset') or item['offset']} for item in entry['inputs']]


@contextlib.contextmanager
def audio_at_its_own_offset(entry):
    """The registered oracle, which reads the audio of `entry` at its offset."""
    names = ('compare_packets', 'edit_evidence', 'check_ends', 'several_audio')
    registered = {name: getattr(join_check, name) for name in names}
    inputs = audio_inputs(entry)
    offsets = [join_check.cc.fraction(item['offset']) for item in inputs]

    def compare_packets(kind, in_lists, given, *rest):
        return registered['compare_packets'](kind, in_lists, offsets if kind == 'audio' else given, *rest)

    def edit_evidence(ffprobe, given, key, *rest):
        return registered['edit_evidence'](ffprobe, inputs if key == 'audio_stream' else given, key, *rest)

    def check_ends(ffprobe, given, kinds, output, headers, found):
        for items, audio in ((given, False), (inputs, True)):
            ends = []
            registered['check_ends'](ffprobe, items, kinds, output, headers, ends)
            found.extend(item for item in ends if item[0].startswith('audio:') == audio)

    def several_audio(segments, parts, *rest):
        if not segments:
            parts = [(path, item, offset) for (path, item, _), offset in zip(parts, offsets)]
        return registered['several_audio'](segments, parts, *rest)

    for function in (compare_packets, edit_evidence, check_ends, several_audio):
        setattr(join_check, function.__name__, function)
    try:
        yield
    finally:
        for name, function in registered.items():
            setattr(join_check, name, function)


def displaced(entry):
    """The inputs whose audio is stated elsewhere than less than a tick of the
    video before the video's offset."""
    ticks = join_check.cc.headers(entry['output'])['traks'][0]['mdhd'][0]
    ahead = [join_check.cc.fraction(item['offset']) - join_check.cc.fraction(audio['offset'])
             for item, audio in zip(entry['inputs'], audio_inputs(entry))]
    return [f'audio: input {n} is {float(by):.6f} s before its video\'s offset, not less than a tick'
            for n, by in enumerate(ahead) if not 0 <= by * ticks < 1]


def current_check(entry, ffprobe, *args, **options):
    if entry.get('source'):
        return REGISTERED(entry, ffprobe, *args, **options)
    with audio_at_its_own_offset(entry):
        problems, *rest = REGISTERED(entry, ffprobe, *args, **options)
    return problems + displaced(entry), *rest


def main():
    join_check.check = current_check
    return join_check.main()


if __name__ == '__main__':
    sys.exit(main())
