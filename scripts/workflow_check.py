#!/usr/bin/env python3
"""Keeps the required status checks and the workflows in step
(docs/design/ci-checks.md). Fails, naming the workflow, when:

- two jobs across .github/workflows would report the same check name (a
  branch ruleset matches a required check by name, so a repeated name
  cannot be required);
- a check name listed as required in docs/design/ci-checks.md is no
  job's check name, or a report job exists
  whose name is not listed there
  (a workflow that carries the line `# workflow-check: not required`
  may not be listed, and its report job need not be);
- a required job does not always run: a workflow its trigger's `paths` or
  `paths-ignore` skips reports nothing at all, and a required check that
  never reports leaves every pull request pending; a workflow with a
  required check that has no `pull_request:` trigger an ordinary push
  reaches, or no `merge_group:` trigger (`checks_requested`), never reports
  it on a pull request, or leaves the merge queue waiting for it;
- a workflow with a required check has a `merge_group:` trigger with a
  `branches` or `branches-ignore` filter, which leaves the check
  unreported for every group it filters out;
- a required workflow's trigger mapping or workflow-level `concurrency:`
  has ambiguous or unsupported YAML nodes: duplicate keys, merge keys,
  aliases, complex keys or explicit tags;
- the workflow-level `concurrency:` of a workflow with a required check is
  present in a workflow that cancels job by job, or is missing or not
  exactly `WORKFLOW_GROUP` with `WORKFLOW_CANCEL` in the unfiltered deny
  workflow: a replacement must not cancel obligations its own filters skip,
  and without a group a superseded run is not cancelled at all;
- a report job does not carry `if: always()`, or a job of a workflow
  with a required report job is waited for by none of them, so that its
  failure could pass unnoticed;
- a workflow cancels a superseded run job by job (it is in
  `JOB_GROUPS`, or a job carries a `concurrency:` block) and a job other
  than a report job has no group, or not exactly `GROUP` with its own job
  id (and `MATRIX` after it for a job with a `strategy:`, whose legs would
  otherwise share one group), or has the wrong cancellation condition, or a
  report job has a group, or the workflow has a group of its own: a whole-run
  main cancellation can discard jobs a replacement skips, a group two jobs share
  cancels one of them in every run, a gate job without one can start an
  old PR run's jobs after the new run's, which then cancel the new ones, and
  a report job in another job's group can cancel that job;
- a filter pattern passed to .github/actions/changed-paths is one GitHub
  and the action would read differently;
- a workflow with a step whose `run:` script calls the oracle FFmpeg's
  installer has a trigger `paths` or `paths-ignore` filter that a change of
  the pin (ORACLE_PIN) does not pass, so a new oracle would not start it;
- a step in a workflow (.yml or .yaml), in a local action
  (.github/actions/*/action.yml or .yaml) or in a local action or workflow
  a step calls (`./...`) uses an action by a tag or branch instead of a
  full lowercase commit sha, so the code it runs can change under the same
  name; or such a file is not one YAML document Ruby's standard library
  (Psych) can read. The pin check walks Psych's node tree, so keys are
  compared as written and anchors, aliases, merge keys, duplicate keys and
  every quoting form hide no step;
- a workflow reads the corpus bucket's name from the repository variable
  other than as BUCKET, or reads variables without naming one
  (`toJSON(vars)`): a step prints its environment, and only a secret's value
  is masked there. Psych decodes the strings and the expressions in them are
  compared in one spelling. A job may hand the variable to the workflow it
  calls among its `secrets`, which masks it there, and REGISTERED keeps
  the bytes it has;
- rust-toolchain.toml names a channel that moves instead of one version, or
  a step installs another Rust version than that file's: cargo would then
  use a compiler the step did not install, without the step's targets.
  OTHER_TOOLCHAINS lists the jobs that need another one, a step may take the
  version an earlier step read from its owner, and REGISTERED is not read.

    workflow_check.py [--root DIR]

Exit status 0 when the workflows and the note agree, 1 otherwise. Reads the
files as text for the required-check table: the workflows are written in
the narrow shape this parser accepts, and anything else is an error rather
than a silent pass. Python 3.11 standard library, and `ruby` (on the
runners) for the pin check's YAML.
"""
import argparse
import functools
import importlib.util
import json
import pathlib
import re
import shlex
import subprocess
import sys
import tomllib

