# CI checks: unique names, job-level path filters, report jobs

How the workflows under `.github/workflows` are shaped so that a branch
ruleset can require them. The exact list of names it requires is the table
under "Required status checks" below.

## Validation tiers

[Shorter PR validation](ci-tiers.md) records this branch's implemented fixture and npm changes, routine smoke checks, independent full suites, and exact-final-head verification procedure. Its forecasts remain assumptions, not measured improvements. Required context names are unchanged. Full H.264, arm64 conformance, and the three composed-transcode shards and merger belong to `ci-full.yml`, outside `ci-report`. The integrated HEVC tier keeps headers and eight synthetic pictures routine; complete archive and fixed-file work stays in its independent full workflow.

### Scheduled full runs already covered by main

Each full workflow first checks daily scheduled runs through the existing `merge-group-result` lookup. Only the newest main-push attempt of the same workflow at the exact scheduled SHA can cover it, and every registered full job, matrix leg and proof step must have succeeded. Running, failed, cancelled, mismatching, incomplete or unavailable evidence runs the full work. Covered dailies do no media or build work and write one line naming the covering run and attempt. Push filters, push events, daily cron times, manual dispatch and PR-only cancellation are unchanged; the metadata gate starts a runner only for the exact daily cron expression.

The claim is pinned in the coverage step's name. Trusted failure reporting independently verifies that exact attempt using Actions metadata and the same full-proof predicate, so legitimate covered skips do not become missing-work issues. No artifacts or logs are read with its issue-writing token. Other skipped or failed full jobs retain the existing failure path. Manual final-head verification never accepts push or scheduled coverage in place of its dispatches.

Coverage has no age limit. While main remains at one SHA, a successful covering push can suppress later daily runs. Each of `ci-full`, `vp9-corpus`, `vp9-conformance` and `hevc-conformance` also has one Sunday weekly schedule that bypasses the coverage gate and always runs the existing full jobs, even at a covered SHA. These weekly runs check external toolchain and runner-image drift and use the same trusted failure reporter as daily runs. Existing pinned-input caches remain in use: a cache hit can avoid remote acquisition, so weekly execution does not guarantee detection of changed or unavailable remote inputs.

HEVC's kernel-differential campaign is manual-only and runs only with automatic kernels, not with the scalar-forced input. It is separate from the registered C1 vector and four C2 census jobs, so a push or schedule does not need a job it cannot select. A failing campaign still makes its dispatch fail verification through the workflow conclusion; a scalar dispatch supplies no C3 credit. The campaign's two architectures, 600-second target budgets and private findings remain unchanged.

## Verify a correctness PR's final head

Prerequisite: all workflow files must be registered on the default branch. Before first use, register the new `ci-full.yml` in a dispatch-only change, then dispatch this branch's full implementation. Registration itself is not full-suite evidence.

1. Read the current branch and exact head from the pull API. Replace `N` with the PR number.

   ```bash
   N=448
   REPO=coreav-dev/coreav
   BRANCH="$(gh api "repos/$REPO/pulls/$N" --jq '.head.ref')"
   SHA="$(gh api "repos/$REPO/pulls/$N" --jq '.head.sha')"
   test "$(gh api "repos/$REPO/pulls/$N" --jq '.head.repo.full_name')" = "$REPO"
   ```

2. Dispatch all three workflows on that branch.

   ```bash
   gh workflow run ci-full.yml --repo "$REPO" --ref "$BRANCH"
   gh workflow run vp9-corpus.yml --repo "$REPO" --ref "$BRANCH"
   gh workflow run vp9-conformance.yml --repo "$REPO" --ref "$BRANCH" -f mode=conformance
   ```

3. Find the newest dispatch for each workflow at `$SHA` and `$BRANCH`. Use `gh api --paginate "repos/$REPO/actions/workflows/WORKFLOW/runs?event=workflow_dispatch&head_sha=$SHA&per_page=100"` with each workflow filename. Check the run's branch, SHA, creation time, and latest `run_attempt`. Wait for those exact runs with `gh run watch RUN --repo "$REPO" --exit-status`. Check each exact run with `gh run view RUN --repo "$REPO"`; do not substitute an older success or a similarly named required check.
4. Run the verifier after all three complete, immediately before enqueueing.

   ```bash
   test "$(gh api "repos/$REPO/pulls/$N" --jq '.head.sha')" = "$SHA"
   GH_TOKEN="$(gh auth token)" python3 -I scripts/ci_full.py verify --pr "$N"
   ```

Stop on any API or verification failure. Repeat after any head change, newer dispatch, or rerun. The verifier re-lists all selected dispatch indexes before its final PR-head check. Successful jobs carried over from an earlier attempt of the same exact-head manual run remain valid; a new attempt must finish successfully before evidence is accepted. HEVC changes additionally dispatch `hevc-conformance.yml` and verify with `--suite hevc-conformance`; repeat `--suite` to verify it together with the three default suites. Relevant audio manual full checks remain additional owning-area obligations.

For a final HEVC SIMD head, [HEVC CI tiers](hevc-ci-tiers.md) requires both scalar and automatic dispatches. Start scalar mode first and automatic mode second, retaining both run IDs:

```bash
gh workflow run hevc-conformance.yml --repo "$REPO" --ref "$BRANCH" -f scalar=true
gh workflow run hevc-conformance.yml --repo "$REPO" --ref "$BRANCH" -f scalar=false
```

Independently check each run's latest attempt at `$SHA` and `$BRANCH`, including every registered HEVC C1/C2 job and proof step. In the automatic run, also require both `kernel-differential` matrix jobs and their preparation and differential steps to succeed. Recheck both attempts and the PR head immediately before enqueueing. The verifier checks only the newest HEVC dispatch; it does not prove the two-mode requirement, and a scalar run supplies no C3 evidence.

## The problem

Branch protection matches a required status check by **name**, and the name
of a job that sets no `name:` is its job id. Two things followed from that
and from the path filters an earlier change put on the heavy workflows:

1. **A workflow a trigger filter skips reports nothing at all.** Not a
   skipped check, no check: GitHub leaves the pull request waiting for a
   required check that will never arrive. (A job skipped by its own `if:`
   is different: that reports as a success.) So before this change exactly
   one check could be required, `deny`, the only workflow without a filter.
2. **Job ids repeated across workflows cannot be required**, because the
   name is ambiguous. `fixtures` was a job in four workflows, `guard` in
   two, `build` in three and `fuzz` in two.

## What the workflows do now

- **Every job id is unique across all workflows.** `fixtures` became
  `isobmff-fixtures`, `mkv-fixtures`, `ts-fixtures` and `python-fixtures`;
  `guard` became `bench-guard`; every job of the three
  H.264 spike workflows carries its spike's prefix (`h264-n1-build`,
  `h264-n2-build`, `h264-n2-arm-build` and so on).
- **A workflow that is required filters in its jobs, not in its trigger.**
  Its first job decides from the event's changed files whether the rest
  has to run; every other job carries `needs:` on it and an `if:` on its
  output, next to whatever condition it had. In `ci.yml` that job is
  `ci-changes`, and it gives one output per group of jobs (`run`,
  `h264-conformance`, `oracle-installer`, `bench-guard`; "One changes job" below);
  `python.yml` and `npm.yml` keep their own `<workflow>-changes`.
