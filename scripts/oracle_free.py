"""Run the explicitly oracle-free selection on an unregistered platform."""
import json
import os
from pathlib import Path
import platform
import re
import subprocess
import sys


ROOT = Path(__file__).resolve().parent.parent
RUN = '--run-test-program'


def roster():
    return json.loads((ROOT / 'test-support/oracle-dependent.json').read_text())


def command(arguments):
    if arguments[:2] != ['cargo', 'test']:
        raise ValueError('oracle-free selection requires cargo test')
    selected = roster()
    filters = sorted({name for names in selected.values() for name in names})
    if not filters:
        raise ValueError('oracle-dependent test selection is empty')
    result = list(arguments)
    if '--' not in result:
        result.append('--')
    result.append('--exact')
    for name in filters:
        result.extend(('--skip', name))
    return result


def command_by_program(arguments):
    """`arguments` with this script as Cargo's runner, which starts each test program.

    Windows takes command lines of up to 32,767 characters, and the whole
    roster is longer.
    """
    if arguments[:2] != ['cargo', 'test']:
        raise ValueError('oracle-free selection requires cargo test')
    runner = json.dumps([sys.executable, '-I', str(Path(__file__).resolve()), RUN])
    return [*arguments[:2], '--config', f"target.'cfg(all())'.runner = {runner}", *arguments[2:]]


def program(arguments, package):
    """The command of one test program of the package in the directory `package`."""
    selected = roster()
    folder = Path(package).resolve().relative_to(ROOT).as_posix()
    target = re.sub(r'-[0-9a-f]{16}$', '', Path(arguments[0]).stem)
    names = selected.get(f'{folder}/tests/{target}.rs')
    if names is None:
        names = [name for file, listed in selected.items() if file.startswith(f'{folder}/src/') for name in listed]
    result = list(arguments)
    if names:
        result.append('--exact')
    for name in names:
        result.extend(('--skip', name))
    return result


if __name__ == '__main__':
    arguments = sys.argv[1:]
    if arguments[:1] == [RUN]:
        arguments = program(arguments[1:], os.environ['CARGO_MANIFEST_DIR'])
    elif sys.platform == 'win32':
        arguments = command_by_program(arguments)
    elif sys.platform != 'darwin' or platform.machine() != 'arm64':
        arguments = command(arguments)
    sys.exit(subprocess.run(arguments, check=False).returncode)
