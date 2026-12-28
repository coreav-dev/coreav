"""Every integration test that isn't ignored runs in CI: on pull requests, in
the merge queue, on main or on a schedule.

A test behind `cfg(feature = "...")` isn't there in a build without the feature.
The job then passes without it, also when it was the last test of its file.

What the check can't read fails with the line, so no test is missed in silence.
It isn't a shell: it reads `cargo test` in the `run` of a workflow's steps, not
in a script that they start."""
import collections
import fnmatch
import json
import pathlib
import re
import shlex
import tempfile
import tomllib
import unittest
import unittest.mock

ROOT = pathlib.Path(__file__).resolve().parents[3]
AUTOMATIC = '(?:pull_request|merge_group|push|schedule)'
SYSTEMS = {'ubuntu': ('linux', 'x86_64'), 'macos': ('macos', 'aarch64'), 'windows': ('windows', 'x86_64')}
# The parts, joined by `&&`, of an `if` that holds when a change needs the tests.
RUN = (
    'always()', '!cancelled()', "env.COREAV_FFMPEG != ''", "env.COREAV_FFPROBE != ''",
    "github.event_name != 'pull_request' || !github.event.pull_request.draft",
    "(github.event_name != 'pull_request' || !github.event.pull_request.draft)",
    "needs.ci-changes.outputs.run == 'true'", "needs.ci-changes.outputs.platforms == 'true'",
    "needs.ci-changes.outputs.h264-conformance == 'true'", "needs.npm-changes.outputs.run == 'true'",
    "needs.full-coverage.outputs.reuse != 'true'", "needs.full-fixtures.result == 'success'",
    "inputs.mode != 'ceiling'", "inputs.mode != 'build-round'",
    '!inputs.swr_characterization', '!inputs.raw_verification',
)
# Those that hold only on main, by hand, with credentials or for one measurement.
SKIPPED = (
    'false', "github.ref == 'refs/heads/main'", "github.event_name == 'workflow_dispatch'",
    "needs.ci-changes.outputs.main-cache == 'true'", "needs.compat-plan.outputs.creds == 'true'",
    "needs.coverage-plan.outputs.registration == 'png-bmp-yuv-v1'", "needs.coverage-plan.outputs.set == 'fixtures'",
)
COMMAND = re.compile(r"""(?:^|&&|\|\||;|\(|\bif\b|\bthen\b|\bdo\b|!)\s*(?:\w+=(?:"[^"]*"|'[^']*'|[^\s"']*)\s+)*"""
                     r'((?:env -u CI )?python3 -I scripts/oracle_free\.py )?cargo (?:\+\S+ )?test\b([^|;&>)]*)')
SELECTORS = ('--lib', '--bins', '--bin', '--doc', '--examples', '--example', '--benches', '--bench')
FLAGS = (*SELECTORS, '--locked', '--release', '--no-fail-fast', '--nocapture', '--workspace', '--all', '--tests', '--all-targets',
         '--all-features', '--no-default-features', '--ignored', '--include-ignored', '--exact', '--no-run', '--list')
VALUES = ('--target-dir', '--profile', '--message-format', '-j', '--jobs', '--color', '--test-threads')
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


def value(lines, column, key):
    """What `key` at this column holds. Folded lines are joined."""
    found = re.search(rf'^(?: {{{column}}}| {{{column - 2}}}- ){key}:(.*)((?:\n {{{column + 1}}}.*|\n[ \t]*$)*)',
                      '\n'.join(lines), re.M)
    if not found:
        return ''
    first = found[1].strip()
    if first in ('|', '|-'):
        return re.sub(r'\\\n\s*', '', found[2])
    return ' '.join(((first if first not in ('>', '>-') else '') + found[2]).split())


def systems(lines):
    """The systems and processors a job runs on, also through its matrix."""
    text = '\n'.join(lines).partition('\n    steps:')[0]
    images = re.findall(rf'\b({"|".join(SYSTEMS)})-([\w.-]+)', text)
    return {(SYSTEMS[image][0], 'aarch64' if version.endswith('-arm') else SYSTEMS[image][1])
            for image, version in images}


def allowed(lines, column, on, unread):
    """The systems of `on` on which the `if` at this column holds."""
    condition = value(lines, column, 'if').removeprefix('${{').removesuffix('}}').strip()
    for clause in condition.split(' && ') if condition else ():
        system = re.fullmatch(r"runner\.os == '(\w+)'", clause)
        if system:
            on = {each for each in on if each[0] == system[1].lower()}
        elif clause not in RUN:
            unread += [] if clause in SKIPPED else [f'if: {clause}']
            return set()
    return on