- **Each required workflow ends in a report job** (`ci-report`,
  `python-report`, `npm-report`, `deny`), which carries `if: always()`,
  waits for the changes job and every other job, prints their results and
  fails when one failed or was cancelled. A job the filter skipped reports
  `skipped` and passes. That name is the required check: it appears on
  every pull request, including one that changes documentation only. Every
  job of a workflow with a required report job is waited for by one of
  them. `deny` is the required name and the report job's id, because a
  ruleset matches by name and that name was there before the job reported;
  the job that does the work is `deny-checks` ("A job timeout is not a
  cancellation" below).
- Workflows that are **not** required keep their trigger filters: the
  informational `mediainfo-oracle`, the spikes (`spike-build`, `h264-n1`,
  `h264-n2`, `h264-n2-arm-speed`, which build spike code and are kept
  with it out of the public tree), the nightly `pr-redirect`, `labels`,
  `pr-text`, `docs-site`, `wasm`, and `release`, whose pull-request run is the dry
  run of a change to the release build (`docs/design/release.md`).

`scripts/workflow_check.py` runs in `deny.yml` — the workflow nothing
filters — and fails when the required-check table and the workflows
disagree: a listed name no job reports, a report job missing from the
table, a required workflow that grew a trigger filter again or lost its
`pull_request:` or `merge_group:` trigger, or whose workflow-level
concurrency group would cancel or join a merge group's run ("The merge
queue" below), a report job without `if: always()`, a job of a
required workflow that no report job waits for, a job without its own
concurrency group in a workflow that cancels job by job ("Concurrency"
below), two jobs that would report the same check name, a filter
pattern the action would read differently from GitHub, a filter written
in a form the checker cannot read, a workflow that runs the oracle
FFmpeg's installer whose trigger filter a change of the pin
(`scripts/oracle-ffmpeg.env`, `scripts/install-oracle-ffmpeg.sh`) does not
pass, or a step (in a `.yml` or `.yaml` workflow,
in a local action, or in any local action or workflow a step calls with
`./...`) that uses an action by a tag or branch rather than a full
lowercase commit sha: a tag can be moved to other code, so every step names
the commit and keeps the version as a comment. The pin check parses each
file with Ruby's standard YAML library (Psych, on the runners) and walks
the node tree, not the objects a loader would build: every mapping key
written `uses` is checked wherever it is, its value read through an alias
if it is one, so YAML 1.1's boolean keys (`on`, `yes`), merge keys and
duplicate keys hide no step. A file that is not one readable YAML
document, an alias that names no anchor and a `uses` value that is not a
string fail.

It also holds the Rust version in one place. `rust-toolchain.toml` names
one release, not `stable`, so a new release with a new Clippy lint cannot
fail a pull request that did not touch the code. Each step that installs
Rust repeats that version, because cargo follows the file: a step that
installed another one would give its targets to a compiler the job does not
use. The check fails when the two differ, and `OTHER_TOOLCHAINS` in the
script lists the jobs that need another version, or that read theirs from
another file in an earlier step. A job that builds a commit chosen when it
is started sets `RUSTUP_TOOLCHAIN`, because cargo would follow that
commit's file.

The same `deny.yml` job runs actionlint (a pinned release, shellcheck and
pyflakes off) over the workflows, so an expression that names a context
GitHub does not offer where it stands, such as `runner` in a job's `env:`,
fails the pull request rather than the first run. That table of contexts is
GitHub's and actionlint keeps it; `workflow_check.py` reads workflows as
lines and would have to copy it. The step also runs a workflow with that
mistake, which has to fail.
A workflow that carries the line `# workflow-check: not required` is
outside the table: its report job need not be listed, and the table may
not list it.

## What a report job must not hide

GitHub judges a required check by the **last** check run of that name on
the commit. So a later event that reports green over an earlier failure of
the same commit opens the gate, and the gate is only as good as the rule
that decides when a job may be skipped.

A job the filter skipped is benign: the event changed nothing that job
reads, so it has nothing to say. A job skipped for a reason that has
nothing to do with the change is not. That is why `python.yml` and
`npm.yml` no longer skip their work on a `labeled` event whose label is
not `wheels` or `binaries`: with that condition, adding any unrelated
label to a pull request whose wheel build had just failed started a run in
which every job was skipped and `python-report` went green on the same
commit, and nothing ever fired again to correct it. A label event now does
the same work as a push; the two labels still select the extra wheels and
binaries, read from the pull request's label set rather than from the
event, so they work on every event. Labels are rare, and the path filter
still decides whether anything runs at all.

Two kinds of skip remain, and neither may reach a required check.

**The draft condition** is safe by construction: a draft cannot be merged,
and `ready_for_review` is in every trigger's list, so marking it ready
runs the jobs again. The trap in it: GitHub reports a job skipped by its `if:` as a
successful required check, so if a push lands while the pull request is still a
draft and it is marked ready without another push, those checks can show green
without having run. Toggle the pull request back to draft and ready again, or push
once more, and confirm the runs exist before merging.

**The label-gated jobs** are not safe, and are therefore **not covered by
a report job**. `binaries` and `smoke-platforms` in `npm.yml`, and
`linux-arm64` and `macos-arm64` in `python.yml`, run only when the pull
request carries `binaries` or `wheels`. That condition belongs to the
pull request, not to the commit: remove the label after one of them has
failed, and the next event of the same commit — another label, a reopen,
a draft toggle — skips it, and a report that covered it would go green
over the failure, with no event left to correct it. So `npm-report` waits
for `package` and `smoke` only, and `python-report` for
`python-fixtures` and `linux-x86_64` only. The platform builds still
report under their own names, which is what the merge button and a
release read; they are opt-in builds, not a gate on every pull request.
`workflow_check.py` enforces both halves: every job that is not
label-gated must be covered by a report job of its workflow, and no report
job may cover one that is.

## A job timeout is not a cancellation

A concurrency group cancels a superseded run and starts a newer one, so the
cancelled check is replaced by a run for the same head. A job that reaches
its own `timeout-minutes` is a different thing: GitHub cancels that job and
reports its check as `cancelled`, the run ends, and no group has a newer run
to start. Nothing about the check then says whether the work failed or the
runner was slow.

`deny`'s job took 6.7 to 9.8 minutes over the 53 jobs that finished
successfully in two days, and its ceiling was 10, so the ceiling sat inside
the job's own runtime: one run crossed it and left `deny` cancelled on its
commit with no replacement. Its ceiling is now 30, well above that runtime,
and the required `deny` name is reported by a job of its own, which always
runs and fails unless `deny-checks` succeeded. A timeout is a red required check
that names the job which stopped, not a cancelled one with nothing after it.

The pull request is not the only loser: a merge group has no newer run to
fall back on either, and a `deny` job that ran out its ceiling ejected the
queued pull request from the queue. The queue waits on the same check, so
the same report job reports it.

That report passes on `success` and nothing else. Nothing in `deny.yml` is
filtered, so no job of it has anything to skip, and a required check that a
skipped job passes says nothing about the commit. The report jobs of
`ci.yml`, `python.yml` and `npm.yml` still pass a job their path filter
skipped, because there the skip is the filter's own decision.

A report job waits on the jobs that do the work, carries `if: always()` so
it runs after they stop, and reports their results rather than doing work
itself. That it does no work is review judgment: whether arbitrary steps
and shell commands work cannot be read from the workflow file, and no check
claims to. What is checked is the report's own behaviour, by running it
(`scripts/tests/test_deny_report.py`).

Every report job runs for seconds under a ceiling of 5 minutes, so a job it
waits for is not cancelled by a timeout without the report saying so.

## The filter

`.github/actions/changed-paths` is the shared decision. It takes one
`paths` or `paths-ignore` list, in GitHub's own filter-pattern syntax and
with GitHub's own semantics (`paths`: run when any changed file matches;
`paths-ignore`: run unless every changed file matches), so moving a list
from the trigger into the action does not change which events run.

The changed files come from git, which is why each changes job checks out
with `fetch-depth: 2`:

- a pull request: the merge commit against its first parent, the base —
  the diff `ci-changes` also uses to choose the fuzz targets;
- a push: the event's `before` commit against the event's commit;
- a merge group: the group's base (`github.event.merge_group.base_sha`)
  against the group's commit, the base fetched first ("The merge queue");
- a manual or scheduled run, an unreachable commit, or a failing diff:
  everything runs, the safe direction.

