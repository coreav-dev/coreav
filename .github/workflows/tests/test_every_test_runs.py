"""Every integration test that isn't ignored runs in CI.

A test behind `cfg(feature = "...")` isn't there in a build without the feature.
The job then passes without it, also when it was the last test of its file."""
import collections
import fnmatch
import json
import pathlib
import re
import shlex
import tomllib
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[3]
AUTOMATIC = ('pull_request', 'merge_group', 'push', 'schedule')
SYSTEMS = {'ubuntu': ('linux', 'x86_64'), 'macos': ('macos', 'aarch64'), 'windows': ('windows', 'x86_64')}
SELECTORS = ('--lib', '--bins', '--bin', '--doc', '--examples', '--example', '--benches', '--bench')
VALUES = ('--target', '--target-dir', '--profile', '--message-format', '-j', '--jobs', '--color', '--test-threads')
# Files that no `cargo test` command of a workflow runs, each with the reason.
EXCEPTIONS = {
    'crates/coreav-frame/tests/speed.rs': 'measures time; run by hand',
    'crates/coreav-thumbnail/tests/speed.rs': 'measures time; run by hand',
    'crates/coreav-h264/tests/conformance.rs': 'needs the JVT suite; scripts/h264_conformance.py checks it',
    'crates/coreav-cli/tests/image_capture.rs': 'png-bmp-yuv.yml and codec-coverage.yml build it and start it themselves',
    'crates/coreav-wasm/tests/thumbnail_contract.rs': 'wasm.yml builds it and starts it itself',
}
Command = collections.namedtuple('Command', 'packages workspace excluded features defaults targets'
                                 ' filters exact ignored skips oracle systems')


def jobs(text):
    """Each job of a workflow: its lines, comments left out."""
    out, name = {}, None
    for line in text.partition('\njobs:')[2].splitlines():
        found = re.match(r'  ([\w-]+):\s*$', line)
        if found:
            name = found[1]
            out[name] = []
        elif name and not line.lstrip().startswith('#'):
            out[name].append(line)
    return out


def systems(lines):
    """The systems and processors a job runs on, also through its matrix."""
    images = re.findall(rf'\b({"|".join(SYSTEMS)})-([\w.-]+)', '\n'.join(lines))
    return {(SYSTEMS[image][0], 'aarch64' if version.endswith('-arm') else SYSTEMS[image][1])
            for image, version in images}


def by_hand(lines, indent):
    """Whether the `if` at this indent holds only for a run that a person starts."""
    found = re.search(rf'^ {{{indent}}}(?:- )?if:(.*(?:\n {{{indent + 1}}}.*)*)', '\n'.join(lines), re.M)
    condition = found[1] if found else ''
    return bool(re.search(r"==\s*'workflow_dispatch'", condition)) and not any(e in condition for e in AUTOMATIC)


def steps(lines):
    """The lines of each step of a job."""
    out = []
    for line in lines:
        if line.startswith('      - '):
            out.append([])
        if out:
            out[-1].append(line)
    return out


def parse(words, oracle, on):
    """The `cargo test` command that `words` are the arguments of."""
    packages, excluded, features, targets, filters, skips = [], [], set(), [], [], []
    flags = set()
    words = iter(words)
    after = False
    for word in words:
        option, equals, value = word.partition('=')
        if word == '--':
            after = True
        elif word == '--skip':
            skips.append(next(words, ''))
        elif option in VALUES:
            value or next(words, '')
        elif option in ('-p', '--package'):
            packages.append(value or next(words, ''))
        elif option == '--exclude':
            excluded.append(value or next(words, ''))
        elif option == '--manifest-path':
            packages.append(pathlib.Path(value or next(words, '')).parent.name)
        elif option == '--features':
            features |= set(re.split('[ ,]', value or next(words, '')))
        elif option == '--test':
            targets.append(value or next(words, ''))
        elif word.startswith('-'):
            flags.add(word)
        elif after or not filters:
            filters.append(word)
    if flags & {'--tests', '--all-targets'} or not targets and not flags & set(SELECTORS):
        targets.append('*')
    if '--all-features' in flags:
        features.add('*')
    ignored = '--ignored' if '--ignored' in flags else '--include-ignored' if '--include-ignored' in flags else ''
    if flags & {'--no-run', '--list'}:
        targets = []
    return Command(packages, '--workspace' in flags or '--all' in flags, excluded, features,
                   '--no-default-features' not in flags, targets, filters, '--exact' in flags, ignored, skips, oracle, on)