def steps(lines):
    """The lines of each step of a job."""
    out = []
    for line in lines:
        if line.startswith('      - '):
            out.append([])
        if out:
            out[-1].append(line)
    return out


def built_for(triple, on):
    """The system of a target triple, if one of `on` runs its programs."""
    system = 'linux' if '-linux-' in triple else 'macos' if triple.endswith('-darwin') else 'windows'
    return {each for each in on if each == (system, triple.partition('-')[0])}


def parse(words, oracle, on):
    """The `cargo test` command that `words` are the arguments of."""
    packages, excluded, features, targets, filters, skips = [], [], set(), [], [], []
    flags = set()
    words = iter(words)
    after = False
    for word in words:
        option, equals, given = word.partition('=')
        if word == '--':
            after = True
        elif option == '--skip':
            skips.append(given or next(words, ''))
        elif option == '--target':
            on = built_for(given or next(words, ''), on)
        elif option in VALUES:
            given or next(words, '')
        elif option in ('-p', '--package'):
            packages.append(given or next(words, ''))
        elif option == '--exclude':
            excluded.append(given or next(words, ''))
        elif option == '--manifest-path':
            packages.append(pathlib.Path(given or next(words, '')).parent.name)
        elif option == '--features':
            features |= set(re.split('[ ,]', given or next(words, '')))
        elif option == '--test':
            targets.append(given or next(words, ''))
        elif word.startswith('-'):
            if word not in FLAGS:
                raise ValueError(word)
            flags.add(word)
        elif after or not filters:
            filters.append(word)
    if flags & {'--tests', '--all-targets'} or not targets and not flags & set(SELECTORS):
        targets.append('*')
    if '--all-features' in flags:
        features.add('*')
    if flags & {'--no-run', '--list'}:
        targets = []
    ignored = '--ignored' if '--ignored' in flags else '--include-ignored' if '--include-ignored' in flags else ''
    return Command(packages, '--workspace' in flags or '--all' in flags, excluded, features,
                   '--no-default-features' not in flags, targets, filters, '--exact' in flags,
                   ignored, skips, oracle, on)


def commands(text, unread=None):
    """The `cargo test` commands that run when the workflow does. The lines it
    can't read are added to `unread`."""
    unread = [] if unread is None else unread
    for lines in jobs(text).values():
        for step in steps(lines):
            run = [line.strip() for line in value(step, 8, 'run').splitlines() if re.search(r'\bcargo (\+\S+ )?test\b', line)]
            on = allowed(step, 8, allowed(lines, 4, systems(lines), unread), unread) if run else set()
            for line in run if on else ():
                found = list(COMMAND.finditer(line))
                try:
                    if not found or 'CARGO_BUILD_TARGET' in text:
                        raise ValueError
                    yield from [parse(shlex.split(re.sub(r'\s\d$', '', f[2])), not f[1], on) for f in found]
                except ValueError:
                    unread.append(line)


def automatic(texts):
    """The workflows, by name, that start without a person or that one of those calls."""
    out = {name for name, text in texts.items()
           if re.search(rf'^  {AUTOMATIC}:|^on:.*\b{AUTOMATIC}\b', text.partition('\njobs:')[0], re.M)}
    todo = list(out)
    while todo:
        for lines in jobs(texts[todo.pop()]).values():
            called = value(lines, 4, 'uses').removeprefix('./.github/workflows/')
            if called in texts and called not in out and allowed(lines, 4, {'any'}, []):
                out.add(called)
                todo.append(called)
    return out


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


def holds(condition, features, system):
    """Whether the first `cfg` predicate in `condition` is true."""
    family = 'windows' if system[0] == 'windows' else 'unix'
    known = {'target_os': system[0], 'target_arch': system[1], 'target_family': family}
    tokens = re.findall(r'"[^"]*"|[\w-]+|[(),=]', condition)

    def predicate(at):
        name = tokens[at]
        if tokens[at + 1:at + 2] == ['(']:
            parts, at = [], at + 2
            while tokens[at] != ')':
                part, at = predicate(at)
                parts.append(part)
                at += tokens[at] == ','
            return {'all': all, 'any': any, 'not': lambda p: not p[0]}[name](parts), at + 1
        if tokens[at + 1:at + 2] == ['='] and name in ('feature', *known):
            value = tokens[at + 2].strip('"')
            return value in features if name == 'feature' else value == known[name], at + 3
        if name not in ('unix', 'windows'):
            raise ValueError(f'the check does not know this cfg, teach it to `holds`: {condition}')
        return name == family, at + 1
    return predicate(0)[0]