Patterns are translated to regular expressions: `*` stops at a slash and
`**` does not, and that is all. GitHub's filter patterns are not ordinary
globs — in them `?` and `+` quantify the **preceding** character (`*.jsx?`
matches `.js` and `.jsx`), `\` escapes and `[]` is a character class — so
every one of those is **refused** rather than guessed at, and no pattern
can be read one way by GitHub and another by the action. None is in use. The unit tests are in
`.github/actions/changed-paths/tests/`.

Filter lists were **merged**: `bench-guard` carried a
longer list on `push` than on `pull_request`. One list per workflow is the
shape the action supports, so each took the union of the two. The effect is
that a pull request changing the fixture generator, the pinned FFmpeg
installer or the web-upload policy now measures as well — rare, and the
safe direction.

## JavaScript package changes

Changes confined to `packages/wasm/**` or `packages/wasm-h264/**` do not select the Rust suite or
the native npm and Python packaging jobs. The npm and Python filters name
`packages/cli/**`, whose build tools they consume, rather than every
JavaScript package. Rust crate changes still select Rust CI, including
`crates/coreav-wasm/**`; `Cargo.lock`, the CLI and Python crates, policy
examples and the shared filter still select their existing checks.

These are job-level filters. Required report jobs still run, merge groups
use their complete base-to-group diff, and unknown or unreadable diffs,
manual runs and scheduled runs still select validation. A rename that
touches the CLI package in either direction also selects its checks.
`.github/actions/changed-paths/tests/test_package_filters.py` exercises the
actual workflow lists with these inputs. This separation adds no jobs.

The non-required `wasm.yml` workflow has its own trigger filter for the
JSPI package, WASM crate and shared build inputs. Its contract tests need
no WASM build; its module tests run on generated fixtures for ready pull
requests, main pushes and manual runs. Required reports are unchanged.

## Native SVT-AV1 builds

`svt-av1-native.yml` runs the pinned static build recipe and its link-and-version probe on four native hosts:

| Target | Hosted runner |
|---|---|
| `x86_64-unknown-linux-musl` | `ubuntu-24.04` |
| `aarch64-unknown-linux-musl` | `ubuntu-24.04-arm` |
| `x86_64-apple-darwin` | `macos-15-intel` |
| `aarch64-apple-darwin` | `macos-15` |

Each matrix leg installs its build tools, runs the recipe tests, builds into an absent prefix with two jobs, and executes the installed version probe. The recipe owns source pins, architecture and dependency checks, and notice installation. No installed prefix is cached. Logs and the successful installation's manifest are retained for seven days, including logs from a failed build.

After a successful build, each leg runs the native licence-gate fixtures and `scripts/svt_av1_licenses.py`. The gate binds the installation's target, version and archive identity to the recipe, checks retained-file integrity, and compares all five notice texts against independent committed fingerprints. Changing a text and its manifest hash together still fails. The scoped exception applies only to the native SVT dependency; Cargo's global allowlist is unchanged. Licence-test and gate logs use the same seven-day retention.

Each leg also installs the compiler in `scripts/rust-dist.env` and runs `scripts/svt_av1_rust_link.py` after the notice gate. Its generated safe Rust program links the native archive with release-style Rust fat LTO, roots the nine public encoder/version entry points, requires executable text for every root, checks native architecture and system-only dependencies, and executes its Rust entry point. Linux uses the archive's GCC/musl driver as the final linker with external musl start files, not LLVM's linker for GCC LTO objects. Disabling Rust's self-contained link also removes its bundled unwinder from the search path. The probe queries the pinned compiler's target directory and stages only its `libunwind.a` in a private search directory, retaining its hash; it does not expose the bundled libc or use a host unwinder. macOS uses the archive's Clang driver and deployment target. The compiler release and commit must match the Rust pin, and the final C driver version must match the native manifest. Link commands use finite timeouts and the recipe's process-group cleanup. The proof manifest binds the source, binary, archive, compiler and API roots; only manifests and logs are uploaded, not the executable.

This is a rooted standalone link smoke, not a production FFI wrapper or a Cargo feature build. The Rust source calls no encoder API. It does not change the release packages' linker selection, prove a final CLI link or replace the runtime and distribution bars.

The workflow runs on recipe, licence gate, fingerprint, fixture, Rust link probe or compiler pin, workflow or workflow-test changes, and by manual dispatch. It is not a required check, so the required-check table is unchanged and no merge-group report is added. Its four matrix checks must all succeed before the native recipe is considered verified on every target. This checks builds, linkage and retained notices only, not media encoding, distribution clearance or acceptance measurements.

## The platform jobs

`check-macos` (Apple Silicon) and `check-windows` (x86-64, MSVC) run the tests and `clippy` configurations of `check` that build there. They are the slowest jobs of `ci.yml` and contend for the smallest runner pools, so a pull request runs them only when it changes code that differs between the platforms. `ci-changes` decides it with a second `paths` list beside its `paths-ignore` list, and a push to main or a manual run always runs them.

- **What is on the list.** The sandbox and the processes it starts (`coreav-worker`, `coreav-transcode`, `coreav-cli`, whose launcher entry, external programs and file outputs have Unix and non-Unix halves), the dav1d and libvpx backends (the macOS job links them against Homebrew's libraries), positioned file reads (`coreav-isobmff/src/source.rs`), the crates with code for one target architecture (`coreav-h264`, whose default `fast` feature has x86-64 paths and whose decode example has a Unix half, `coreav-kernels-h264`, with x86-64 and AArch64 kernels, `coreav-kernels-audio`, with x86-64 kernels, and `coreav-musl-copy`, with an x86-64 routine), every `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `clippy.toml`, `ci.yml` and the filter action. A file outside it that grows a `cfg(unix)`, `cfg(windows)`, `target_os` or `target_arch` condition belongs on it.
- **Covered by `ci-report`.** A job the filter skipped has nothing to say, so the report may cover it (section "What a report job must not hide"). The condition reads only the changed files, which belong to the commit.
- **No label to force them.** A label such as `ci:all-platforms` would make the condition read the pull request's labels, which is the case that section rules out and `workflow_check.py` refuses for a covered job. To run them on a pull request outside the list, start `ci.yml` by hand on its branch: a manual run is never filtered.
- **Every step of `check-windows` runs**, even after one fails (`if: ${{ !cancelled() }}`), so one run lists every failure there; the job still fails.
- **Tests that need the pinned FFmpeg** are left out where no pin is registered, by `scripts/oracle_free.py` from `test-support/oracle-dependent.json`. On Windows the script starts each test program itself, as Cargo's runner, because the whole list does not fit in a command line there.

## One changes job

`ci.yml` holds the jobs of what used to be six workflows: itself,
`fixtures.yml`, `mkv-fixtures.yml`, `ts-fixtures.yml`,
`h264-conformance.yml` and `bench-guard.yml`. Each had its own changes
job, so every pull request push queued six one-minute jobs that each
checked out the repository and diffed the same two commits. Now
`ci-changes` runs the changed-paths action once per filter list, in one
job, and the moved jobs read its outputs: `run` for the three fixture
oracles, whose list was the same as `ci.yml`'s, and `h264-conformance`
and `bench-guard` for the two that had their own. `oracle-installer` is a
list of one path, `scripts/install-oracle-ffmpeg.sh`, which only
`modes-identity` reads beside `h264-conformance`: the group's other jobs do
not run the installer. On a reused main push, `oracle-installer` and
`h264-conformance` are both false: the merge group already ran their proof.
The fuzz job's list of
targets is its `fuzz-plan` output, which a job of its own,
`fuzz-changes`, used to compute. The job ids did not
change, so neither did a required check name: the ruleset matches a check
by its job's name, not by its workflow.

- **One report job for the whole workflow.** `ci-report` waits for every
  job of `ci.yml`; five reports, one per group of jobs, cost five more
  jobs on every push and five more required names. The price is that a
  failing H.264 conformance run shows as a red `ci-report`, not under its
  own name; the job's own check, and the table in `ci-report`'s summary,
  still name it.
- **A list names `ci.yml` where it named its old workflow file,** so a
  change to `ci.yml` runs the H.264 conformance suite and the guard. That
  is the safe direction: a change to those jobs runs them.
- **A manual run of `ci.yml` runs everything,** the H.264 conformance suite
  included, which had no manual trigger before; `update` keeps the
  guard's counts as an artifact, as `bench-guard.yml`'s input did.
- **Not moved:** `deny.yml`'s checks are one job and its report is another,
  so moving it saves nothing, and folding its steps into `ci-changes` would
  drop the required `deny` name and hold every heavy job back by its run
  time. `python.yml` and
  `npm.yml` also run on `labeled`, so in `ci.yml` a label would rerun, and
  cancel, every job of the pull request. `pr-text.yml` runs on `edited`, for
  the same reason. The workflows that are not required keep their trigger
  filters, so they queue nothing on a pull request that does not touch
  them; moved here, they would add a skipped check to every one.
- **Rejected: calling the old workflows from `ci.yml`** as reusable
  workflows. A called workflow's job reports as `<caller job> / <job>`,
  which renames every required check it holds.

## The FFmpeg pin

Current comparisons use FFmpeg 9.0.2, the build in `scripts/oracle-ffmpeg.env`. The installer verifies its archive hash, and `scripts/oracle_pin.py --verify-bin DIR` rejects another FFmpeg or ffprobe version, including on a binary-cache hit.

Every oracle audio decode reads the input options in `scripts/oracle-audio-args.txt`, through `oracle_audio.INPUT_ARGS` in Python, directly in shell, and through `include_str!` in Rust tests. The options go before the input, after any general decoder-thread option. They select one audio decoding thread without changing video decoding or output encoding threads. FFmpeg 9.0.2's frame-threaded FLAC and ALAC decoders apply a start skip longer than the first frame several frames late. In the reproduced FLAC clip starting at 0.6 s, the first 4,096 samples are 128 samples early and 128 samples are dropped after them. One decoding thread gives the source's samples; FFmpeg 7.0.2 gives them on any thread count. This is an oracle execution constraint, not an acceptance-rule or threshold change. The clip, split and join checks share the clip audio reader. Audio extraction hashes decoded PCM frames, not copied packets, and its frame reader uses the shared input options too. The HLS, audio-decode and AAC comparisons, the audio-capable Matroska hash helper, and the mixed audio/video shell frame oracle use the same options. Remux and sanitize explicitly select `-c copy` for packet hashes; transcode compares copied audio packets and decodes only video. The compat and corpus runners reuse these checkers. `scripts/oracle_pin.py --check` checks audio command ownership and names the shared arguments when a new path bypasses them. It recognizes explicit copy codecs rather than allowing packet-copy exemptions. Its tests exercise the commands and reject missing input options, and the real FLAC/ALAC edit-list regression checks extraction as well as the clip reader.

The sole historical-extraction exception is `training-identity`: `docs/measurements/h264-training/es.json` records bytes extracted by FFmpeg 7.0.2. Extracting one recorded SD stream twice with that version reproduced its hash and 10,750,164 bytes; 9.0.2 consistently produced 10,750,126 bytes. In that reproduction, the per-type NAL payload sequences were identical, but 9.0.2 placed SPS/PPS before SEI and changed Annex-B framing. The historical extractor therefore retains its own archive SHA-256 and version check in `docs/measurements/h264-training/tools/install-extractor.sh`. It installs only FFmpeg under `RUNNER_TEMP/coreav-training-extractor`, never on PATH or in an oracle directory, and only the historical extraction helper reads it. The publisher's `releases` area is tried three times, since it can answer 200 with a short page that is not the archive; `old-releases` follows, and the corpus bucket's copy last, for a host with R2 credentials and bucket (the training job passes the corpus credentials and `COREAV_CORPUS_R2_BUCKET` to this step, a step of its own; the package install after it does not see them). Every source is checked against the same SHA-256. The recorded hashes and exact-byte check remain unchanged; no comparison uses this extractor as its oracle. The pin check rejects references to this installer or directory outside the training job and its measurement directory.

## The fixture jobs

`isobmff-fixtures` ran every check of the ISO base media fixtures in one job: a median of 34.9 minutes over the successful jobs of the last 60 completed pull request runs, against 15.2 for `fuzz`, 11.6 for `bench-guard` and under 9 for every other job, so it alone set how long a pull request waited. Its checks now run in separate jobs, with the same commands, bars and thresholds:

- `isobmff-fixtures`: oracle self-checks, stream and packet comparison and known-divergence checks, probe commands, schemas, hostile inputs, policy checking, audio and text extraction, and the text known-divergence audit. Its artifact is `oracle-output`.
- `isobmff-command-compat`: command coverage, frame listing, and informational R1, with unchanged comparators, baselines, build variants, and verdict handling. It is covered by `ci-report` and retains `isobmff-command-results`.
- `ci-changes` publishes `isobmff-fixture-set` before the fan-out. The local `ci-fixtures` action generates once on every non-reused run, even on a cache hit. Reused main maintenance retains cache restoration. Consumers download the same run-bound artifact and never independently regenerate it. Generation is not byte for byte reproducible, so the artifact binds the bytes rather than separate cache lookups. The gate has a 15-minute limit. `ci-full.yml` has its own fresh producer, `full-fixtures`, which also publishes the composed-audio set.
- `isobmff-writers`: clip, remux, video replacement, split, sanitize, HLS, join and the 0.1.0 `ffmpeg` commands. Their reports are the `writer-output` artifact.
- `isobmff-decode`: the build with the FFmpeg fallback, dav1d and libvpx, then decoding, thumbnails and the identity audio options against the pinned FFmpeg, and the hostile suite through `coreav thumbnail`.
- `isobmff-transcode`: the same setup and build, then `coreav transcode`, the Annex B reader, the MP3 and AAC worker protocols and the audio source diagnostic against the pinned FFmpeg, and the hostile suite through `coreav transcode`. It runs beside `isobmff-decode` so that neither sets the pull request's wait alone; `ci-report` waits for both.
- In `ci-full.yml`, `transcode-compat-shard`, three legs, and `transcode-compat`: the explicitly selected `composed-opus-aac-v2` registration, with unchanged shard and merger predicates. The legacy B9 reader and frozen records keep their original exact semantics.

The CLI transcode test helpers bound each `coreav transcode` call to 90 seconds, each stand-in script writer to 30 seconds, and the hostile-encoder test's single-picture FFmpeg generation to 60 seconds. Input writes and both output reads run concurrently. On a stall, Linux records process and thread states, wait channels, file descriptors and owners of the tracked pipe inodes, including reparented owners, before cleanup. Family threads also report syscall numbers and timer slack. On Linux x86-64, timed futex waits in the root executable and its workers include a 16-byte timespec sample and the matching clock when the syscall agrees before and after the read, so an expired wait can be distinguished from a future deadline. Arguments, environment values, general memory dumps and core dumps are not collected. One owned collector has a two-second caller budget and is never joined; the existing process/file/thread caps and 32 KiB text cap remain. `COREAV_TEST_DIAGNOSTICS` selects the test-only artifact directory; timeout paths write a snapshot on a best-effort basis, and a write failure does not replace the timeout. The transcode fixture step uploads that directory on failure. Other platforms keep the child and pending-I/O report without the Linux snapshot. These are diagnostic limits, not a fix for the original unexplained stall, and no production deadline or CI job timeout changes.

The helper kills a Unix process group only while its leader is unreaped, so it cannot signal a reused group identifier. Linux observes exit with `WNOWAIT`; after killing the remaining group it gives the pipes at most five seconds to close. Other platforms reap only after I/O completes, or kill the unreaped child at the deadline. Reaping after a deadline has a five-second bound and I/O threads are never joined. Children in another process group or session are not killed by this helper, and an escaped pipe owner may keep an I/O thread alive until it exits or runner cleanup ends it; the caller still fails without waiting for that thread. Oracle-free regressions cover exit status, both streams, simultaneous input/output, blocked input, a running child, and, on Linux, same-group and escaped pipe holders.

The generated-fixture and oracle-binary cache keys include `scripts/oracle-ffmpeg.env`, so changing the oracle invalidates both. Each current compatibility shard runs the pinned FFmpeg and ffprobe. After merging their evidence, `transcode-compat` checks the registration digest, recorded version and each shard's FFmpeg and ffprobe hashes against the installed pin; it does not rerun the encodes. The command-coverage jobs use `tools/compat-corpus/ffmpeg9.json`, including its ratio-based bit-rate rules, unchanged by the split.

The existing fixture-preparation action separately caches and publishes `composed-audio-fixture-set`: trusted nonperiodic mono/stereo Opus inputs, distinct mapped streams, FLAC controls and the pinned black-box `opus_compare` with its license. Only the current compatibility shards download this additional set. They compile the opt-in `input-capture` feature; ordinary distribution and instruction-guard builds do not. Acquisition, resume, call export, merge and summary validate the new version and registration digest. No historical evidence is relabeled.

**B9 in three shards, judged once.** B9 was 13.2 minutes of the old job (median): 12 command lines on 83 fixtures, 998 results and 3,078 seconds of encoding over four parallel jobs, 45% of it line x07, which scales to 1920 columns. `scripts/transcode_check.py --shard K/3` runs every third fixture and judges no bar: it keeps its results, calls and manifest as evidence. It fails when a result is missing, and, as a whole run does, when its preflight or setup fails; a failed bar never fails it. `b9` puts the three together with `--merge`, which refuses a missing or repeated shard, and judges every bar over all of them as the single run did. Its `b9-evidence` artifact holds what `oracle-output` held as `coreav-b9/evidence`. Split three ways, the evidence of a single run's artifact merges to the same summary, run record, calls and manifest, and to the same exit status; its shards carry 998, 1,045 and 1,035 seconds of encoding.

## The fuzz runs

Fuzzing runs in two places, and neither a push to main nor a merge group is one of them ("The merge queue").

- **A pull request** fuzzes the targets it can affect. `ci-changes` lists every target of each fuzz project whose own directory, or a workspace crate it depends on, the change touches (`scripts/fuzz_plan.py --changed`); `fuzz` runs only when that list is not empty, so a pull request that reaches no fuzz project starts no fuzz job and `ci-report` still covers it. The targets share 480 seconds, 5 to 30 each: a change to one container parser (7 to 24 targets) gets 20 to 30 seconds per target, and a change that reaches every project (the lock file, `ci.yml`, `scripts/fuzz_plan.py`) gets a pass of 6 seconds over each of the 70 targets instead of the 20 each that took about 38 minutes.
- **The pull request's fuzz job runs in two shards** of whole projects, side by side: `scripts/fuzz_run.sh shard` gives each project, in the plan's order, to the shard with fewer targets so far, so each project builds in one shard only, and every target runs for the seconds the whole plan gives it, as in one job. In one job, a change that reaches every project took a median of 15.2 minutes (build 5.7, run 6.3), past the 15 the rest of the pull request's checks take.
- **`fuzz-nightly.yml`**, once a day and by hand, runs every target (`scripts/fuzz_plan.py --all`) for 15 minutes, in shards of six that run side by side, six at a time. It is not a required check: it never runs on a pull request.

Main stopped fuzzing on push because the run had outgrown its job. Every target for 60 seconds was 66 minutes of fuzzing in a job with a 50-minute timeout, so every push to main ended cancelled, `ci-report` red, after about 40 targets, and the last 26 were never fuzzed on main. A timed-out job also skips its cache step, so no fuzz build was ever cached. The daily run gives every target 15 minutes a day; a day of pushes gave about 40 of them 60 seconds per push.

**One build, cached.** `scripts/fuzz_run.sh` builds every project into one target directory, `target/fuzz`, with a pinned nightly toolchain (the pin is in the script). The daily run's first job builds every project, removes what is rebuilt from the checkout anyway (CoreAV's own crates and the fuzz binaries) and caches the rest; its shards, and every pull request's fuzz job, restore that cache, keyed by the script and the lock files. The pin keeps the cache valid from one day to the next; an unpinned nightly would change the compiler, and the cache with it, every day. `rust-cache` is not used here: it cleans a target directory once per workspace and keeps only that workspace's dependencies, and the 21 fuzz projects share one directory.

**Nothing a fuzzer prints reaches the log.** Each target's output goes to a file. A target that ends in a finding leaves that output and its libFuzzer artifacts aside, and the log names the target only (libFuzzer prints a failing input as bytes and as base64, and `cargo fuzz` prints its `Debug` form). The daily run uploads them to the private bucket and logs the object key; a pull request's run keeps nothing, and the author finds the input again locally with the same command (docs/design/fuzz-campaign.md, "Findings").

## Miri and ThreadSanitizer

`unsafe-memory.yml` checks two pieces of unsafe code once a day and by hand, with the nightly toolchain that `scripts/fuzz_run.sh` pins. It is not a required check and never runs on a pull request.

| Job | What it runs |
|---|---|
| `rows-miri` | Miri on the tests of the rows that threads read while another writes later ones (`crates/coreav-kernels-av1/src/rows.rs`), under 64 thread schedules, and on those of the references that hand the rows out |
| `rows-thread-sanitizer` | ThreadSanitizer on the same tests and on the AV1 decoder's thread tests |
| `copy-miri` | Miri on the tests of `crates/coreav-musl-copy`, without its string instructions, which Miri cannot run |

The native tests of the shared rows also pass with a relaxed load or store in place of the right one. Miri reports either. Miri does not run the decoder's thread tests, which take it hours.

A failure on main reports as the full suites do: `ci-full-failure.yml` opens or updates the issue of the area, AV1 decoding or the memory copies. The workflow runs on no push, so no earlier run can stand for a daily one.

## Concurrency

`ci.yml`, `python.yml` and `npm.yml` cancel superseded PR work job by job, never as a whole workflow. Every main job has an independent run-id group. A docs push cannot discard unfinished main source maintenance. GitHub orders concurrency-group arrivals, not commits; selecting the same job does not prove that the replacing run is newer.

Every non-report job, including the changes job, has this form, with its own job id (and `-${{ strategy.job-index }}` after the id for a matrix job):

```yaml
concurrency:
  group: ${{ github.workflow }}-<job id>-${{ github.event_name == 'pull_request' && github.ref || github.run_id }}
  cancel-in-progress: ${{ github.event_name == 'pull_request' }}
```

PR changes jobs cancel superseded PR gates before they can dispatch old jobs. An old PR run's job cancelling a new one is unlikely, not impossible: an old `ci-changes` can end just before the new run is created, then its jobs can join their groups after the new run's jobs. This race fails closed: a cancelled job leaves `ci-report` red. Reports have no concurrency group and carry `if: always()`. They wait for their own run's jobs and fail on failure or cancellation; they never turn cancellation into a skipped green check.

Setting only `cancel-in-progress: false` on a shared main group is insufficient: GitHub still replaces its pending job when another arrives. Unique run-id groups protect both queued and running work. Protecting only main maintenance is also insufficient: a delayed old gate could still cancel the newest full fallback suite. Successful same-tree queue evidence removes duplicate suites instead. If evidence is unavailable for two overlapping main pushes, both fallback suites run; there is no extra API orchestration to cancel one.

`deny.yml` is the exception: every run does the full unfiltered check or proves that the same full check passed for the exact tree in the queue. Its replacement always covers the same obligation, so it may cancel whole PR/main runs:

```yaml
concurrency:
  group: ${{ github.workflow }}-${{ (github.event_name == 'pull_request' || (github.event_name == 'push' && github.ref == 'refs/heads/main')) && github.ref || github.run_id }}
  cancel-in-progress: ${{ github.event_name == 'pull_request' || (github.event_name == 'push' && github.ref == 'refs/heads/main') }}
```

Merge groups, schedules, tags and manual runs always get independent run-id groups and cannot cancel one another. `workflow_check.py` requires one exact form for every filtered-workflow job, refuses workflow-level concurrency there, and reads top-level concurrency through Psych's YAML nodes so quoted/spaced keys cannot hide it. Its explicit workflow list also catches removing every job group. The job-plan regression checks all 90 orderings of three push arrivals and their gate completions, requiring each gate to follow its own arrival. It uses source/docs/source changes, every reuse/fallback combination, every selected matrix leg and both running and pending child states. One of four runner slots is reserved for gates. Across the three filtered workflows, all 4,320 scheduling cases retain every main job instance. This is a local scheduling model, not a live Actions execution.

## The merge queue

The `main` ruleset can require a merge queue. The queue applies each pull request, squashed, to `main` and to the pull requests queued ahead of it, on a temporary branch (`gh-readonly-queue/main/...`), and merges it only when the required checks pass on that commit. Two pull requests that are each green but break `main` together then fail in the queue rather than on `main`. GitHub starts the workflows for such a commit, a merge group, with the `merge_group` event (type `checks_requested`), which is neither `pull_request` nor `push`.

- **Every workflow with a required check runs on `merge_group`**: `deny.yml`, `ci.yml`, `python.yml` and `npm.yml`. A required check that never reports holds the queue until its timeout and then ejects the pull request. `workflow_check.py` fails on a workflow in the table without the trigger, whose `types:` do not include `checks_requested` as a whole item, or whose `merge_group:` trigger carries a `branches` or `branches-ignore` filter. Ruby's standard YAML library (Psych), already used for action pins, parses the trigger mapping: quoted, escaped and spaced keys and flow mappings mean the same thing as their plain block forms. `types:` may be a scalar or a flow or block sequence. Duplicate keys, merge keys, aliases, complex keys and explicit tags in the trigger mapping are refused rather than ignored; the error names the form to expand or remove. No YAML loader constructs objects, so YAML 1.1's boolean reading of `on` cannot hide the trigger. A branch filter is refused even when it names `main`: a required check has to report for every group, and the checker would otherwise have to read branch patterns as GitHub does.
- **The changes jobs diff the group's base against the group's commit** (`github.event.merge_group.base_sha` to the checked-out `head_sha`), so a group runs the jobs a pull request with the same changes would, the platform jobs included when it touches their list. The base is the tip of `main` or the commit of the group queued ahead; either can be more than the one parent `fetch-depth: 2` brings, so the changed-paths action fetches it (`--depth=1`) before the diff. When it cannot be fetched, everything runs.
- **`bench-guard` counts the group's base**, fetched the same way, as a pull request's run counts the first parent of its merge commit, and compares the group's counts with it. Like a pull request, a group also fails when it takes a case beyond the stored baseline's tolerance and its base is not beyond it. A proven reuse requires that exact tested base as well as the tree, so it retains the same comparison rather than substituting the baseline.
- **No fuzzing in the queue.** `fuzz-plan` stays empty for a merge group, so `fuzz` is skipped and `ci-report` covers it. The pull request already fuzzed every target its change reaches, on its own merge commit, and `fuzz-nightly.yml` runs every target on `main` each day. A fuzz run is a search, not a property of the commit: a finding in the queue would most likely be an old bug found by chance, and it would eject whichever pull request happened to be queued. The fuzz job, among the longest of a pull request's run, would also lengthen every entry.
- **No pull request text or DCO check in the queue.** A merge group has no pull request. `pr-text.yml` is not required and does not run on it. The DCO step of `deny-checks` runs on `pull_request` only: the queue adds no contributor's commit, only the squash of a pull request whose commits that step passed, as the merge button would. Without proven reuse, every other step of `deny-checks` runs, and `deny` reports the result.
- **The label-gated builds are skipped**: a merge group carries no labels, and no report job covers those jobs ("What a report job must not hide").
- **The draft condition** lets every job run on a merge group: only a ready pull request can be queued.
- **Concurrency.** Merge groups have run-id groups of their own and cannot cancel one another. Main jobs in the filtered workflows are independent too; an unfiltered deny replacement may cancel its whole predecessor ("Concurrency"). `workflow_check.py` refuses a required workflow with neither a workflow-level group nor job groups: its superseded PR runs would never be cancelled. When the queue drops a group, GitHub deletes its branch and starts a new group; the old run is not cancelled and ends on its own.

### Merge groups after a pull request

Merge-group reuse keeps `bench-guard` by accepting only the PR run's comparison of the identical tested tree against the identical base; main pushes still compare against the committed baseline.

The existing `merge-group-result` action also records the actual checkout of each ready, same-repository PR. A small artifact's name binds its tested tree, first-parent base and run attempt. The helper requires the checked-out merge SHA and both parents to match the event. Dependabot-authored or triggered runs do not publish reusable receipts because their secret availability differs. Receipt upload failure leaves ordinary checks running but makes later reuse unavailable.

A merge group may reuse only the newest successful PR run of the same workflow at the queued PR's current head, created within 24 hours and before the group. The helper validates the group's own tree and base, repository identities, workflow, current open non-draft PR, and one unexpired attempt-specific receipt. Both the tested tree and tested base must match. It rechecks the newest run and PR head after receipt lookup; newer failures, pending runs or reruns block older evidence. The PR API's head-commit tree is not the tested merge tree and is never a substitute. Missing, ambiguous, incomplete, changed or unavailable metadata runs the normal suite. No artifact content or log is downloaded.

On a hit, the required workflows keep their changes and report jobs; `deny-checks` also retains expression validation and freshly checks advisories for the root and every discovered fuzz manifest. The advisory database is fetched at execution, never restored from a cache or checked offline. An always-run witness requires the fresh step's successful outcome, so a missing or skipped scan fails the job and its strict report. Tree-only licence checks can be reused, but a previous advisory result cannot replace this current scan. The queue does not regenerate fixtures, start main-cache maintenance, or repeat already-proved build, media and head-versus-base instruction checks. Required context names and independent run groups remain unchanged. Full suites never consume this evidence. Non-required workflows do not run on `merge_group`; `workflow_check.py` rejects the trigger even in quoted or shorthand forms. The encoder workflow retains its PR, main and manual checks.

## Main pushes after the queue

A squash commit does not have the merge group's commit SHA, but can have the same Git tree. `.github/actions/merge-group-result` is the single lookup used by each required workflow. On a push to `main` only, it searches up to 20 recent merge-group runs of that same workflow created in the last 24 hours. The newest matching tree must have completed successfully; a newer matching failure or unfinished run blocks reuse of an older success. It accepts a run only if it completed successfully, came from this repository's `gh-readonly-queue/main/` branch, names the expected workflow file, and its head commit's tree equals the checked-out tree. It logs and links the reused run in the job summary. Commit messages, parents and squash SHAs need not match; every tracked input, including the workflows and the lookup itself, must match. The run API retains `head_commit.tree_id` alongside the head commit id, so the comparison needs one metadata request per workflow and does not depend on fetching a deleted queue branch.

Missing evidence, a mismatching tree, an API error, unavailable commit metadata, or the search limit means the normal suite runs. PRs, tags, schedules and manual runs never reuse results; merge groups have the stricter PR-receipt path above. The token gets `actions: read` as well as `contents: read`, and only the lookup step sees it.

On a proven tree, `python-report` and `npm-report` retain their changes and report jobs, but skip the repeated wheel/package tests. `deny-checks` logs its evidence instead of repeating the licence, advisory and repository checks. Their required names still report conclusions. `ci-report` retains:

- `ci-changes` and the report itself, so the evidence and all maintenance outcomes remain visible.
- `bench-guard` against the committed baseline. Arm64 conformance belongs to the independent full tier, not reused-main maintenance.
- Fixture preparation inside `ci-changes`, which updates main's generated-fixture cache, and a build-only `main-cache` job using `isobmff-fixtures`' shared Rust-cache key. The latter warms the oracle/CLI dependencies and fallback builds without rerunning tests. When evidence is missing, the ordinary fixture jobs run and warm those caches instead.

The other job-specific caches are refreshed by full fallback/manual runs rather than by every merge. A reused main push records no second copy of the queue's oracle results; its summary names the run holding them. Main-only maintenance and fallback checks continue in their original run, even when later pushes arrive or older gates finish late.

### Load measurements

A six-merge convenience sample of completed, successful main-push cohorts across the four required workflows started 7–34 jobs per merge, excluding skipped jobs: three ordinary Rust changes each started 28, an AAC/transcode change started 34, and two documentation changes started 7. Evaluating the actual workflow conditions with successful same-tree evidence gives 10 jobs for the ordinary Rust case and 11 for the full case after fixture preparation moved into `ci-changes`; the documentation case is 8 lightweight jobs. These after counts are tested job plans, not production observations. The sanitized cohorts and a recomputation command are retained in [the load sample](../measurements/ci-main-load/README.md).

For one merge-group cohort, first actual job starts were 9m45s–15m03s after workflow creation, with `ci` at 15m03s. In a later cohort Python started at 12m50s, while the other three workflows were still queued after at least 15m07s at observation. Queued jobs' placeholder `started_at` values are not starts. A post-change production wait has not yet been observed; cancellation of old runs also changes the queue, so these snapshots cannot establish a causal wait-time improvement.

## Caches

The repository has 10 GB of Actions cache; beyond it GitHub evicts the
least recently used entries. `Swatinem/rust-cache` saves on main only
(`save-if`), so a pull request restores what main last built. Its default
key is one entry per job id, toolchain and `Cargo.lock`.

- **`ci-cache.yml` runs `ci.yml` on main once a day**, by hand
  (`workflow_dispatch`), which no filter or reuse skips. A push to main
  that the merge queue already tested runs only the gates, `bench-guard`
  and `main-cache`, so without it `check`, `msrv`, `check-macos`,
  `check-windows`, `isobmff-command-compat` and `svt-av1` never saved from
  main, and every pull request started them cold. The run takes the
  account's runners for one `ci.yml` run a day, at a quiet hour.
- **The encoder programs and the SVT-AV1 build are saved from main only**
  (`actions/cache/restore` and a `save` step on main): an entry a pull
  request or a merge group saves can be read by no other ref, and each
  repeated main's, 15 copies of each at a time. The H.264 conformance zips
  still save from every ref, partial downloads included, so that a pull
  request does not download them again on each push while the publisher
  is down.

- **The other ISO base media jobs restore it too** (`isobmff-writers`,
  `isobmff-decode`, `isobmff-transcode`, `transcode-compat-shard`). `isobmff-decode`, `isobmff-transcode` and `transcode-compat-shard` use the build
  with the FFmpeg fallback, dav1d and libvpx (`target/fallback`), which
  `isobmff-fixtures` runs on main only, after its checks, so that its entry
  keeps holding it: one entry for the five jobs instead of a new one for
  `target/fallback`, with the repository already at its 10 GB.
- **`ci-changes` keeps the shared fixtures between runs**, saved on main
  only, under a key of everything that generates them:
  `scripts/gen-fixtures.sh`, every file of `scripts/` it runs (found in the
  script itself, so a new helper joins the key without an edit here) and
  `scripts/install-oracle-ffmpeg.sh`. A pull request that changes one of
  them generates the fixtures on every push.
- **The comparator archive is cached by its digest on every branch**
  (`comparator-archive-<sha256>`, the digest the composed-audio
  registration pins). `ci-changes` restores it before generating the
  composed-audio fixtures and answers the generator's download of the
  registered address from it; the `opus` job of `audio-conformance.yml`
  restores the same entry before compiling `opus_compare`. Only an archive
  whose digest matched enters the entry, and the generator checks the
  digest again on what it is served. A pull request that changes the
  composed sources no longer downloads the archive from its publisher on
  every push.
- **The Matroska and transport stream oracles restore `isobmff-fixtures`'
  cache** (`shared-key: isobmff-fixtures`, `save-if: false`). That job
  builds every crate, profile and feature the other two build, so their
  own entries, 164 MB each per `Cargo.lock`, repeated part of its 257 MB.
  The key is the one `isobmff-fixtures` already writes, so no run starts
  cold.
- **`check` keeps its own entry.** Clippy's metadata-only builds are not
  what the fixture jobs build, and the other way round. `check-tests`, which
  runs the workspace, feature and release tests beside `check`'s clippy
  configurations and oracle comparisons, restores that entry
  (`shared-key: check`, `save-if: false`) instead of adding one.
- **bench-guard's decoder build is under `target/`** (`target/decoder`), so
  rust-cache keeps its dependencies; in `$RUNNER_TEMP` it rebuilt every
  dependency on every run. The base commit's two builds stay in
  `$RUNNER_TEMP`, seeded from `target/` and `target/decoder`: main never
  builds them, so no cache would hold them, and a target directory shared
  with the head would let cargo take the base's build for the head's.
- **bench-guard saves on failure too** (`cache-on-failure`). On main the
  job fails when a count is over the tolerance, after its builds, and
  without it main's only bench-guard entry was two `Cargo.lock` versions
  old. Its key carries `decoder`: an entry saved before the decoder build
  moved holds no `target/decoder`, and rust-cache saves nothing over an
  exact hit, so an old key could have kept it out for as long as the
  `Cargo.lock` did not change.

## DCO sign-off

Every commit a pull request adds carries a Developer Certificate of Origin
sign-off by its author. `scripts/dco_check.py` is that check; it runs in
`deny.yml`, which nothing filters, and its tests in
`scripts/dco_check_selftest.py` run in the same job. A commit passes when
one of its `Signed-off-by` trailers carries the author's email, compared
without regard to case; a merge commit is judged like any other. On a
failure it names the commit and how to fix it:
`git commit --amend -s --no-edit` for the last commit. For earlier
commits, `git rebase --signoff <base>` signs every commit of the branch,
but it rewrites history, so the branch is pushed with
`--force-with-lease`, and it drops merge commits. On a branch that uses
merge commits, `git rebase --signoff --rebase-merges <base>` keeps them,
but the merges it recreates carry no sign-off, so an unsigned merge is
redone with `git merge --signoff`.

- **The email, not the name and email.** GitHub writes a squash merge with
  the account's display name as its author and signs it with the account's
  login, so on `main` the two names differ while the email is the same.
  The email is what identifies the person; the name is free text.
- **Commits already on `main` are skipped.** The check reads
  `BASE..HEAD` minus everything reachable from `origin/main`. A stacked
  pull request's base is another branch, and once that branch merges
  `main` in, `BASE..HEAD` holds `main`'s own commits, which the pull
  request did not write and cannot sign. The checkout fetches every branch
  (`fetch-depth: 0`), so `origin/main` is there; when it is not, the
  check fails rather than judging nothing.

## Default builds and patents

Default builds contain no implementation of a still-patented codec, and CI
checks it. `scripts/patent_free_check.py` is that
check. It runs in `deny.yml`, beside the licence checks, so no filter
skips it. It holds the list of crates that implement such a codec
(`coreav-h264`, `coreav-kernels-h264` and `coreav-backend-h264` today, all
H.264), runs `cargo tree --target all -e normal,build` for the default
features of every other workspace member, and for each build a package
script makes with other features (the npm command's
`--no-default-features --features cli`, and the release's default build,
`--features release-default`, which the native npm packages carry too),
and fails when one of those
graphs holds a listed crate. It also fails when a listed crate is no
workspace member, so a renamed crate cannot leave the list checking
nothing. Opting in stays a feature (`native-h264` of `coreav-cli`), which
the check leaves alone.

- **The list lives in the script, not in each crate's manifest**
  (`[package.metadata]`). A marker in the manifest would let a new codec
  crate declare itself, but a crate that forgets the marker passes either
  way, and the list is the patent review's result. It
  belongs with the check and changes in the pull request that adds such a
  crate.
- **`cargo tree`, not `cargo metadata`'s resolve.** The workspace resolve
  unifies every member's features, so it cannot say which member's default
  build pulls a crate in; one tree per member can. All 26 trees take
  about 3 seconds.
- **Normal and build edges over every target.** Dev-dependencies never
  reach a shipped artefact, and `--target all` covers the wasm builds'
  target-specific dependencies.

## Measurement analyzers

`deny.yml` runs `python3 -I -m unittest discover -s scripts/tests`: the
tests of `scripts/h264_parity_bars.py`, the one analyzer of an H.264
round's speed bars, and the check that no new file named `analyze*.py`
is added under `docs/measurements` (it reads names only; the ones there
are listed in
`scripts/tests/analyzers-grandfathered.txt`; `docs/design/h264.md`, "A
round's bars: one analyzer, complete reports"). It runs there, not in
`ci.yml`, because a round's measurements often change `docs/measurements`
alone, which `ci.yml`'s filter skips. A new step of an existing job, so
the required-check list does not change.

## Issue references

The code here started in another repository, and its comments, tests,
scripts, notes and file names cited that repository's issues and pull
requests by number. Those numbers mean nothing here, or name an unrelated
issue of this repository. `deny.yml` runs `scripts/issue_refs_check.py`
and its tests: every tracked text file and every tracked path fails on a
bare `#N` and on `issue N`, `PR #N`, `prN`, `pull request N` and
the like, a name wrapped onto the next line included. The error names the
fix: say what the issue or pull request is about, or, for one of this
repository, write `coreav-dev/coreav#N`.

- **By form, not by number.** Both repositories number from 1, so no
  number or range tells them apart, and a list of the other repository's
  numbers would publish them. Naming the repository is the one form that
  is unambiguous, and it costs a few characters in a comment.
- **Not references:** libFuzzer's status lines, `uname`'s build number,
  ffmpeg's stream specifiers, ffprobe's read intervals, the host gate's run
  counters, and the salts of held-out draws, whose text fixes the draw.
  The test data of the pull request text checks, where GitHub reads `#N`
  as this repository's, are exempt by file.
- **Not caught:** a number alone in a file name or a build label
  (`summary-123.json`, `mbl-123`), which names hold for counts, dates
  and sizes too, and the contents of compressed files. Review stops those.
- **In `deny.yml`,** which nothing filters: a comment can change in any
  file, a documentation-only one included.

## The documentation site

Three checks keep the documentation site in `docs-site/` true to the code (`docs/design/docs-site.md`, "Checks"), each in a workflow that already runs where its input changes:

- `crates/coreav-cli/tests/docs_site.rs` compares each command's `--help` with the help text its page shows, and fails on a command without a page. `cargo test --workspace` runs it in the default build; one more step of `ci.yml`'s `check-tests` job runs it with `--features ffmpeg-fallback`, for `coreav thumbnail` and `coreav transcode`.
- `scripts/tests/test_docs_site.py` checks the page list, the links into the repository and between pages, the measurements index and the public text. It is one of the tests `deny.yml` already discovers in `scripts/tests`, so it runs on every pull request, including one that only renames a design note a page links.
- `docs-site.yml` runs Mintlify's strict build and its link check with the CLI's npm package at a pinned version and no account, on changes to `docs-site/`. It is not required (`# workflow-check: not required`): requiring it would change the branch ruleset, and the two checks above, which are, cover what a broken page costs most often.

None of them adds a required check name, so the table below is unchanged.

## The 0.1.0 compatibility round

`compat-0.1.0.yml` runs R2 and R3 of the 0.1.0 round (`docs/measurements/compat-0.1.0/README.md`) by hand, at a commit given as input, on spent files (`rehearsal`) or on draw 6 (`draw6`, which also needs `open_draw`), split over four runners. The R2 and R3 shards receive the corpus credentials only in their fetch steps. The R4 rehearsal and scan steps combine fetching with tool execution and retain those read-only credentials in their environment. It publishes counts only, in its job summary and the `compat-0.1.0-summary` artifact; the per-file records are sealed to `tools/compat-corpus/evidence-public.pem` before they leave a runner, because an artifact of a public repository is readable by anyone. A pull request that changes the workflow runs the rehearsal, which also runs the R4 host's job on a runner (`scripts/compat_r4_gcp.py --local`) and scans which R4 pairs of the gate's and the rehearsal's files write to the fallback log (`tools/compat-corpus/r4_scan.py`): any such line voids R4, so the scan names, before the round, the commands and files that would void it. It is not required (`# workflow-check: not required`): it is a measurement, not a gate. R1 runs as a step of the three fixture jobs in `ci.yml` (`isobmff-command-compat`, `mkv-fixtures`, `ts-fixtures`), `run.py commands --set 0.1.0` with no baseline; its verdict goes to their job summaries and its report to their artifacts, and a miss or a void run does not fail them, so a change of the oracle's output is reported there without blocking unrelated pull requests; a run that measured nothing fails them. The workflow's report step likewise takes a miss or a void run as a result and fails on a run that measured nothing.

`codec-coverage.yml` runs V1, V2 and V3 of the 0.1.0 codec coverage bars (`docs/measurements/compat-0.1.0/codec-coverage-plan.md`) by hand, at a commit given as input, on the rehearsal's 40 files of corpus v1 (`rehearsal`) or on every `real` file of corpus v1 (`v1`). It builds the plan's run manifest once (the full build's `coreav`, `decode-oracle` linked against the same static dav1d and libvpx, the `ffmpeg` test executable with `release-full`, and x264), runs V1 over 40 runners for `v1` and 4 for `rehearsal`, and runs V2 and V3 in one job on the fixtures the pinned FFmpeg makes. A V1 shard fetches each file when its turn comes and deletes it after its record, because a shard's files do not fit a runner's disk at once, so the corpus store's read-only credentials stay in that step's environment; `decode_breadth.py` passes none of them to the programs it runs on the files. V1's per-file records are sealed to `tools/compat-corpus/evidence-public.pem` before they leave a runner, and a runner refuses to seal to a key whose fingerprint is not the one the workflow names. A shard stops starting files, and stops the sides still running, at a deadline before the job's limit, so that its records are sealed; those files, and those of a shard that reported nothing, run again on one Compute Engine VM (`scripts/codec_coverage_gcp.py rerun`). The report job puts the manifest together and fails when an item differs from the plan's table. A pull request that changes the workflow or the tools runs V2 and V3 on the fixtures and V1's tests on the decode fixtures they make, and reads no corpus file. It is not required (`# workflow-check: not required`): it is a measurement, not a gate.

Manual dispatches of both measurement workflows must run from `main` and give the exact full candidate SHA registered in `docs/measurements/compat-0.1.0/README.md`. Before planning any build or measurement, a sparse checkout reads that dispatch's `main` revision, never the input commit. `scripts/registered_candidate.py` refuses an omitted or mismatched input, a malformed or ambiguous registration, and another branch or tag. Both plans publish only the validated candidate, and their downstream jobs require the plan to succeed. Codec-coverage pull request checks still use the pull request head for their fixtures without requiring a candidate registration. `scripts/tests/test_registered_candidate.py` runs the actual guard and plan shell blocks and checks those dependencies.

The compatibility workflow separates the Rust artifacts from the tools that judge them. Both `coreav` and its Rust harness build in a second checkout at the registered candidate; the workspace root and every execution or reporting job use the immutable dispatched tooling SHA. `scripts/compat_sources.py` requires that tooling to be on `main` and descend from the registered tooling floor and candidate, and refuses a changed oracle, input or harness-driver source before any build or corpus fetch. Pull requests may use their own tooling head, but only rehearse on spent inputs with the registered candidate's Rust artifacts. The helper records the two source SHAs, compiler version, artifact roles and hashes in `sources.json`; each consumer verifies the downloaded bundle against its checkout, plan and run before use. Retries may reuse a build from an earlier attempt of the same run. The summary retains that manifest and prints both complete source SHAs and both artifact hashes. Synthetic Git histories, mutated bundles and executed workflow shell blocks in `test_compat_sources.py` and `test_compat_workflow.py` enforce the boundary. The registration's deviation explains why a newer Rust harness is not used: it could turn a change in linked product code into a candidate failure.

That helper also owns the closed judging-file roster. `docs/measurements/compat-0.1.0/judging.json` registers their SHA-256 values, including the workflow's verdict expressions, Python checkers and their local code and divergence-data dependencies. Planning hashes committed blobs, not working files, and names any drift before emitting a candidate or starting a build. Artifact consumers recompute the same registration and hashes. The helper's `register` command generates the JSON after a reviewed code commit; the JSON is committed separately so neither it nor any hashed file contains its own hash. Tests, the round README and R4 tools are outside this R2/R3 roster. Mutation tests change every roster member, and the dispatch shell regression proves changed judges cannot reach measurement.

The [forward-only registration amendment](compat-registration-amendment.md) binds the observer's driver and path-module sources to the candidate that builds it, rather than unused development copies. Frozen inputs consumed by tooling still require candidate/tooling identity. The complete frozen roster remains mandatory in artifact verification. The existing unfiltered `deny-checks` job also runs the helper's media-free real-registration digest check, so changed judging bytes cannot wait unnoticed for a later measurement dispatch. The check never refreshes the registration or starts a corpus run.

## Labels

The repository's labels are kept as code in `.github/labels.yml`: area labels (`area:h264`, `area:compat` and so on), kind labels (`bug`, `perf`, `feature`, `docs`, `tracking`) and resolution labels (`duplicate`, `wontfix`). `labels.yml` in `.github/workflows` runs `scripts/label_sync.py` on a push to main that changes the file, the script or the workflow, and by hand: it creates or updates every label in the file and deletes the ones listed under `retired` (GitHub's default labels this set replaces). `deny.yml` runs `label_sync.py --check` on every pull request, so a file the script would refuse, or an issue form that sets a label the file does not define (GitHub drops such a label silently), fails before it merges, not after.

- **Retired labels are named, not inferred.** A label in neither list is left alone and printed. A strict mirror would delete every label not in the file, including the ones workflows own: `pr-redirect` finds the issues it already opened by `from-pull-request`, and `python.yml` and `npm.yml` read `wheels` and `binaries`. Deleting a label also strips it from every issue that carries it, so deletion happens only for a name someone wrote down.
- **The built-in token with `issues: write`, and nothing else.** The labels API needs that permission and no secret; the workflow runs only on a push to main or by hand, never on a pull request's code. The job runs only on main and only in this repository, so a manual run on another branch does nothing and a fork's labels are left alone. It is not a required check (`# workflow-check: not required`): it never runs on a pull request.
- **A short standard-library script with `gh`, not a third-party action.** The label-sync actions in common use would each need an entry in the Actions allowlist, for what is one short script. The file is written in a narrow shape the script parses itself, as `workflow_check.py` does, rather than adding a YAML library to the runner.
- **The issue forms set a kind label** (`bug`, `feature`, and `perf` for a benchmark result); areas are added by whoever triages, since a form cannot know them. The sample-media form sets none: an offered file is not yet a bug or a feature.
- **`good first issue` and `help wanted` are retired.** Code pull requests are not accepted (`CONTRIBUTING.md`), so labels that invite them would bring contributions that end up turned into issues.

## Rejected alternatives

- **Require the heavy jobs directly, with no report job.** It works once
  the filters are on the jobs, because an `if:`-skipped job reports a
  success, and it is one job cheaper per workflow. Rejected because the
  ruleset would then name a dozen job ids and every matrix combination
  (`smoke (20)`, `smoke (22)`, `smoke (24)`), and renaming a job or adding
  a matrix entry would silently leave a required check unreported. The
  report job is one stable name per workflow.
- **Keep the trigger filters and add a companion workflow with the inverse
  filter**, the shape GitHub's own documentation suggests. It is cheaper
  still — the companion runs only when the real workflow does not — but it
  duplicates every filter list in a second file, where the two can drift
  apart without anything noticing until a pull request hangs.
- **A filter step inside each heavy job that exits early.** No
  `<workflow>-changes` job, but every heavy job then starts a runner, which
  costs more than the one job it saves as soon as a workflow has two.
- **A third-party action for the changed files** (`dorny/paths-filter`).
  It would need a new entry in the Actions allowlist for forty lines of Python.

## Required checks

### Required status checks (exact names)

These are the names a branch ruleset requires, exactly as written. Only a check that
**appears on every pull request** can be required: a workflow its path filter skips
reports nothing, and a required check that never reports leaves the pull request
pending for ever. Each required workflow therefore filters in its jobs, not in its
trigger, and ends in one report job that always runs and fails when a job above it
failed.

| Check | Workflow | Note |
|---|---|---|
| `deny` | `deny.yml` | The licence, advisory, repository and PR DCO checks, reported by the `deny` job, which fails when they failed, were cancelled or were skipped; on main, a successful same-tree merge-group result may replace repeated checks |
| `ci-report` | `ci.yml` | Every job of `ci.yml`: formatting, strict Clippy and workspace tests with existing platform filters, MSRV, affected-target PR fuzzing, ISO base media fixtures including `isobmff-command-compat`, Matroska and transport stream oracles, exact-eight H.264 fast and safe smoke, kernel and identity checks, SVT-AV1 and the instruction-count guard; proven main trees retain the baseline guard and shared-cache maintenance. Full H.264, arm64 conformance and composed-transcode shards and merger run independently in `ci-full.yml`, not under this report |
| `python-report` | `python.yml` | The abi3 wheel and its tests, or on main their successful same-tree merge-group result |
| `npm-report` | `npm.yml` | The npm packages, launcher and smoke tests, or on main their successful same-tree merge-group result |

## The pull request's shape

`pr-text.yml` runs on every pull request event, an edit of the title or body included, and fails when the text breaks a rule of the pull request template that a script can judge. Review used to check these by hand on every pull request, and missed them: fourteen of the first twenty-two commit subjects on `main` are longer than 72 characters.

- `scripts/pr_text_check.py` without the private list: Korean text, a session or run identifier, spend details.
- `scripts/pr_shape_check.py`: a title of the form `type(scope): summary` (a breaking change's `!` before the colon allowed) with one of the template's types, a summary of at most 50 characters and a title under 72; commit subjects of that form (merge commits excepted) and at most 72 characters. `Co-Authored-By` and "Generated with" lines are not checked. Each failure says what to do instead.
- `scripts/pr_shape_check.py`, the body: a level-2 heading for each section the template keeps (`TL;DR`, `Background`, `What changes`, `Decisions`, `Evidence`), written as `## ` or as the setext form GitHub renders at the same level. The headings are markdown-it-py's tokens, not a rule kept in the script, so a `## ` line inside a code fence, an HTML block, a table or a block quote is not one of the body's sections and a section cannot be hidden behind one. Its test reads `.github/pull_request_template.md`, so a section the template adds or stops requiring fails the check's own test rather than going unnoticed.
- The parser is pinned by version and SHA-256 in `scripts/pr-text-requirements.txt` (markdown-it-py 3 and mdurl, both MIT, which `deny.toml` allows), installed with `pip install --require-hashes` by `pr-text.yml` and by the `deny.yml` step that runs the check's tests. It is the 3.x line because that is the newest that runs on Python 3.8, and an agent's own `python3` is 3.9 on macOS.
- Not checked, because they need judgment: one outcome per pull request; hard-wrapped body lines, since a line break inside a paragraph and a line break between a tool's inline HTML are the same text to a parser, so prose the check should reject cannot be told from markup it should keep; a body that is long, repetitive, or retells the diff.
- Not a required check (`# workflow-check: not required`): requiring it would change the branch ruleset. Its failure still shows on the pull request, and a pull request is merged with every check green.
- Rejected: putting it in `deny.yml`, which does not run when only the title or body is edited.

## HEVC tiers

`hevc-conformance.yml` keeps its path-filtered main push and pull-request triggers and its manual dispatch. Header tests remain unchanged. Every selected run also compares the four registered synthetic recipes on Linux: exactly eight Main10 64×64 unfiltered pictures. `hevc_smoke.py` reuses the existing inspection, target selection, metadata validation and pixel comparison. It refuses other platforms before launching a child and retains only a safe JSON result, including incomplete failures. This smoke check does not fetch official archives or private files and does not replace full conformance evidence.

The `hevc-vectors` and `profile-census` jobs run only for explicit main pushes, daily scheduled runs at 03:45 UTC, and manual dispatches. The vector job retains full headers, intra and filter coverage and complete C1 scalar reconstruction. The fixed-file census retains all 54 identities and complete C2 packet comparisons in four fixed shards, with distinct sealed artifacts and every original EOF obligation. Pull requests run the smoke tier instead. This non-required workflow has no merge-group trigger, and only pull-request runs can cancel each other.

To verify full HEVC evidence at an open pull request's exact head, dispatch `hevc-conformance.yml` on that branch, wait for completion, then run:

```sh
GH_TOKEN="$READ_ONLY_TOKEN" python3 -I scripts/ci_full.py verify --pr N --suite hevc-conformance
```

`--suite` is repeatable. The default selects only registry entries whose `final_head` is `always`; HEVC is `area`, so it requires explicit selection. Empty and unknown selections fail closed. HEVC verification requires `hevc-vectors` and `profile-census (0)` through `profile-census (3)`, including complete scalar conformance output and the packet comparison proof step in every shard. It rejects incomplete, skipped or duplicate evidence, rechecks newer dispatches and attempts, and confirms the head did not change.

After main push or scheduled completion, `ci-full-failure.yml` checks out its trusted workflow SHA and reads only Actions metadata. It never downloads artifacts or logs or executes the triggering branch. Its token has contents and Actions read access and issues write access. Failures open or update a deduplicated HEVC decoding issue; missing full work is classified as CI infrastructure. Later success does not close the issue automatically. Manual dispatches, pull requests and merge groups cannot publish issues.

## Before opening a pull request

Two checks run on the agent's machine, not in CI: this repository holds no
cross-repository token and no private secret.

- **The pull request's text.** `scripts/pr_text_check.py --title TITLE --body-file BODY.md` fails on Korean text, a session or run identifier and spend details, and, given the private list of names and message forms in `PR_TEXT_TERMS` (one case-insensitive regular expression per line), on those too. Run it with that list before opening the pull request and after editing its text; `pr-text.yml` runs it without the list. `scripts/pr_shape_check.py --title TITLE --body-file BODY.md --commits FILE` (FILE from `git log --format='%H%x00%P%x00%B%x00' origin/main..HEAD`) is the shape check `pr-text.yml` runs; it needs `pip install --require-hashes -r scripts/pr-text-requirements.txt` first, into the interpreter rather than a user site, which `python3 -I` does not read.
- **The code-similarity check.** A change to `crates/coreav-h264`, `crates/coreav-kernels-h264`, `crates/coreav-opus`, `crates/coreav-kernels-audio`, `crates/coreav-vp9`, `crates/coreav-kernels-vp9`, `crates/coreav-av1` or `crates/coreav-kernels-av1` is compared, before it merges, with the other implementations' sources by the check kept in the operations repository, run there on the pull request's head; its result (pass or fail, and the commit checked) goes into the pull request's Evidence.

## Cost

A report job and a changes job per required workflow (`ci.yml`'s used to be
six of each), about a minute each billed, so about six minutes of runner time
per pull-request event, whatever the change touches; a documentation-only
pull request paid about one before the report jobs. Three smaller additions
on top: `python.yml` and `npm.yml` now also start on a push to main and on a
label whatever the paths, where their trigger filter used to stop them; and
because the report jobs carry `if: always()`, a run superseded by a new push
starts its report job too, which then reports the cancellation as a failure
on the superseded commit ("Concurrency" above says why not `!cancelled()`).

With the merge queue on, a pull request's required workflows run once more for its merge group (without fuzzing); the resulting main push reuses a matching successful tree rather than repeating the suite ("Main pushes after the queue").

Measured on 2026-10-30, a pull request push that changes `ci.yml` (every job
of `ci.yml` runs, and the changes and report jobs of `python.yml` and
`npm.yml`): 25 jobs started, 11 of them changes or report jobs, with one
report per group of `ci.yml`'s jobs; 20 jobs, 6 of them changes or report
jobs, with one `ci-report`.

The heavy jobs are still skipped, which is where the minutes of an earlier change and
of the shorter pull request fuzz runs actually are. The whole cost falls to nothing when the
repository is public and standard runners are free.

## The queue detector

`queue-detector.yml` is not required by branch protection and changes no required workflow. Every ten minutes, at minutes 7, 17, 27, 37, 47 and 57, it checks out trusted `main` with checkout credentials disabled. A single non-cancelling concurrency group serializes its state writes. Scheduled runs are shadow-only unless the repository variable `QUEUE_DETECTOR_LIVE` is exactly `true`. Manual runs cannot publish alerts.

The detector observes entries in `AWAITING_CHECKS`, retaining both the pull request head and the merge-group commit. All four latest merge-group workflows must have successful latest attempts. Required contexts come from the active branch rules, refreshed hourly and again before publishing. Unknown contexts or a different source app stop detection rather than becoming missing reports.

For each required name, the name-filtered check-run index must contain zero matching rows on that group commit from the configured app. The corresponding attempt's complete job list must identify a direct check that proves success for the same name, app and commit. An indexed success suppresses an alert even if its ID differs. Indexed non-success records are `INDEX_STALE`, not missing. A complete job list and suite both lacking the report give `NO_GATE_JOB`, also not an alert. API failures, incomplete pagination and malformed evidence are `UNKNOWN` and reset observation streaks.

An episode is the queue entry, group commit, context and direct check ID. It needs three clean observations spanning at least twenty minutes. A gap over twenty minutes, an unknown result, a new attempt, a changed pull request head or a changed episode restarts observation. Ages use GitHub's HTTP `Date`, not run or check timestamps. Cron can be late or dropped, so twenty minutes is a minimum observation span, not a notification guarantee.

Immediately before publication, the detector rechecks queue identity, both heads, the latest workflow attempts, direct success, active required contexts and index absence. It posts only to coreav-dev/coreav#43 and includes the pull request head, group commit, missing names, evidence IDs and KST observation times. The comment describes an index omission, not its cause or GitHub's internal queue decision. It never reruns jobs, enqueues, dequeues or changes a ruleset.

Versioned state lives in an Actions cache. Missing or invalid state delays detection. Durable comment markers by `github-actions[bot]` deduplicate every episode even after cache loss or an ambiguous POST response; the detector reads all comment pages without an age cutoff. Comment POSTs are never blindly retried. Shadow runs put would-be comments, observation gaps and unknown outcomes in the job summary without posting. A cached per-episode shadow marker avoids repeated final rechecks and duplicate shadow reports without preventing later live publication. The bounded shadow display history is separate from that marker. Only outcomes passing the final recheck enter shadow history, and completed summaries survive a later group's API failure. Cache loss can repeat a shadow observation, so the activation audit groups results by episode key.

Each tick has a 120-request cap and a sixty-second budget, including retries and reads. A process alarm interrupts stalled network reads. Server errors and timeouts have at most two retries with jitter; permission failures and secondary rate limits do not retry. Fewer than 150 remaining API requests stops the tick. No response body or token is printed on an API error. Persistent configuration failures fail this non-required job; transient incomplete evidence produces an unknown summary without an issue alert.

Top-level failures, including failed permission probes, add one diagnostic line to the log and job summary. It always contains a static failure class. Request metadata is conditional: before any API request is prepared, the diagnostic contains only `failure_class`. Otherwise, it can include a static endpoint label and, when available, HTTP status, filtered GraphQL error `type`/`path` fields and rate-limit headers. Request labels omit query parameters and identifiers. The trace resets for every attempt; it describes the last request, which may have succeeded before later evidence validation failed. Errors caught inside individual required-check observations still appear only as unknown outcomes.

The permitted headers are `X-RateLimit-Limit`, `X-RateLimit-Remaining`, `X-RateLimit-Used`, `X-RateLimit-Reset`, `X-RateLimit-Resource` and `Retry-After`, as documented for [REST](https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api) and [GraphQL](https://docs.github.com/en/graphql/overview/rate-limits-and-query-limits-for-the-graphql-api). Numeric values accept at most ten ASCII digits, and resource names come from a closed set. GraphQL diagnostics retain at most five errors, with paths limited to eight query-field names or indexes below one hundred. Unknown or malformed values become fixed markers. Error messages, exception arguments, response bodies and all other headers are omitted; strings are never accepted merely because they look printable.

### Activation

The new workflow cannot be dispatched until it exists on the default branch. Pre-merge synthetic tests and a local read-only smoke check therefore do not prove `GITHUB_TOKEN` permissions. GraphQL errors give an unknown result, so a green scheduled job alone is not permission proof. Keep live alerts disabled through these steps:

1. After merging, dispatch `queue-detector.yml` on `main` with `mode=probe`. This reads real queue, rules, runs, attempt jobs, direct checks, suite checks, index and issue-comment endpoints with the workflow's own token. Every endpoint must succeed; a failed probe's diagnostic class and allowlisted metadata guide diagnosis without exposing its response body.
2. Retain at least seventy-two hours of scheduled shadow results through a real queue cycle, starting at the first successful scheduled observation rather than the merge or a manual probe. Inspect every would-be alert against its evidence, including gaps and unknown results. A synthetic replay is not a substitute for these observations.
3. Explicitly dispatch `mode=notice` to publish one permission-verification comment on coreav-dev/coreav#43. Its successful creation proves issue-comment write access. Dispatch it again and verify that it posts nothing.
4. Only after those checks, the maintainer sets `QUEUE_DETECTOR_LIVE=true`. The script also requires the bot-authored permission notice before it can publish alerts, so a prematurely set variable alone cannot activate publication. Removing the variable disables alerts. If the workflow token cannot read the queue or rules, do not widen permissions automatically or substitute a personal token.

The workflow requests `contents`, `actions`, `checks` and `pull-requests` read access, plus `issues` write access for that fixed comment destination. It executes no pull request source and does not persist checkout credentials. Its tests run in the existing `deny.yml` Python discovery step. No new required check is added.