JOB = re.compile(r'\A {2}([A-Za-z0-9_-]+):\s*\Z')
FIELD = re.compile(r'\A {4}([a-z-]+):\s*(.*?)\s*\Z')
CONCURRENCY = re.compile(r'\A {6}(group|cancel-in-progress):\s*(.*?)\s*\Z')
TOP = re.compile(r'\A\S')
FILTER = re.compile(r'\A( +)(paths|paths-ignore):(.*)\Z')
USES = re.compile(r'\A\s+uses: \./\.github/actions/changed-paths/?\s*\Z')
TRIGGER = re.compile(r'\A {2}\S')
# The triggers a workflow with a required check needs, each with the
# activity type its `types:` list, where it has one, must hold: an ordinary
# push to a pull request's branch, and a group the merge queue asks checks
# for (docs/design/ci-checks.md, "The merge queue").
REQUIRED_TRIGGERS = {'pull_request': 'synchronize', 'merge_group': 'checks_requested'}
ROW = re.compile(r'\A\| `([^`]+)` \| `([^`]+)` \|')
SECTION = '### Required status checks (exact names)'
LABELS = 'github.event.pull_request.labels'
# A changes job's group cancels superseded PR gates, never main gates
# (docs/design/ci-checks.md, "Concurrency"). JOB_ID is
# the job's own id: `github.job` is not available where the group is read.
GROUP = ('${{ github.workflow }}-JOB_ID-'
         "${{ github.event_name == 'pull_request' && github.ref || github.run_id }}")
CANCEL = "${{ github.event_name == 'pull_request' }}"
# The workflow-level group of a workflow with a required check that cancels
# a superseded pull request run as a whole, and its superseded main push.
# Manual and merge-group runs each get a group of their own run.
WORKFLOW_GROUP = ("${{ github.workflow }}-"
                  "${{ (github.event_name == 'pull_request' || (github.event_name == 'push' && "
                  "github.ref == 'refs/heads/main')) && github.ref || github.run_id }}")
WORKFLOW_CANCEL = ("${{ github.event_name == 'pull_request' || "
                   "(github.event_name == 'push' && github.ref == 'refs/heads/main') }}")
# After JOB_ID in the group of a job with a `strategy:`: each leg of its
# matrix in a group of its own.
MATRIX = '-${{ strategy.job-index }}'
# The workflows that cancel job by job, so that removing every group from
# one fails rather than leaving nothing to check.
JOB_GROUPS = {'ci-full.yml', 'ci.yml', 'python.yml', 'npm.yml'}
# A step's ref: a full lowercase commit sha, or a Docker image by digest.
PINNED = re.compile(r'\A[^@\s]+@[0-9a-f]{40}\Z|\Adocker://[^@\s]+@sha256:[0-9a-f]{64}\Z')
WORKFLOW_SUFFIXES = ('.yml', '.yaml')
# A workflow whose checks the table does not require, such as one this
# repository runs for itself alone.
UNLISTED = '# workflow-check: not required'
# The oracle FFmpeg's pin and its installer: a workflow that runs the
# installer starts when either changes.
ORACLE_PIN = ('scripts/oracle-ffmpeg.env', 'scripts/install-oracle-ffmpeg.sh')
ORACLE_CACHE = '.github/actions/oracle-cache/action.yml'
CI_ORACLE_PIN = (ORACLE_PIN[0], 'scripts/install-ci-oracle-ffmpeg.sh', ORACLE_CACHE)
ORACLE_PINS = (ORACLE_PIN, ('scripts/oracle-ffmpeg-macos.env', 'scripts/install-oracle-ffmpeg-macos.sh',
                            'scripts/oracle_pin_macos.py', 'scripts/oracle-ffmpeg.env', 'scripts/oracle_pin.py'),
               CI_ORACLE_PIN)
# The corpus bucket's name: the secret, which the logs mask, before the
# variable, which they print.
BUCKET = '${{ secrets.COREAV_CORPUS_R2_BUCKET || vars.COREAV_CORPUS_R2_BUCKET }}'
# An expression in a string, its tokens, and a string that is one name.
EXPRESSION = re.compile(r"\$\{\{((?:'(?:[^']|'')*'|(?!\}\}).)*)\}\}", re.DOTALL)
TOKEN = re.compile(r"'(?:[^']|'')*'|[\w-]+|\s+|.", re.DOTALL)
NAME_STRING = re.compile(r"\A'[\w-]+'\Z")
# In canonical form: the bucket's variable, or the variables without a name
# (`vars[...]`, `vars.*`, `toJSON(vars)`).
READS_BUCKET = re.compile(r'(?<![\w.-])vars(?:\.coreav_corpus_r2_bucket(?![\w-])|(?!\.?[\w-]))')
# docs/measurements/compat-0.1.0/judging.json registers this workflow's bytes.
REGISTERED = {'compat-0.1.0.yml'}
# The action that installs Rust, and the jobs that install another version
# than rust-toolchain.toml's: a fixed one, or the one an earlier step reads
# from the file that owns it.
RUST_INSTALLER = 'dtolnay/rust-toolchain@'
RUST_VERSION = re.compile(r'\A\d+\.\d+\.\d+\Z')
OTHER_TOOLCHAINS = {
    ('ci.yml', 'bench-guard'): '1.99.1',
    ('ci.yml', 'msrv'): '${{ steps.msrv.outputs.version }}',
    ('codec-coverage.yml', 'coverage-build'): '${{ steps.rust.outputs.version }}',
    ('codec-status.yml', 'timing'): '${{ steps.rust.outputs.version }}',
    ('hevc-threading.yml', 'thread-sanitizer'): 'nightly',
    ('npm.yml', 'binaries'): '${{ steps.rust.outputs.version }}',
    ('release.yml', 'release-build'): '${{ steps.rust.outputs.version }}',
    ('svt-av1-native.yml', 'svt-native'): '${{ steps.rust.outputs.version }}',
    ('vp9-conformance.yml', 'adapter-contract'): '1.99.0',
    ('vp9-conformance.yml', 'build-round'): '1.99.0',
    ('vp9-conformance.yml', 'pixel-ceiling'): '1.99.0',
    ('wasm.yml', 'wasm-module'): '${{ steps.rust.outputs.version }}',
}
STOPS_SHELL = ('help', 'version', 'dump-strings', 'dump-po-strings')
TAKES_OPERAND = ('rcfile', 'init-file')


