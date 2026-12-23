"""scripts/av1_corpus.py: which files bar C2 takes and when its summary passes."""
import json
import pathlib
import subprocess
import sys
import tempfile
import types
import unittest
from unittest import mock

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1]))
import av1_corpus  # noqa: E402


def entry(sha, tags=('v:av1',), set_='real', ext='mp4', key='a/b.mp4'):
    return {'sha256': sha, 'tags': list(tags), 'set': set_, 'ext': ext, 'key': key, 'size': 1}


class Selection(unittest.TestCase):
    def test_takes_unencrypted_real_av1_files_in_sha256_order(self):
        files = av1_corpus.selected([
            entry('c'), entry('a', ext='webm'), entry('b', tags=('v:vp9',)), entry('d', set_='edge'),
            entry('e', ext='avif'), entry('f', tags=('v:av1', 'encrypted')),
        ])
        self.assertEqual([e['sha256'] for e in files], ['a', 'c'])

    def test_refuses_a_key_that_leaves_the_corpus(self):
        with self.assertRaises(SystemExit):
            av1_corpus.selected([entry('a', key='../x')])

    def test_shards_are_checked(self):
        self.assertEqual(av1_corpus.shard('3/8'), (3, 8))
        with self.assertRaises(SystemExit):
            av1_corpus.shard('8/8')


class Probe(unittest.TestCase):
    args = types.SimpleNamespace(ffmpeg='ffmpeg', ffprobe='ffprobe')

    def status(self, default, probe):
        with mock.patch.object(av1_corpus.thumbnail_oracle, 'default_video', return_value=default), \
                mock.patch.object(av1_corpus.subprocess, 'run', return_value=probe):
            return av1_corpus.frames(pathlib.Path('x.mp4'), self.args)['status']

    def test_only_a_named_other_codec_is_excluded(self):
        named = '{"streams": [{"codec_name": "h264", "side_data_list": [{}]}]}'
        self.assertEqual(self.status(0, subprocess.CompletedProcess([], 0, named, '')), 'other_codec')
        for default, probe in ((0, subprocess.CompletedProcess([], 1, '', 'failed')),
                               (0, subprocess.CompletedProcess([], 0, '', '')),
                               (0, subprocess.CompletedProcess([], 0, '{"streams": [{}]}', '')),
                               (None, None)):
            self.assertEqual(self.status(default, probe), 'probe_failed')


class Workflow(unittest.TestCase):
    def test_the_summary_step_fails_when_the_summary_fails(self):
        text = (pathlib.Path(__file__).resolve().parents[2] / '.github/workflows/av1-corpus.yml').read_text()
        step = text[text.index('Require every shard'):]
        self.assertIn('set -euo pipefail', step.split('av1_corpus.py summarize')[0])


class Summary(unittest.TestCase):
    def summarize(self, shards, expected=2):
        with tempfile.TemporaryDirectory() as d:
            for i, records in enumerate(shards):
                files = len(records) if not isinstance(records, tuple) else records[0]
                records = records if not isinstance(records, tuple) else records[1]
                (pathlib.Path(d) / f'shard-{i}.json').write_text(json.dumps({'files': files, 'records': records}))
            args = type('Args', (), {'records': d, 'shards': expected})
            try:
                return av1_corpus.summarize(args)
            except SystemExit:
                return 'refused'

    agree = {'sha256': 'a' * 64, 'status': 'agree', 'compared': 3, 'equal': 3}

    def test_passes_only_when_every_stream_and_frame_agrees(self):
        self.assertEqual(self.summarize([[self.agree], [self.agree]]), 0)
        for bad in ({'status': 'disagree', 'compared': 3, 'equal': 2},
                    {'status': 'decode_failed', 'compared': 3, 'equal': 0},
                    {'status': 'timeout', 'compared': 0, 'equal': 0},
                    {'status': 'no_frames', 'compared': 5, 'equal': 0},
                    {'status': 'probe_failed', 'compared': 0, 'equal': 0}):
            self.assertEqual(self.summarize([[self.agree], [dict(self.agree, **bad)]]), 1, bad)

    def test_refuses_a_missing_shard_or_record(self):
        self.assertEqual(self.summarize([[self.agree]]), 'refused')
        self.assertEqual(self.summarize([[self.agree], (2, [self.agree])]), 'refused')

    def test_refuses_another_file_in_place_of_a_shard(self):
        with tempfile.TemporaryDirectory() as d:
            for name in ('shard-0.json', 'backup.json'):
                (pathlib.Path(d) / name).write_text(json.dumps({'files': 1, 'records': [self.agree]}))
            with self.assertRaises(SystemExit):
                av1_corpus.summarize(type('Args', (), {'records': d, 'shards': 2}))

    def test_fails_with_no_file(self):
        self.assertEqual(self.summarize([[], []]), 1)

    def test_a_file_whose_default_video_is_not_av1_counts_in_neither_denominator(self):
        other = dict(self.agree, status='other_codec', compared=0, equal=0)
        self.assertEqual(self.summarize([[self.agree], [other]]), 0)
        self.assertEqual(self.summarize([[other], [other]]), 1)


if __name__ == '__main__':
    unittest.main()
