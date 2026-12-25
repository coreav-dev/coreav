"""bench-guard's build step, run against a stand-in cargo in a throwaway
repository: every build's failure fails the step, base and head binaries
land on their own sides, and the same-binary check still holds."""

import json
import os
import pathlib
import shutil
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
STEP = "- name: Build the base commit's binaries and the head's"
COUNT_BASE = "- name: Count the base commit's instructions (pull requests and merge groups)"
COUNT_HEAD = "- name: Count instructions"
ATTRIBUTE = "- name: Attribute a startup regression"

CARGO = r"""#!/bin/bash
target=target; profile=; features=; json=0
while [ $# -gt 0 ]; do
  case "$1" in
    --target-dir) target=$2; shift;;
    --profile) profile=$2; shift;;
    --features) features=$2; shift;;
    --message-format=*) json=1;;
  esac
  shift
done
case "$PWD" in */base) side=base;; *) side=head;; esac
if [ -n "$features" ]; then name=$side-decoder; else name=$side; fi
delay=STUB_DELAY_${name//-/_}
sleep "${!delay:-0.1}"
if [ "${STUB_FAIL:-}" = "$name" ]; then echo "error: $name failed" >&2; exit 101; fi
if [ "${STUB_KILL:-}" = "$name" ]; then kill -9 $$; fi
if [ "${STUB_MISSING:-}" = "$name" ]; then exit 0; fi
mkdir -p "$target/$profile"
if [ "${STUB_SAME:-}" = 1 ]; then
  echo same > "$target/$profile/coreav"
else
  echo "$(cat source.txt) $features" > "$target/$profile/coreav"
fi
if [ "$json" = 1 ]; then
  echo '{"reason":"compiler-artifact","target":{"name":"coreav","kind":["bin"]},"fresh":'"${STUB_FRESH:-false}"'}'
fi
"""


# Stands in for scripts/bench_guard.py: records its arguments and what the
# binaries they name hold.
GUARD = r"""import json, os, pathlib, signal, sys
args = dict(zip(sys.argv[1:], sys.argv[2:]))
named = {option: args[option] for option in ("--coreav", "--decoder-coreav") if option in args}
with open(os.environ["STUB_COUNTS"], "a") as log:
    log.write(json.dumps({"named": named, "held": {o: pathlib.Path(p).read_text() for o, p in named.items()},
                          "decoder": pathlib.Path("target/decoder/dist/coreav").exists()}) + "\n")
if os.environ.get("STUB_DAMAGE"):
    pathlib.Path(os.environ["STUB_DAMAGE"]).write_text("damaged\n")
if os.environ.get("STUB_REMOVE"):
    pathlib.Path(os.environ["STUB_REMOVE"]).unlink()
if os.environ.get("STUB_KILL_STEP"):
    os.killpg(0, signal.SIGKILL)
if os.environ.get("STUB_LOCK"):
    pathlib.Path(os.environ["STUB_LOCK"]).chmod(0o555)
sys.exit(int(os.environ.get("STUB_EXIT", "0")))
"""


def step_script(step=STEP):
    lines = (ROOT / ".github/workflows/ci.yml").read_text().splitlines()
    start = next(i for i, line in enumerate(lines) if line.strip() == step)
    run = next(i for i in range(start, len(lines)) if lines[i].strip() == "run: |")
    indent = len(lines[run + 1]) - len(lines[run + 1].lstrip())
    body = []
    for line in lines[run + 1:]:
        if line.strip() and len(line) - len(line.lstrip()) < indent:
            break
        body.append(line[indent:])
    return "\n".join(body) + "\n"