def commands(line):
    """The commands of a script line, each a list of words: split at the
    shell's separators (`;`, `&`, `|`, `&&`, `||`, parentheses) and without a
    comment, which starts at a `#` outside quotes at the start of a word.
    A line with an unclosed quote has none."""
    kept, quote, previous, escaped = [], '', ' ', False
    for char in line:
        if escaped:
            escaped = False
        elif char == '\\' and quote != "'":
            escaped = True
        elif quote:
            quote = '' if char == quote else quote
        elif char in '\'"':
            quote = char
        elif char == '#' and previous in ' \t;&|()':
            break
        kept.append(char)
        previous = char
    lexer = shlex.shlex(''.join(kept), posix=True, punctuation_chars=';&|()')
    lexer.whitespace_split = True
    lexer.commenters = ''
    try:
        words = list(lexer)
    except ValueError:
        return []
    out = [[]]
    for word in words:
        if set(word) <= set(';&|()'):
            out.append([])
        else:
            out[-1].append(word)
    return [command for command in out if command]


def calls_installer(line, installer=ORACLE_PIN[1]):
    """True when a command of a script line runs the installer: as a command,
    or through `bash` or `sh` (after `sudo`) as its script or in the string of
    `-c`. The options are read the way bash reads them, so the ones that stop the
    shell before it runs anything are no call: `-n` (until a `+n` or
    `+o noexec` undoes it), `-D`, `-s` without `-c` (the script then
    comes from standard input), `--help`, `--version`, `--dump-strings` and
    `--dump-po-strings`. `-o` and `-O` take the next word as their operand,
    `--` ends the options, and the word after them is the script (or, with
    `-c`, the command string).
    """
    return any(runs_installer(words, installer) for words in commands(line))


def runs_installer(words, installer=ORACLE_PIN[1]):
    if words[:1] == ['sudo']:
        words = words[1:]
    if not words:
        return False
    if words[0] not in ('bash', 'sh'):
        return words[0] in (installer, './' + installer)
    noexec = command_string = stdin = False
    i = 1
    while i < len(words):
        word = words[i]
        i += 1
        if word == '--':
            break
        if word.startswith('--'):
            if word[2:] in STOPS_SHELL:
                return False
            i += word[2:] in TAKES_OPERAND
            continue
        if word[:1] not in '-+' or len(word) == 1:
            i -= 1
            break
        enable = word[0] == '-'
        for letter in word[1:]:
            if letter == 'D' and enable:
                return False
            if letter == 'n':
                noexec = enable
            elif letter == 'c':
                command_string = enable
            elif letter == 's':
                stdin = enable
            elif letter in 'oO':
                operand = words[i] if i < len(words) else ''
                i += 1
                if letter == 'o' and operand == 'noexec':
                    noexec = enable
    rest = words[i:]
    if noexec or not rest or (stdin and not command_string):
        return False
    if command_string:
        return calls_installer(rest[0], installer)
    return rest[0] in (installer, './' + installer)


def load_changed_paths(root):
    spec = importlib.util.spec_from_file_location(
        'changed_paths', root / '.github' / 'actions' / 'changed-paths' / 'changed_paths.py')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def jobs_of(lines):
    """{job id: {'name': str | None, 'needs': [str], 'always': bool, 'if': str,
    'concurrency': {'group': str, 'cancel-in-progress': str} | None, 'matrix': bool}}.

    `needs:` is read in its inline forms, `needs: a` and `needs: [a, b]`; a
    block sequence reads as no dependency at all, which the caller sees as
    a report job that waits for nothing.
    """
    jobs, current, reading_if, reading_concurrency = {}, None, False, False
    inside = False
    for line in lines:
        if line.rstrip() == 'jobs:':
            inside = True
            continue
        if not inside:
            continue
        if TOP.match(line):
            break
        match = JOB.match(line)
        if match:
            current = {'name': None, 'needs': [], 'always': False, 'if': '', 'concurrency': None, 'matrix': False}
            reading_if = reading_concurrency = False
            jobs[match.group(1)] = current
            continue
        if current is None:
            continue
        field = FIELD.match(line)
        if not field:
            if reading_if and line.startswith(' ' * 6):
                current['if'] += ' ' + line.strip()
            setting = CONCURRENCY.match(line)
            if reading_concurrency and setting:
                current['concurrency'][setting.group(1)] = setting.group(2)
            continue
        reading_if = reading_concurrency = False
        key, value = field.group(1), field.group(2)
        if key == 'name':
            current['name'] = value
        elif key == 'needs':
            current['needs'] = [n.strip() for n in value.strip('[]').split(',') if n.strip()]
        elif key == 'if':
            current['always'] = value == 'always()'
            current['if'] = value
            reading_if = value in ('>-', '>', '|', '|-')
        elif key == 'concurrency':
            current['concurrency'] = {'group': value} if value else {}
            reading_concurrency = not value
        elif key == 'strategy':
            current['matrix'] = True
    return jobs


