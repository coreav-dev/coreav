"""bench-guard's build step, run against a stand-in cargo in a throwaway
repository: every build's failure fails the step, base and head binaries
land on their own sides, and the same-binary check still holds."""

import os
import pathlib
import shutil
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
STEP = "- name: Build the base commit's binaries and the head's"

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


def step_script():
    lines = (ROOT / ".github/workflows/ci.yml").read_text().splitlines()
    start = next(i for i, line in enumerate(lines) if line.strip() == STEP)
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


if __name__ == "__main__":
    unittest.main()