def commands(text):
    """The `cargo test` commands that a workflow runs without a person."""
    if not re.search(rf'^\s+(?:{"|".join(AUTOMATIC)}):|^on:.*(?:{"|".join(AUTOMATIC)})', text, re.M):
        return
    for lines in jobs(text).values():
        if by_hand(lines, 4):
            continue
        on = systems(lines)
        automatic = [line for step in steps(lines) if not (by_hand(step, 6) or by_hand(step, 8)) for line in step]
        for line in re.sub(r'\\\n\s*', '', '\n'.join(automatic)).splitlines():
            for found in re.finditer(r'(oracle_free\.py )?cargo (?:\+\S+ )?test\b([^|;&>)]*)', line):
                yield parse(shlex.split(re.sub(r'\s\d$', '', found[2])), not found[1], on)


def enabled(manifest, command):
    """The package's features that a command turns on."""
    known = manifest.get('features', {})
    if '*' in command.features:
        return set(known)
    name = manifest['package']['name']
    todo = [f.removeprefix(name + '/') for f in command.features if '/' not in f or f.startswith(name + '/')]
    todo += ['default'] if command.defaults else []
    out = set()
    while todo:
        feature = todo.pop()
        if feature not in out:
            out.add(feature)
            todo += [f for f in known.get(feature, []) if ':' not in f and '/' not in f]
    return out


def every(parts):
    """`all` of parts of which some, None, are not known."""
    return False if False in parts else None if None in parts else True


def opposite(part):
    return None if part is None else not part


def holds(condition, features, system):
    """Whether a `cfg` predicate is known to be true."""
    name_of_system, processor = system
    known = {'target_os': name_of_system, 'target_arch': processor}
    tokens = re.findall(r'"[^"]*"|[\w-]+|[(),=]', condition)

    def predicate(at):
        name = tokens[at]
        if tokens[at + 1:at + 2] == ['(']:
            parts, at = [], at + 2
            while tokens[at] != ')':
                part, at = predicate(at)
                parts.append(part)
                at += tokens[at] == ','
            return {'all': every, 'any': lambda p: opposite(every([opposite(part) for part in p])),
                    'not': lambda p: opposite(p[0])}[name](parts), at + 1
        if tokens[at + 1:at + 2] == ['=']:
            value = tokens[at + 2].strip('"')
            return (value in features if name == 'feature' else value == known[name] if name in known else None), at + 3
        return {'unix': name_of_system != 'windows', 'windows': name_of_system == 'windows'}.get(name), at + 1
    return predicate(0)[0] is True


def tests(source):
    """A file's tests: the name, whether it is ignored and its `cfg` predicates."""
    named = 0
    for found in re.finditer(r'((?:^[ \t]*#\[(?:[^\[\]]|\[[^\]]*\])*\][ \t]*\n|^[ \t]*//.*\n|^[ \t]*\n)+)'
                             r'[ \t]*(?:pub(?:\([^)]*\))? )?(?:async )?fn (\w+)', source, re.M):
        attributes = re.sub(r'^[ \t]*//.*\n', '', found[1], flags=re.M)
        if '#[test]' in attributes:
            named += 1
            yield found[2], '#[ignore' in attributes, re.findall(r'#\[cfg\((.*?)\)\]', attributes, re.S)
    if named != len(re.findall(r'^[ \t]*#\[test\]', source, re.M)):
        raise ValueError(f'a #[test] whose function was not found; the last one found is number {named}')