class BuildStep(unittest.TestCase):
    def run_step(self, old_base=False, stale_decoder=False, old_head=False, stale_head_decoder=False, **env):
        work = pathlib.Path(tempfile.mkdtemp(prefix="bench-guard-builds-"))
        self.addCleanup(shutil.rmtree, work, ignore_errors=True)
        stubs, temp, repo = work / "stubs", work / "temp", work / "repo"
        for directory in (stubs, temp, repo / "crates/coreav-cli", repo / "target"):
            directory.mkdir(parents=True)
        (stubs / "cargo").write_text(CARGO)
        (stubs / "cargo").chmod(0o755)
        (work / "step.sh").write_text(step_script())

        def write(cargo, cli, source):
            (repo / "Cargo.toml").write_text(cargo)
            (repo / "crates/coreav-cli/Cargo.toml").write_text(cli)
            (repo / "source.txt").write_text(source + "\n")
            (repo / "crates/coreav-cli/lib.rs").write_text(f"// {source}\n")

        def git(*args):
            subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@t", *args],
                           cwd=repo, check=True, capture_output=True)

        git("init", "-q")
        current = ("[profile.dist]\n", "ffmpeg-fallback = []\naac = []\n")
        write(*(("", "") if old_base else current), "base")
        git("add", "-A")
        git("commit", "-qm", "base")
        write(*(("[profile.dist]\n", "") if old_head else current), "head")
        git("commit", "-qam", "head")
        if stale_decoder:
            (repo / "target/decoder/release").mkdir(parents=True)
            (repo / "target/decoder/release/coreav").write_text("stale\n")
        if stale_head_decoder:
            (repo / "target/decoder/dist").mkdir(parents=True)
            (repo / "target/decoder/dist/coreav").write_text("stale\n")
        github_env = work / "github-env"
        github_env.write_text("")
        environment = {**os.environ, "PATH": f"{stubs}{os.pathsep}{os.environ['PATH']}",
                       "RUNNER_TEMP": str(temp), "GITHUB_ENV": str(github_env),
                       "GITHUB_WORKSPACE": str(repo), "COMPARE": "true", "GROUP_BASE": "", **env}
        result = subprocess.run(["bash", "-e", str(work / "step.sh")], cwd=repo, env=environment,
                                capture_output=True, text=True, timeout=60)
        exported = dict(line.split("=", 1) for line in github_env.read_text().splitlines())
        return result, exported, temp, repo

    def test_every_build_lands_on_its_own_side(self):
        result, exported, temp, repo = self.run_step()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual((temp / "coreav-base").read_text(), "base \n")
        self.assertEqual((temp / "coreav-base-decoder").read_text(), "base ffmpeg-fallback,aac\n")
        self.assertEqual((repo / "target/dist/coreav").read_text(), "head \n")
        self.assertEqual((repo / "target/decoder/dist/coreav").read_text(), "head ffmpeg-fallback,aac\n")
        base = subprocess.run(["git", "rev-parse", "HEAD^1"], cwd=repo, check=True,
                              capture_output=True, text=True).stdout.strip()
        self.assertEqual(exported, {
            "BASE": base,
            "BASE_DECODER": f"--decoder-coreav {temp}/coreav-base-decoder",
            "DECODER": f"--decoder-coreav {repo}/target/decoder/dist/coreav",
        })
        for name in ("base", "base-decoder", "head", "head-decoder"):
            self.assertIn(f"The {name} build (exit 0)", result.stdout)

    def test_any_failed_build_fails_the_step_before_anything_is_counted(self):
        for env in ({"STUB_FAIL": "base", "STUB_DELAY_base": "0.5"},
                    {"STUB_FAIL": "head-decoder", "STUB_DELAY_head_decoder": "0"},
                    {"STUB_KILL": "base-decoder"},
                    {"STUB_FAIL": "head"}):
            with self.subTest(env=env):
                result, exported, _, _ = self.run_step(**env)
                name = env.get("STUB_FAIL") or env["STUB_KILL"]
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"::error::the {name} build failed", result.stdout)
                self.assertEqual(exported, {})

    def test_a_base_build_that_leaves_no_binary_fails_the_step(self):
        for name in ("base", "base-decoder"):
            with self.subTest(name=name):
                result, exported, _, _ = self.run_step(STUB_MISSING=name)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"The {name} build (exit 0)", result.stdout)
                self.assertNotIn("BASE", exported)

    def test_a_head_binary_equal_to_the_base_s_must_have_been_compiled(self):
        result, _, _, _ = self.run_step(STUB_SAME="1", STUB_FRESH="true")
        self.assertEqual(result.returncode, 1)
        self.assertIn("the base and head builds are the same binary", result.stdout)
        result, _, _, _ = self.run_step(STUB_SAME="1", STUB_FRESH="false")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("do not reach the native coreav binary", result.stdout)

    def test_a_base_without_the_fallback_counts_no_stale_decoder(self):
        result, exported, temp, _ = self.run_step(old_base=True, stale_decoder=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn("BASE_DECODER", exported)
        self.assertFalse((temp / "coreav-base-decoder").exists())
        self.assertEqual((temp / "coreav-base").read_text(), "base \n")

    def test_a_head_without_the_fallback_counts_no_stale_decoder(self):
        result, exported, _, _ = self.run_step(old_head=True, stale_head_decoder=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn("DECODER", exported)
        self.assertIn("BASE_DECODER", exported)

    def test_a_push_builds_only_the_head(self):
        result, exported, temp, repo = self.run_step(COMPARE="false")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(exported, {"DECODER": f"--decoder-coreav {repo}/target/decoder/dist/coreav"})
        self.assertFalse((temp / "coreav-base").exists())


class CountSteps(unittest.TestCase):
    """The base is counted at the paths the head is, and the head's binaries
    are back, unchanged, however the base's count ends."""

    def setUp(self):
        self.work = pathlib.Path(tempfile.mkdtemp(prefix="bench-guard-counts-"))
        self.addCleanup(shutil.rmtree, self.work, ignore_errors=True)
        self.temp, self.repo = self.work / "temp", self.work / "repo"
        self.shipped = self.repo / "target/dist/coreav"
        self.decoder = self.repo / "target/decoder/dist/coreav"
        for path in (self.shipped, self.decoder):
            (path.parent / "deps").mkdir(parents=True)
            path.write_text(f"head {path.relative_to(self.repo)}\n")
            os.link(path, path.parent / "deps/coreav-0")
        self.temp.mkdir()
        (self.temp / "coreav-base").write_text("base\n")
        (self.temp / "coreav-base-decoder").write_text("base decoder\n")
        (self.repo / "scripts").mkdir()
        (self.repo / "scripts/bench_guard.py").write_text(GUARD)
        for args in (["init", "-q"], ["add", "scripts"], ["commit", "-qm", "head"]):
            subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@t", *args],
                           cwd=self.repo, check=True, capture_output=True)

    def count(self, step, base_decoder=True, **env):
        environment = {**os.environ, "RUNNER_TEMP": str(self.temp), "GITHUB_WORKSPACE": str(self.repo),
                       "GITHUB_STEP_SUMMARY": str(self.work / "summary"), "BASE": "HEAD",
                       "STUB_COUNTS": str(self.work / "counts"), "AGAINST": "base.json", "LIMIT": "",
                       "DECODER": f"--decoder-coreav {self.repo}/target/decoder/dist/coreav", **env}
        environment.pop("BASE_DECODER", None)
        if base_decoder:
            environment["BASE_DECODER"] = f"--decoder-coreav {self.temp}/coreav-base-decoder"
        return subprocess.run(["bash", "-e", "-c", step_script(step)], cwd=self.repo, env=environment,
                              capture_output=True, text=True, timeout=60, start_new_session=True)

    def attributed(self):
        """What the step after a failure runs."""
        stubs, ran = self.work / "stubs", self.work / "ran"
        stubs.mkdir(exist_ok=True)
        (stubs / "valgrind").write_text('#!/bin/bash\ncat "$3" >> "$STUB_RAN"\n')
        (stubs / "callgrind_annotate").write_text("#!/bin/bash\n")
        for path in (*stubs.iterdir(), self.temp / "coreav-base", self.shipped):
            if path.exists():
                path.chmod(0o755)
        ran.write_text("")
        environment = {**os.environ, "PATH": f"{stubs}{os.pathsep}{os.environ['PATH']}",
                       "RUNNER_TEMP": str(self.temp), "STUB_RAN": str(ran)}
        subprocess.run(["bash", "-e", "-c", step_script(ATTRIBUTE)], cwd=self.repo, env=environment,
                       check=True, capture_output=True, timeout=60)
        return ran.read_text().splitlines()

    def counted(self):
        log = self.work / "counts"
        return [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []

    def assert_head_is_back(self):
        for path in (self.shipped, self.decoder):
            self.assertEqual(path.read_text(), f"head {path.relative_to(self.repo)}\n")
            self.assertTrue(path.samefile(path.parent / "deps/coreav-0"))
            self.assertEqual(sorted(p.name for p in path.parent.iterdir()), ["coreav", "deps"])

    def test_the_base_is_counted_at_the_head_s_paths(self):
        for step in (COUNT_BASE, COUNT_HEAD):
            result = self.count(step)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assert_head_is_back()
        base, head = self.counted()
        self.assertEqual(base["named"], head["named"])
        self.assertEqual(base["held"], {"--coreav": "base\n", "--decoder-coreav": "base decoder\n"})
        self.assertEqual(head["held"], {"--coreav": "head target/dist/coreav\n",
                                        "--decoder-coreav": "head target/decoder/dist/coreav\n"})

    def test_a_failed_base_count_fails_the_step_and_puts_the_head_back(self):
        result = self.count(COUNT_BASE, STUB_EXIT="3")
        self.assertEqual(result.returncode, 3, result.stdout + result.stderr)
        self.assert_head_is_back()
        self.assertEqual(self.attributed(), ["base", "head target/dist/coreav"])

    def test_a_missing_base_binary_fails_the_step_before_anything_is_counted(self):
        for name in ("coreav-base", "coreav-base-decoder"):
            with self.subTest(name=name):
                (self.temp / name).rename(self.temp / "away")
                result = self.count(COUNT_BASE)
                (self.temp / "away").rename(self.temp / name)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(self.counted(), [])
                self.assert_head_is_back()

    def test_a_changed_head_binary_fails_the_step(self):
        for path in ("target/dist/coreav.head", "target/decoder/dist/coreav.head"):
            with self.subTest(path=path):
                self.setUp()
                result = self.count(COUNT_BASE, STUB_DAMAGE=path)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"{path.removesuffix('.head')}: FAILED", result.stdout)
                self.assertEqual(self.attributed(), ["base"])

    def test_a_head_binary_that_cannot_be_put_back_fails_the_step(self):
        result = self.count(COUNT_BASE, STUB_REMOVE="target/dist/coreav.head")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("target/decoder/dist/coreav: OK", result.stdout)
        self.assertEqual(self.attributed(), ["base"])

    def test_a_killed_step_never_runs_the_base_as_the_head_s(self):
        result = self.count(COUNT_BASE, STUB_KILL_STEP="1")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.shipped.read_text(), "base\n")
        self.assertEqual(self.attributed(), ["base"])

    @unittest.skipIf(os.geteuid() == 0, "root writes to a read-only directory")
    def test_a_base_binary_that_cannot_be_removed_is_never_run_as_the_head_s(self):
        self.addCleanup(self.shipped.parent.chmod, 0o755)
        result = self.count(COUNT_BASE, STUB_LOCK="target/dist")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.shipped.read_text(), "base\n")
        self.assertIn("target/decoder/dist/coreav: OK", result.stdout)
        self.assertEqual(self.attributed(), ["base"])

    def test_a_missing_head_binary_fails_the_step_before_anything_is_counted(self):
        self.shipped.unlink()
        self.assertNotEqual(self.count(COUNT_BASE).returncode, 0)
        self.assertEqual(self.counted(), [])

    def test_a_base_without_a_decoder_build_never_sees_the_head_s(self):
        result = self.count(COUNT_BASE, base_decoder=False)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        base, = self.counted()
        self.assertEqual(base["held"], {"--coreav": "base\n"})
        self.assertFalse(base["decoder"])
        self.assert_head_is_back()

    def test_a_base_decoder_does_not_outlive_its_count(self):
        shutil.rmtree(self.repo / "target/decoder")
        result = self.count(COUNT_BASE)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.counted()[0]["held"]["--decoder-coreav"], "base decoder\n")
        self.assertFalse(self.decoder.exists())


if __name__ == "__main__":
    unittest.main()