def concurrency_problems(workflow, lines, jobs):
    """What is wrong with the concurrency groups of a workflow that cancels
    a superseded run job by job: one in JOB_GROUPS, or whose jobs carry
    `concurrency:`."""
    if workflow not in JOB_GROUPS and all(fields['concurrency'] is None for fields in jobs.values()):
        return []
    out = []
    if workflow_concurrency(lines) is not None:
        out.append(f'{workflow}: remove workflow-level `concurrency:`: a replacement may skip jobs '
                   'the cancelled run still owes; give main jobs independent run-id groups '
                   '(docs/design/ci-checks.md, "Concurrency")')
    for job, fields in sorted(jobs.items()):
        if job.endswith('-report'):
            if fields['concurrency'] is not None:
                out.append(f'{workflow}: remove `{job}`\'s `concurrency:`: a report job has to run in a '
                           'cancelled run too, and in another job\'s group it can cancel that job')
            continue
        group = GROUP.replace('JOB_ID', job + (MATRIX if fields['matrix'] else ''))
        if fields['concurrency'] != {'group': group, 'cancel-in-progress': CANCEL}:
            out.append(f'{workflow}: give `{job}` exactly `concurrency: {{group: {group}, '
                       f'cancel-in-progress: {CANCEL}}}`, as a block (docs/design/ci-checks.md, "Concurrency")')
    return out


def triggers(text):
    """The path-filter flag, present required events, merge-group branch-filter
    flag and problems of the YAML `on:` mapping."""
    data = workflow_yaml(text)
    if isinstance(data, str):
        return False, set(), False, [data]
    data = data['on']
    if not isinstance(data, dict):
        return False, set(), False, ['use an event mapping under `on:`']
    filtered, events, branches, problems = False, set(), False, []
    for event, fields in data.items():
        if event in REQUIRED_TRIGGERS:
            events.add(event)
        if fields is None:
            continue
        if not isinstance(fields, dict):
            if event in REQUIRED_TRIGGERS:
                problems.append(f'`{event}:` needs a mapping of trigger options or no options')
            continue
        filtered |= bool({'paths', 'paths-ignore'} & fields.keys())
        branches |= event == 'merge_group' and bool({'branches', 'branches-ignore'} & fields.keys())
        if event in REQUIRED_TRIGGERS and 'types' in fields:
            types = fields['types']
            items = [types] if isinstance(types, str) else types
            if not isinstance(items, list) or REQUIRED_TRIGGERS[event] not in items:
                problems.append(f'`{event}:` types must include `{REQUIRED_TRIGGERS[event]}`: '
                                f'use `types: [{REQUIRED_TRIGGERS[event]}]`')
    return filtered, events, branches, problems


def workflow_concurrency(lines):
    """The YAML workflow-level concurrency settings, None when absent, or an
    error string which cannot match a permitted setting."""
    data = workflow_yaml('\n'.join(lines))
    return data if isinstance(data, str) else data['concurrency']


def trigger_filters(text):
    """[(event, key, [pattern] or None)]: each `paths` and `paths-ignore`
    list under `on:`, read from the YAML nodes; None where it is not a
    list of plain strings. A str says why the file cannot be read."""
    data = workflow_yaml(text)
    if isinstance(data, str):
        return data
    out = []
    if not isinstance(data['on'], dict):
        return out
    for event, fields in data['on'].items():
        for key in ('paths', 'paths-ignore'):
            if not isinstance(fields, dict) or key not in fields:
                continue
            listed = fields[key]
            ok = isinstance(listed, list) and listed and all(isinstance(pattern, str) for pattern in listed)
            out.append((event, key, listed if ok else None))
    return out


def filter_patterns(lines):
    """Every pattern passed to the changed-paths action, as (key, pattern),
    and a problem for each step that passes no filter or writes it in a
    form this cannot read. The patterns have to be checkable, so only the
    block scalar `paths: |` is accepted under the action's `with:`."""
    out, problems = [], []
    for i, line in enumerate(lines):
        if not USES.match(line):
            continue
        step = len(line) - len(line.lstrip())
        found = False
        for j in range(i + 1, len(lines)):
            item = lines[j]
            if not item.strip():
                break
            indent = len(item) - len(item.lstrip())
            if indent < step or item.lstrip().startswith('- '):
                break
            match = FILTER.match(item)
            if not match:
                continue
            found = True
            if match.group(3).strip() != '|':
                problems.append(f'line {j + 1}: the changed-paths filter is not a `|` block')
                continue
            for pattern in lines[j + 1:]:
                # A blank line is part of a block scalar, not its end.
                if not pattern.strip():
                    continue
                if len(pattern) - len(pattern.lstrip()) <= len(match.group(1)):
                    break
                text = pattern.strip()
                if not text.startswith('#'):
                    out.append((match.group(2), text))
        if not found:
            problems.append(f'line {i + 1}: the changed-paths step passes no filter')
    return out, problems