def tests(source, file=''):
    """Each test: its name with its modules, and its attributes with theirs.
    A `#[test]` or `#[cfg_attr(...)]` that this doesn't read is an error."""
    whole, modules, given, attribute, begun, pending, read = [], [], [], '', 0, [], set()
    lines = source.splitlines()
    for number, line in enumerate(lines, 1):
        text, indent = line.strip(), len(line) - len(line.lstrip())
        if attribute or re.match(r'#!?\[', text):
            begun = begun if attribute else number
            attribute += text
            if attribute.count('[') == attribute.count(']'):
                (whole if attribute.startswith('#!') else given).append(attribute.partition('[')[2][:-1])
                changes = re.search(r'cfg_attr\(.*,\s*cfg\(', attribute)
                if attribute.endswith(']') and '#[' not in attribute[1:] and not changes:
                    pending.append(begun)
                attribute = ''
            continue
        if not text or text.startswith('//'):
            continue
        found = re.match(r'(?:pub(?:\([^)]*\))? )?(?:async )?(mod|fn) (\w+)', text)
        if found or 'test' not in given:
            read.update(pending)
        if found and 'test' in given:
            yield '::'.join([m[1] for m in modules] + [found[2]]), [*whole, *(a for m in modules for a in m[2]), *given]
        elif found and found[1] == 'mod' and text.endswith('{'):
            modules.append((indent, found[2], given))
        elif text == '}' and modules and modules[-1][0] == indent:
            modules.pop()
        given, pending = [], []
    for number, line in enumerate(lines, 1):
        if re.search(r'#\[(test|cfg_attr)\b', line.partition('//')[0]) and number not in read:
            raise ValueError(f'{file}:{number}: the check cannot read this. Write #[test] on a line of its own above'
                             f' the function, and a cfg_attr that sets a cfg as a plain cfg: {line.strip()}')


def state(given, features, system):
    """Whether a test with these attributes is `there`, `ignored` or None, not built."""
    out = 'there'
    for attribute in given:
        kind, _, rest = attribute.partition('(')
        if kind == 'cfg' and not holds(rest, features, system):
            return None
        if kind == 'cfg_attr' and holds(rest, features, system):
            kind = 'ignore' if re.search(r',\s*ignore\b', rest) else ''
        if re.match(r'ignore\b', kind):
            out = 'ignored'
    return out


def sources():
    return sorted([*ROOT.glob('crates/*/tests/*.rs'), *ROOT.glob('crates/*/tests/*/main.rs')])


def crate(path):
    return ROOT / 'crates' / path.relative_to(ROOT / 'crates').parts[0]


def ran(path, found, manifest, command, needs_oracle):
    """The tests `found` in the file at `path` that `command` runs."""
    target = path.stem if path.stem != 'main' else path.parent.name
    package = manifest['package']['name']
    if not (package in command.packages or crate(path).name in command.packages
            or command.workspace and not command.packages) or package in command.excluded:
        return set()
    if not any(fnmatch.fnmatch(target, chosen) for chosen in command.targets):
        return set()
    entry = next((t for t in manifest.get('test', []) if t['name'] == target), {})
    features = enabled(manifest, command)
    if not set(entry.get('required-features', [])) <= features:
        return set()
    if entry.get('harness') is False:
        return {'main'}
    wanted = {'': {'there'}, '--ignored': {'ignored'}, '--include-ignored': {'there', 'ignored'}}[command.ignored]

    def chosen(name, texts):
        return any(text == name if command.exact else text in name for text in texts)
    return {name for name, given in found
            if any(state(given, features, system) in wanted for system in command.systems)
            and (not command.filters or chosen(name, command.filters))
            and not chosen(name, command.skips)
            and (command.oracle or name not in needs_oracle)}


