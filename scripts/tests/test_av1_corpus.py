"""scripts/av1_corpus.py: which files bar C2 takes and when its summary passes."""
import json
import pathlib
import sys
import tempfile
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1]))
import av1_corpus  # noqa: E402


def entry(sha, tags=('v:av1',), set_='real', ext='mp4', key='a/b.mp4'):
    return {'sha256': sha, 'tags': list(tags), 'set': set_, 'ext': ext, 'key': key, 'size': 1}


class Selection(unittest.TestCase):
    def test_takes_real_av1_files_in_sha256_order(self):
        files = av1_corpus.selected([
            entry('c'), entry('a', ext='webm'), entry('b', tags=('v:vp9',)), entry('d', set_='edge'),
            entry('e', ext='avif'),
        ])
        self.assertEqual([e['sha256'] for e in files], ['a', 'c'])

    def test_refuses_a_key_that_leaves_the_corpus(self):
        with self.assertRaises(SystemExit):
            av1_corpus.selected([entry('a', key='../x')])

    def test_shards_are_checked(self):
        self.assertEqual(av1_corpus.shard('3/8'), (3, 8))
        with self.assertRaises(SystemExit):
            av1_corpus.shard('8/8')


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
                    {'status': 'no_frames', 'compared': 5, 'equal': 0}):
            self.assertEqual(self.summarize([[self.agree], [dict(self.agree, **bad)]]), 1, bad)

    def test_refuses_a_missing_shard_or_record(self):
        self.assertEqual(self.summarize([[self.agree]]), 'refused')
        self.assertEqual(self.summarize([[self.agree], (2, [self.agree])]), 'refused')

    def test_fails_with_no_file(self):
        self.assertEqual(self.summarize([[], []]), 1)

    def test_a_file_whose_default_video_is_not_av1_counts_in_neither_denominator(self):
        other = dict(self.agree, status='other_codec', compared=0, equal=0)
        self.assertEqual(self.summarize([[self.agree], [other]]), 0)
        self.assertEqual(self.summarize([[other], [other]]), 1)


if __name__ == '__main__':
    unittest.main()