def label_gated(jobs):
    """The jobs whose condition reads the pull request's labels, and the
    jobs that wait for one of those."""
    gated = {job for job, fields in jobs.items() if LABELS in fields['if']}
    while True:
        more = {job for job, fields in jobs.items()
                if job not in gated and gated.intersection(fields['needs'])}
        if not more:
            return gated
        gated |= more


def required_names(note):
    """The check names of the note's required-check table."""
    lines = note.read_text(encoding='utf-8').splitlines()
    if SECTION not in lines:
        raise SystemExit(f'workflow-check: {note} has no "{SECTION}" section')
    names = []
    for line in lines[lines.index(SECTION):]:
        if line.startswith('#') and names:
            break
        match = ROW.match(line)
        if match and match.group(1) != 'Check':
            names.append((match.group(1), match.group(2)))
    return names


def unlisted_workflows(root):
    """The file names of the workflows that carry the line UNLISTED: their
    checks are not required in the table."""
    return {workflow.name for workflow in workflow_files(root)
            if UNLISTED in (line.strip() for line in workflow.read_text(encoding='utf-8').splitlines())}


def workflow_files(root):
    """Every workflow GitHub runs: .yml and .yaml files alike."""
    return sorted(path for path in (root / '.github' / 'workflows').iterdir()
                  if path.is_file() and path.suffix in WORKFLOW_SUFFIXES)


# Ruby's standard YAML library (Psych) parses each file for the pin check,
# and the check walks the node tree it builds rather than loading it into
# objects: a key is compared as the string it is written as, so YAML 1.1's
# booleans (`on`, `yes`), merge keys and duplicate keys cannot hide a step.
# Every `uses` key is read wherever it appears, anchored subtrees included;
# an alias is resolved through the anchors defined before it.
YAML_PARSE = r'''
require "json"
require "psych"
begin
  stream = Psych.parse_stream(STDIN.read)
rescue Psych::SyntaxError => e
  abort e.message
end
documents = stream.children.size
abort "it holds #{documents} YAML documents; a workflow or action file holds one" if documents > 1
'''
PARSE = YAML_PARSE + r'''
anchors, out = {}, []
resolve = lambda do |node|
  next node unless node.is_a?(Psych::Nodes::Alias)
  anchors[node.anchor] or out << { line: node.start_line + 1, error: "the alias *#{node.anchor} names no anchor" }
  anchors[node.anchor]
end
walk = lambda do |node|
  anchors[node.anchor] = node if !node.is_a?(Psych::Nodes::Alias) && node.respond_to?(:anchor) && node.anchor
  resolve.(node) if node.is_a?(Psych::Nodes::Alias)
  if node.is_a?(Psych::Nodes::Mapping)
    node.children.each_slice(2) do |key, value|
      walk.(key)
      name = key.is_a?(Psych::Nodes::Alias) ? anchors[key.anchor] : key
      if name.is_a?(Psych::Nodes::Scalar) && name.value == "run"
        script = value.is_a?(Psych::Nodes::Alias) ? anchors[value.anchor] : value
        out << { line: value.start_line + 1, run: script.value } if script.is_a?(Psych::Nodes::Scalar)
      end
      if name.is_a?(Psych::Nodes::Scalar) && name.value == "uses"
        ref = value.is_a?(Psych::Nodes::Alias) ? anchors[value.anchor] : value
        out << if ref.is_a?(Psych::Nodes::Scalar)
                 { line: value.start_line + 1, ref: ref.value }
               else
                 { line: value.start_line + 1, error: "a uses value that is not a string" }
               end
      end
      walk.(value)
    end
  elsif node.respond_to?(:children) && node.children
    node.children.each { |child| walk.(child) }
  end
end
walk.(stream)
puts JSON.generate(out)
'''


PARSE_WORKFLOW = YAML_PARSE + r'''
mapping = lambda do |node|
  abort "use a mapping for the workflow, its triggers and its concurrency" unless node.is_a?(Psych::Nodes::Mapping)
  abort "remove explicit YAML tags from workflow mappings" if node.tag
  out = {}
  node.children.each_slice(2) do |key, value|
    abort "use scalar keys in the workflow, its triggers and its concurrency" unless key.is_a?(Psych::Nodes::Scalar)
    abort "remove explicit YAML tags from workflow keys" if key.tag
    abort "expand YAML merge keys in the workflow, its triggers and its concurrency" if key.value == "<<"
    abort "duplicate YAML key: #{key.value}" if out.key?(key.value)
    out[key.value] = value
  end
  out
end
decode = lambda do |node|
  abort "remove explicit YAML tags from trigger and concurrency options" if node.respond_to?(:tag) && node.tag
  case node
  when Psych::Nodes::Mapping
    mapping.(node).transform_values { |value| decode.(value) }
  when Psych::Nodes::Sequence
    node.children.map { |value| decode.(value) }
  when Psych::Nodes::Scalar
    if node.plain && ["", "~", "null", "Null", "NULL"].include?(node.value)
      nil
    else
      node.value
    end
  else
    abort "expand YAML aliases in trigger and concurrency options"
  end
end
root = stream.children.first&.root
top = root ? mapping.(root) : {}
events = top["on"]
setting = top["concurrency"]
abort "use a mapping for workflow concurrency" if setting && !setting.is_a?(Psych::Nodes::Mapping)
puts JSON.generate({ "on" => events ? decode.(events) : {}, "concurrency" => setting ? decode.(setting) : nil })
'''