def unrun(files, all_commands):
    """The test files that no command runs a test of, and the single tests that
    none runs in the others. Ignored tests count only for their file."""
    out = []
    # scripts/oracle_free.py leaves these tests out.
    needs_oracle = json.loads((ROOT / 'test-support/oracle-dependent.json').read_text())
    for path in files:
        file = str(path.relative_to(ROOT))
        manifest = tomllib.loads((crate(path) / 'Cargo.toml').read_text())
        found = list(tests(path.read_text(), file))
        run = set().union(*(ran(path, found, manifest, command, needs_oracle.get(file, []))
                            for command in all_commands))
        if not run:
            out.append(file)
        elif run != {'main'}:
            out += [f'{file}: {name}' for name, given in found
                    if name not in run and not any(re.match(r'ignore\b', a) for a in given)]
    return out


class EveryTestRuns(unittest.TestCase):
    def setUp(self):
        self.files = sources()
        texts = {path.name: path.read_text() for path in (ROOT / '.github/workflows').glob('*.yml')}
        self.unread = []
        self.commands = [command for name in sorted(automatic(texts)) for command in commands(texts[name], self.unread)]

    def missing(self, source, workflow, read=True, name='crates/demo/tests/cases.rs'):
        """What `unrun` returns for a test file with that source in a crate `demo`."""
        with tempfile.TemporaryDirectory() as root, unittest.mock.patch.dict(globals(), ROOT=pathlib.Path(root)):
            for file, text in (('test-support/oracle-dependent.json', json.dumps({name: ['needs_ffmpeg']})),
                               ('crates/demo/Cargo.toml', '[package]\nname = "demo"\n[features]\nextra = []'),
                               (name, source)):
                (ROOT / file).parent.mkdir(parents=True, exist_ok=True)
                (ROOT / file).write_text(text)
            unread = []
            out = unrun(sources(), list(commands(workflow, unread)))
            self.assertEqual(not unread, read, (unread, workflow))
            return [entry.removeprefix(name).removeprefix(': ') for entry in out]

    def workflow(self, step, runner='ubuntu-24.04', job=''):
        return f'\njobs:\n  one:\n    runs-on: {runner}\n{job}    steps:\n      - run: echo\n      - {step}\n'

    def test_a_command_counts_only_for_the_tests_it_selects(self):
        source = 'mod inner {\n    #[test]\n    fn a() {}\n}\n\n#[test]\n\n// why\npub fn needs_ffmpeg() {}\n'
        both, first, last = [''], ['inner::a'], ['needs_ffmpeg']
        for arguments, missing in (
                ('-p demo', []), ('--workspace', []), ('-p demo --test cases', []), ('--workspace --exclude demo', both),
                ('-p other', both), ('-p demo --test other', both), ('-p demo --lib', both), ('-p demo --bin demo', both),
                ('-p demo --no-run', both), ('-p demo -- --list', both), ('-p demo -- --ignored', both),
                ('-p demo inner', last), ('-p demo -- --skip inner', first), ('-p demo -- --skip=inner', first),
                ('-p demo -- --exact inner::a', last), ('-p demo -- --exact a', both),
                ('-p demo --target aarch64-unknown-linux-gnu', both), ('-p demo --target x86_64-unknown-linux-gnu', [])):
            self.assertEqual(self.missing(source, self.workflow(f'run: cargo test {arguments}')), missing, arguments)
        self.assertEqual(self.missing(source, self.workflow('run: python3 -I scripts/oracle_free.py cargo test -p demo')), last)
        self.assertEqual(self.missing(source, self.workflow('run: >-\n          cargo test -p demo\n          inner')), last)
        for test, missing in ('cases', []), ('main', ['']):
            workflow = self.workflow(f'run: cargo test -p demo --test {test}')
            self.assertEqual(self.missing(source, workflow, name='crates/demo/tests/cases/main.rs'), missing, test)

    def test_a_test_that_is_not_read_is_named_with_its_line(self):
        for line in ('#[test] // why', '#[test] fn b() {}', '#[ignore] #[test]', '#[cfg_attr(unix, cfg(unix))]',
                     '#[cfg_attr(unix, ignore)] // why', '#[test]\n#[ignore]\nunsafe'):
            with self.assertRaisesRegex(ValueError, r'^a\.rs:4: '):
                list(tests(f'#[test]\nfn a() {{}}\n\n{line}\nfn b() {{}}\n', 'a.rs'))

    def test_a_condition_counts_only_when_it_holds(self):
        for condition, runner, holding in (
                ('feature = "extra"', 'ubuntu-24.04', False), ('not(feature = "extra")', 'ubuntu-24.04', True),
                ('target_os = "macos"', 'ubuntu-24.04', False), ('target_os = "macos"', 'macos-15', True),
                ('target_family = "unix"', 'ubuntu-24.04', True), ('unix', 'windows-2025', False),
                ('target_arch = "aarch64"', 'ubuntu-24.04', False), ('target_arch = "aarch64"', 'ubuntu-24.04-arm', True),
                ('any(windows, all(unix, not(feature = "extra")))', 'ubuntu-24.04', True)):
            for source in (f'#[test]\n#[cfg({condition})]\nfn a() {{}}\n', f'#![cfg({condition})]\n#[test]\nfn a() {{}}\n',
                           f'#[cfg({condition})]\nmod b {{\n    #[test]\n    fn a() {{}}\n}}\n'):
                self.assertEqual(self.missing(source, self.workflow('run: cargo test -p demo', runner)),
                                 [] if holding else [''], (source, runner))
        ignored = '#[test]\n#[cfg_attr(unix, ignore = "why")]\nfn a() {}\n'
        for runner, missing in ('ubuntu-24.04', ['']), ('windows-2025', []):
            self.assertEqual(self.missing(ignored, self.workflow('run: cargo test -p demo', runner)), missing, runner)
        with self.assertRaisesRegex(ValueError, 'target_env'):
            self.missing('#[test]\n#[cfg(not(target_env = "musl"))]\nfn a() {}\n', self.workflow('run: cargo test -p demo'))

    def test_a_step_that_only_a_person_starts_does_not_count_and_an_unknown_line_is_named(self):
        source, run = '#[test]\nfn a() {}\n', 'run: cargo test -p demo'
        matrix = '    strategy:\n      matrix:\n        os: [ubuntu-24.04, macos-15]\n'
        for condition, missing, read in (
                ('always()', [], True), ('>-\n          always() &&\n          !cancelled()', [], True),
                ('${{ false }}', [''], True), ("github.event_name == 'workflow_dispatch'", [''], True),
                ("runner.os == 'macOS'", [''], True), ("matrix.os == 'macos-15'", [''], False)):
            for workflow in (self.workflow(f'if: {condition}\n        {run}'), self.workflow(f'{run}\n        if: {condition}'),
                             self.workflow(run, job=f'    if: {condition}\n')):
                self.assertEqual(self.missing(source, workflow, read), missing, workflow)
        for step, read in (('name: cargo test -p demo', True), (f'{run} --unknown', False), ('run: sudo cargo test -p demo', False),
                           ('run: CARGO_BUILD_TARGET=x cargo test -p demo', False)):
            self.assertEqual(self.missing(source, self.workflow(step), read), [''], step)
        on_macos = self.workflow(f"if: runner.os == 'Linux'\n        {run}", '${{ matrix.os }}', matrix)
        self.assertEqual(self.missing(source.replace('fn', '#[cfg(target_os = "macos")]\nfn'), on_macos), [''])

    def test_a_workflow_counts_when_a_change_starts_or_calls_it(self):
        call = '\njobs:\n  one:\n    uses: ./.github/workflows/%s.yml\n'
        self.assertEqual(automatic({
            'a.yml': 'on: [pull_request]' + call % 'b', 'b.yml': 'on:\n  workflow_call:' + call % 'c',
            'c.yml': 'on:\n  workflow_call:\njobs:\n',
            'f.yml': 'on: push' + call.replace('one:', 'one:\n    if: false') % 'e', 'd.yml': 'on:\n  workflow_dispatch:' + call % 'e',
            'e.yml': 'on:\n  workflow_call:\njobs:\n'}), {'a.yml', 'b.yml', 'c.yml', 'f.yml'})

    def test_every_test_runs_in_a_workflow(self):
        self.assertGreater(len(self.files), 100)
        self.assertGreater(len(self.commands), 50)
        self.assertEqual(self.unread, [], 'The check cannot read these lines of the workflows. Add an `if` to RUN or'
                         ' SKIPPED and a flag to FLAGS, or start the command so that the check can read it.')
        missing = unrun(self.files, self.commands)
        self.assertEqual(
            [path for path in missing if path not in EXCEPTIONS], [],
            'No workflow runs these files or tests. Name the file with --test in a `cargo test` command'
            ' that turns on the features its #![cfg(...)] and the #[cfg(...)] of the test ask for.')
        self.assertEqual([path for path in EXCEPTIONS if path not in missing], [], 'These run now; remove the exceptions.')


if __name__ == '__main__':
    unittest.main()