def ran(path, source, manifest, command, needs_oracle):
    """The tests of the file at `path` that `command` runs."""
    target = path.stem
    package = manifest['package']['name']
    if not (package in command.packages or path.parents[1].name in command.packages
            or command.workspace and not command.packages) or package in command.excluded:
        return set()
    if not any(fnmatch.fnmatch(target, chosen) for chosen in command.targets):
        return set()
    entry = next((t for t in manifest.get('test', []) if t['name'] == target), {})
    features = enabled(manifest, command)
    if not set(entry.get('required-features', [])) <= features:
        return set()
    whole = re.findall(r'^#!\[cfg\((.*?)\)\]\s*$', source, re.M | re.S)
    on = [system for system in command.systems if all(holds(c, features, system) for c in whole)]
    if entry.get('harness') is False:
        return {'main'} if on else set()
    return {name for name, ignored, conditions in tests(source)
            if any(all(holds(c, features, system) for c in conditions) for system in on)
            and (not ignored if not command.ignored else ignored or command.ignored == '--include-ignored')
            and (not command.filters or any(f == name if command.exact else f in name for f in command.filters))
            and not any(skip in name for skip in command.skips)
            and (command.oracle or name not in needs_oracle)}


def unrun(files, all_commands):
    """The test files that no command runs a test of, and the single tests that
    none runs in the others. Ignored tests count only for their file."""
    out = []
    # scripts/oracle_free.py leaves these tests out.
    needs_oracle = json.loads((ROOT / 'test-support/oracle-dependent.json').read_text())
    for path in files:
        file = str(path.relative_to(ROOT))
        manifest = tomllib.loads((path.parents[1] / 'Cargo.toml').read_text())
        source = path.read_text()
        found = set().union(*(ran(path, source, manifest, command, needs_oracle.get(file, []))
                              for command in all_commands))
        if not found:
            out.append(file)
        elif found != {'main'}:
            out += [f'{file}: {name}' for name, ignored, _ in tests(source) if not ignored and name not in found]
    return out


def files(missing):
    """The whole files of what `unrun` returns."""
    return [ROOT / entry for entry in missing if ': ' not in entry]