# Every string value with the keys and indexes that lead to it. An alias is
# read again where it stands, so an anchor cannot carry a value elsewhere.
PARSE_SCALARS = YAML_PARSE + r'''
anchors, out, open = {}, [], []
walk = lambda do |node, path|
  if node.is_a?(Psych::Nodes::Alias)
    target = anchors[node.anchor]
    abort "the alias *#{node.anchor} names no anchor, or one around it" if target.nil? || open.include?(target)
    next walk.(target, path)
  end
  anchors[node.anchor] = node if node.respond_to?(:anchor) && node.anchor
  open.push(node)
  case node
  when Psych::Nodes::Mapping
    node.children.each_slice(2) do |key, value|
      walk.(key, path + ["<key>"])
      name = key.is_a?(Psych::Nodes::Alias) ? anchors[key.anchor] : key
      walk.(value, path + [name.is_a?(Psych::Nodes::Scalar) ? name.value : "<key>"])
    end
  when Psych::Nodes::Sequence
    node.children.each_with_index { |child, i| walk.(child, path + [i]) }
  when Psych::Nodes::Scalar
    out << { line: node.start_line + 1, path: path, value: node.value }
  end
  open.pop
end
root = stream.children.first&.root
walk.(root, []) if root
puts JSON.generate(out)
'''


@functools.cache
def workflow_yaml(text):
    """{'on': the decoded trigger mapping, 'concurrency': the decoded
    workflow-level setting or None}, or an error string."""
    return read_yaml(text, PARSE_WORKFLOW)


def read_yaml(text, program):
    """The JSON result of a Psych node reader, or an error string."""
    try:
        run = subprocess.run(['ruby', '--disable-gems', '-e', program], input=text, capture_output=True, text=True,
                             timeout=60)
    except FileNotFoundError:
        return 'ruby is not installed; the workflow check parses YAML with its standard library (Psych)'
    if run.returncode != 0:
        return 'not readable as YAML: ' + (run.stderr.strip().splitlines() or ['ruby failed'])[-1]
    return json.loads(run.stdout)


@functools.lru_cache(maxsize=512)
def yaml_entries(text):
    """[{'line': n, 'ref': str} or {'line': n, 'error': str}] for the `uses`
    keys of a file and [{'line': n, 'run': str}] for its `run` keys with a
    string value, decoded from whatever quoting or block form it is written
    in, or a str saying why the file cannot be read."""
    return read_yaml(text, PARSE)


@functools.lru_cache(maxsize=512)
def yaml_scalars(text):
    """[{'line': n, 'path': [key or index, ...], 'value': str}] for every
    string of a file, or a str saying why the file cannot be read."""
    return read_yaml(text, PARSE_SCALARS)


def pin_problems(root, path, seen):
    """What is wrong with the refs of one workflow or action file, and of the
    local actions and workflows it calls (`./...`), each read once."""
    if path in seen:
        return []
    seen.add(path)
    name = path.relative_to(root)
    entries = yaml_entries(path.read_text(encoding='utf-8'))
    if isinstance(entries, str):
        return [f'{name}: {entries}']
    out = []
    for entry in entries:
        if 'run' in entry:
            continue
        where, ref = f'{name}: line {entry["line"]}: ', entry.get('ref')
        if ref is None:
            out.append(where + entry['error'])
        elif ref.startswith('./'):
            target = (root / ref).resolve()
            files = [target] if target.suffix in WORKFLOW_SUFFIXES else [target / 'action.yml', target / 'action.yaml']
            found = [f for f in files if f.is_file()]
            if not target.is_relative_to(root.resolve()) or not found:
                out.append(f'{where}{ref} names no action or workflow file in this repository')
            for f in found:
                out += pin_problems(root, root / f.relative_to(root.resolve()), seen)
        elif not PINNED.match(ref):
            out.append(f'{where}`{ref}` is not pinned: use the full lowercase commit sha with the '
                       'version as a comment (`owner/repo@<40-hex sha> # vX.Y.Z`), as every other step does')
    return out


def canonical(expression):
    """A GitHub expression in one spelling: no space outside a string, names
    in lower case, `['name']` as `.name`, and its strings emptied."""
    tokens = [t for t in TOKEN.findall(expression) if t.strip()]
    out = []
    while tokens:
        token = tokens.pop(0)
        if token == '[' and len(tokens) > 1 and NAME_STRING.match(tokens[0]) and tokens[1] == ']':
            out.append('.' + tokens.pop(0)[1:-1].lower())
            tokens.pop(0)
        else:
            out.append("''" if token.startswith("'") else token.lower())
    return ''.join(out)


def bucket_problems(workflow, text):
    """Where a workflow would print the corpus bucket's name: each expression
    that reads the variable, or variables it does not name, other than BUCKET
    and the secrets a job hands to the workflow it calls."""
    scalars = yaml_scalars(text)
    if isinstance(scalars, str):
        return [f'{workflow}: {scalars}']
    calls = {tuple(s['path'][:2]) for s in scalars if len(s['path']) == 3 and s['path'][0::2] == ['jobs', 'uses']}
    problems = []
    for scalar in scalars:
        path, value = scalar['path'], scalar['value']
        if len(path) == 4 and path[0::2] == ['jobs', 'secrets'] and tuple(path[:2]) in calls:
            continue
        found = EXPRESSION.findall(value) if '${{' in value else [value] if path[-1:] == ['if'] else []
        for expression in map(canonical, found):
            if expression != canonical(BUCKET[3:-2]) and READS_BUCKET.search(expression):
                problems.append(f'{workflow}: line {scalar["line"]}: the log could print the corpus bucket: write '
                                f'{BUCKET}, and read any other variable as `vars.NAME`')
    return problems


def toolchain_problems(workflow, text, channel):
    """The steps of a workflow that install another Rust version than the
    one of rust-toolchain.toml, `channel`, or than their job's in
    OTHER_TOOLCHAINS."""
    scalars = yaml_scalars(text)
    if isinstance(scalars, str):
        return [f'{workflow}: {scalars}']
    values = {tuple(s['path']): s['value'] for s in scalars}
    problems = []
    for scalar in scalars:
        path = tuple(scalar['path'])
        if path[-1:] != ('uses',) or not scalar['value'].lower().startswith(RUST_INSTALLER):
            continue
        job = path[1] if path[0] == 'jobs' else None
        wanted = OTHER_TOOLCHAINS.get((workflow, job), channel)
        found = values.get(path[:-1] + ('with', 'toolchain'))
        if found != wanted:
            problems.append(f'{workflow}: line {scalar["line"]}: the job `{job}` installs Rust `{found}`: write '
                            f'`toolchain: {wanted}`, or list the job in OTHER_TOOLCHAINS (scripts/workflow_check.py) '
                            'if it needs another version than rust-toolchain.toml\'s')
    return problems