class EveryTestRuns(unittest.TestCase):
    def setUp(self):
        self.files = sorted(ROOT.glob('crates/*/tests/*.rs'))
        self.commands = [command for workflow in sorted((ROOT / '.github/workflows').glob('*.yml'))
                         for command in commands(workflow.read_text())]

    def test_a_command_without_the_feature_or_the_system_does_not_count(self):
        path = ROOT / 'crates/coreav-cli/tests/ffmpeg_raw_video.rs'
        for image, line, missing in (
                ('ubuntu-24.04', 'cargo test -p coreav-cli --features native-h264 --test ffmpeg_raw_video', []),
                ('macos-15', 'cargo test --workspace --features coreav-cli/native-h264', []),
                ('ubuntu-24.04', 'cargo test --workspace', [path]),
                ('ubuntu-24.04', 'cargo test -p coreav-cli --test ffmpeg_raw_video', [path]),
                ('windows-2025', 'cargo test -p coreav-cli --features native-h264', [path]),
                ('ubuntu-24.04', 'cargo test -p coreav-cli --features native-h264 --lib', [path]),
                ('ubuntu-24.04', 'cargo test -p coreav-cli --features native-h264 -- no_such_test', [path]),
                ('ubuntu-24.04', 'cargo test -p coreav-cli --features native-h264 raw_rgb', []),
                ('ubuntu-24.04', 'cargo test -p coreav-cli --features native-h264 raw_rgb -- --exact', [path]),
                ('ubuntu-24.04', 'cargo test -p coreav-cli --features native-h264 --no-run', [path]),
                ('ubuntu-24.04', 'cargo test -p coreav-cli --features native-h264 -- --list', [path]),
                ('ubuntu-24.04', 'cargo test --workspace --features coreav-cli/native-h264 --exclude coreav-cli', [path]),
                ('ubuntu-24.04', 'python3 -I scripts/oracle_free.py cargo test -p coreav-cli --features native-h264',
                 [])):
            for event in 'pull_request', 'workflow_dispatch':
                text = f'on:\n  {event}:\njobs:\n  one:\n    runs-on: {image}\n    steps:\n      - run: {line}\n'
                expected = missing if event == 'pull_request' else [path]
                self.assertEqual(files(unrun([path], list(commands(text)))), expected, text)

    def test_a_job_started_by_hand_and_tests_left_out_without_ffmpeg_do_not_count(self):
        path = ROOT / 'crates/coreav-cli/tests/ffmpeg_gop.rs'
        by_hand = "github.event_name == 'workflow_dispatch'"
        for job, step, prefix, missing in (
                ('always()', 'always()', '', []),
                ("github.event_name != 'workflow_dispatch'", 'always()', '', []),
                (f"{by_hand} || github.event_name == 'push'", 'always()', '', []),
                (by_hand, 'always()', '', [path]),
                (f'>-\n      always() &&\n      {by_hand}', 'always()', '', [path]),
                ('always()', by_hand, '', [path]),
                ('always()', f'>-\n          always() &&\n          {by_hand}', '', [path]),
                ('always()', 'always()', 'python3 -I scripts/oracle_free.py ', [path])):
            run = f'run: {prefix}cargo test -p coreav-cli --features native-h264,aac'
            for lines in f'- if: {step}\n        {run}', f'- {run}\n        if: {step}':
                text = (f'on:\n  pull_request:\njobs:\n  one:\n    if: {job}\n    runs-on: ubuntu-24.04\n    steps:\n'
                        f'      - run: echo\n      {lines}\n')
                self.assertEqual(files(unrun([path], list(commands(text)))), missing, text)

    def test_a_single_test_without_its_feature_is_named(self):
        path = ROOT / 'crates/coreav-cli/tests/ffmpeg_matroska.rs'
        text = ('on: [pull_request]\njobs:\n  one:\n    runs-on: ubuntu-24.04\n    steps:\n'
                '      - run: cargo test -p coreav-cli --features native-h264\n')
        self.assertEqual(unrun([path], list(commands(text))), [
            f'{path.relative_to(ROOT)}: audio_replacements_keep_sample_exact_priming_and_padding_in_matroska'])

    def test_a_condition_counts_only_when_it_is_known_to_hold(self):
        for condition, image, expected in (
                ('target_arch = "aarch64"', 'ubuntu-24.04', False), ('target_arch = "aarch64"', 'ubuntu-24.04-arm', True),
                ('not(target_arch = "aarch64")', 'ubuntu-24.04', True), ('unix', 'macos-15', True),
                ('target_env = "musl"', 'ubuntu-24.04', False), ('not(target_env = "musl")', 'ubuntu-24.04', False),
                ('any(unix, target_env = "musl")', 'ubuntu-24.04', True),
                ('all(unix, target_env = "musl")', 'ubuntu-24.04', False),
                ('not(all(windows, target_env = "musl"))', 'ubuntu-24.04', True)):
            system, = systems([f'    runs-on: {image}'])
            self.assertIs(holds(condition, set(), system), expected, (condition, image))

    def test_a_test_is_found_however_its_function_is_written(self):
        source = '#[test]\n\nfn a() {}\n\n#[test]\npub fn b() {}\n\n#[test]\n// why\n#[ignore]\npub(crate) async fn c() {}\n'
        self.assertEqual([(name, ignored) for name, ignored, _ in tests(source)], [('a', False), ('b', False), ('c', True)])
        with self.assertRaises(ValueError):
            list(tests('#[test]\nunsafe fn d() {}\n'))

    def test_every_test_runs_in_a_workflow(self):
        self.assertGreater(len(self.files), 100)
        self.assertGreater(len(self.commands), 50)
        missing = unrun(self.files, self.commands)
        self.assertEqual(
            [path for path in missing if path not in EXCEPTIONS], [],
            'No workflow runs these files or tests. Name the file with --test in a `cargo test` command'
            ' that turns on the features its #![cfg(...)] and the #[cfg(...)] of the test ask for.')
        self.assertEqual([path for path in EXCEPTIONS if path not in missing], [], 'These run now; remove the exceptions.')


if __name__ == '__main__':
    unittest.main()