def check(root):
    problems = []
    channel = tomllib.loads((root / 'rust-toolchain.toml').read_text(encoding='utf-8'))['toolchain']['channel']
    if not RUST_VERSION.match(channel):
        problems.append(f'rust-toolchain.toml: the channel `{channel}` can move to a new compiler without a change '
                        'here: name one version (`X.Y.Z`)')
    unlisted = unlisted_workflows(root)
    changed_paths = load_changed_paths(root)
    workflows = workflow_files(root)
    seen = set()
    jobs = {}        # workflow file name -> job id -> fields
    names = {}       # check name -> [(workflow, job id)]
    for path in workflows:
        lines = path.read_text(encoding='utf-8').splitlines()
        if path.name in unlisted:
            data = workflow_yaml('\n'.join(lines))
            if isinstance(data, str):
                problems.append(f'{path.name}: {data}')
            else:
                events = data['on']
                if isinstance(events, str):
                    events = [events]
                if isinstance(events, (list, dict)) and 'merge_group' in events:
                    problems.append(f'{path.name}: remove `merge_group:` from a workflow marked not required; '
                                    'keep its PR, main and full-tier triggers')
        jobs[path.name] = found = jobs_of(lines)
        if not found:
            problems.append(f'{path.name}: no job found; the parser expects two-space job ids')
        for job, fields in found.items():
            names.setdefault(fields['name'] or job, []).append((path.name, job))
        problems += pin_problems(root, path, seen)
        problems += concurrency_problems(path.name, lines, found)
        if path.name not in REGISTERED:
            problems += bucket_problems(path.name, path.read_text(encoding='utf-8'))
            problems += toolchain_problems(path.name, path.read_text(encoding='utf-8'), channel)
        patterns, bad = filter_patterns(lines)
        problems.extend(f'{path.name}: {problem}' for problem in bad)
        for key, pattern in patterns:
            try:
                changed_paths.to_regex(pattern)
            except SystemExit as error:
                problems.append(f'{path.name}: {key}: {error}')
        entries = yaml_entries(path.read_text(encoding='utf-8'))
        for pins in ORACLE_PINS:
            if isinstance(entries, str) or not any(
                    calls_installer(script, pins[1]) for entry in entries if 'run' in entry
                    for script in entry['run'].splitlines()):
                continue
            filters = trigger_filters(path.read_text(encoding='utf-8'))
            if isinstance(filters, str):
                problems.append(f'{path.name}: {filters}')
                filters = []
            for event, key, listed in filters:
                if listed is None:
                    problems.append(f'{path.name}: the `{key}` filter of `{event}` is not a list this check reads')
                    continue
                try:
                    regexes = [changed_paths.to_regex(pattern) for pattern in listed]
                except SystemExit as error:
                    problems.append(f'{path.name}: {key} of `{event}`: {error}')
                    continue
                for pin in pins:
                    if any(r.match(pin) for r in regexes) == (key == 'paths-ignore'):
                        fix = 'take it out of' if key == 'paths-ignore' else 'add it to'
                        problems.append(f'{path.name}: runs the oracle FFmpeg installer, but a change of {pin} '
                                        f'does not start it: {fix} the `{key}` of `{event}`')

    for action in sorted((root / '.github' / 'actions').glob('*/action.y*ml')):
        problems += pin_problems(root, action, seen)

    for name, where in sorted(names.items()):
        if len(where) > 1:
            places = ', '.join(f'{w}:{j}' for w, j in where)
            problems.append(f'check name `{name}` is reported by more than one job: {places}')

    note = root / 'docs' / 'design' / 'ci-checks.md'
    listed = required_names(note)
    reports = {}     # workflow file name -> its required report jobs
    for name, workflow in listed:
        if workflow in unlisted:
            problems.append(f'{note.name} requires `{name}` of {workflow}, which is marked not required')
            continue
        where = names.get(name)
        if not where:
            problems.append(f'{note.name} requires `{name}`, which no job reports')
            continue
        if where[0][0] != workflow:
            problems.append(f'{note.name} puts `{name}` in {workflow}, but it is in {where[0][0]}')
            continue
        lines = (root / '.github' / 'workflows' / workflow).read_text().splitlines()
        filtered, events, branches, bad = triggers('\n'.join(lines))
        problems.extend(f'{workflow}: {problem}' for problem in bad)
        if filtered:
            problems.append(f'{workflow}: required `{name}`, but the trigger carries a path filter, '
                            'so the check is not reported on every pull request')
        if 'pull_request' not in events:
            problems.append(f'{workflow}: required `{name}`, but the workflow has no '
                            '`pull_request:` trigger, so the check is never reported on one')
        if 'merge_group' not in events:
            problems.append(f'{workflow}: required `{name}`, but the workflow has no `merge_group:` trigger '
                            '(`types: [checks_requested]`), so the merge queue waits for the check until it '
                            'times out (docs/design/ci-checks.md, "The merge queue")')
        if branches:
            problems.append(f'{workflow}: required `{name}`, but the `merge_group:` trigger carries a branch '
                            'filter, so a group the filter leaves out never reports the check: remove it '
                            '(docs/design/ci-checks.md, "The merge queue")')
        setting = workflow_concurrency(lines)
        by_job = workflow in JOB_GROUPS or any(fields['concurrency'] is not None for fields in jobs[workflow].values())
        if not by_job and setting != {'group': WORKFLOW_GROUP, 'cancel-in-progress': WORKFLOW_CANCEL}:
            problems.append(f'{workflow}: required `{name}`, so give the workflow exactly `concurrency: '
                            f'{{group: {WORKFLOW_GROUP}, cancel-in-progress: {WORKFLOW_CANCEL}}}`, as a block: '
                            'supersede PRs and main pushes, never merge groups '
                            '(docs/design/ci-checks.md, "The merge queue")')
        job = where[0][1]
        fields = jobs[workflow][job]
        if not job.endswith('-report'):
            continue
        if not fields['always']:
            problems.append(f'{workflow}: the report job `{job}` needs `if: always()`')
        # A job whose condition reads the pull request's labels may not be
        # covered: the label set belongs to the pull request, not to the
        # commit, so the same commit would report differently before and
        # after a label changed (docs/design/ci-checks.md).
        labelled = label_gated(jobs[workflow])
        for other in sorted(labelled & set(fields['needs'])):
            problems.append(f'{workflow}: the report job `{job}` waits for `{other}`, '
                            'whose condition reads the pull request labels')
        reports.setdefault(workflow, set()).add(job)

    for workflow, covering in sorted(reports.items()):
        found = jobs[workflow]
        covered = set().union(*(found[job]['needs'] for job in covering))
        missing = sorted(set(found) - covering - label_gated(found) - covered)
        if missing:
            problems.append(f'{workflow}: no report job waits for ' + ', '.join(missing))

    required = {name for name, _ in listed}
    for workflow, found in jobs.items():
        if workflow in unlisted:
            continue
        for job in found:
            if job.endswith('-report') and job not in required:
                problems.append(f'{workflow}: the report job `{job}` is not in {note.name}')
    return problems


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--root', type=pathlib.Path, default=pathlib.Path(__file__).resolve().parents[1])
    args = parser.parse_args()
    problems = check(args.root)
    for problem in problems:
        print(problem, file=sys.stderr)
    if problems:
        print(f'{len(problems)} problem(s); see docs/design/ci-checks.md', file=sys.stderr)
        return 1
    print('workflow-check: the required checks and the workflows agree')
    return 0


if __name__ == '__main__':
    sys.exit(main())
