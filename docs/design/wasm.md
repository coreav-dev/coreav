# WebAssembly JavaScript library

`packages/wasm` is the private `@coreav/wasm` package. It hosts the existing `crates/coreav-wasm` module without creating a process. It is separate from the native npm CLI and its Node WASI fallback in [npm-cli.md](npm-cli.md). Publishing is not part of this package addition.

## Ownership and entries

Rust owns parsing, option validation, limits, documents and output writing. The JS host owns initialization, source sessions, range requests, error causes and output backpressure. There is one wasm-bindgen build and one engine per module instance.

| Entry | Responsibility |
| --- | --- |
| `@coreav/wasm` | Runtime-neutral exports and explicit synchronous `init(module)`; no automatic file or network access. |
| `@coreav/wasm/workers` | Imports a compiled `.wasm` module, initializes the engine and adds the R2 binding adapter. |
| `@coreav/wasm/node` | Reads the module's bytes from the package files and initializes the same engine. |

The specifiers are explicit, not conditional exports. Common sources and types do not depend on Workers or Node. `api.js`, `engine.js`, `errors.js` and `sources.js` are shared; `r2.js` is re-exported only by the Workers entry.

The private engine implementation accepts an artifact's bindings and fingerprint without importing generated glue itself. The package's `engine.js` supplies them. This is an internal ownership boundary, not a public factory or an additional module instance. The default engine keeps concurrent source sessions.

The separate H.264 artifact uses an internal exclusive profile. It admits one operation before source opening and retains admission through output backpressure and awaited session cleanup. Its output has no prefetch queue and each write is at most 256 KiB. Its sources accept fixed in-memory backing buffers of at most 4 MiB or platform HTTP/R2 byte streams through native BYOB readers, with one response at a time. Generic readers, custom HTTP producers, shared buffers and resizable buffers are refused. Response replacement awaits cancellation; a cleanup failure makes that engine unusable and keeps the host exception in `cause`. Backing-store capacity and pre-allocation charges are separate counters, not hosted isolate measurements. This profile is not enabled by the default package.

The unpublished `@coreav/wasm-h264` package adds `thumbnail` to the root, Node and Workers entries. It links the one-IDR backend directly, without the CLI's worker or transcode features. The default package remains decoder-free and has no thumbnail export. The [registered plan](wasm-thumbnail-memory-bars.md) defines the admitted subset and eleven separate gates; [allocation ownership](wasm-thumbnail-allocation.md) describes the implementation. The decoder-free browser WebCodecs path remains a later stage. Neither a passing Linux preflight nor these allocation contracts establish hosted Workers memory safety or authorize publishing.

The decoder prerequisite is available independently as `Mode::OneIdr` and `NativeH264::one_idr()`. It admits one complete supplied access unit, checks every slice header before picture start, rejects incomplete entropy-decoded coverage before output and enforces its SPS-derived 32 MiB codec allocation ceiling. This adds no WASM operation or package support. See [the decoder modes](h264.md#pictures-that-need-no-other-picture) for ownership and limits.

`init` accepts a compiled `WebAssembly.Module` or its bytes. It initializes once; later calls do not replace the instance. A trap marks the instance unusable for subsequent operations. Recovery needs a new isolate or module instance, not another call to `init`.

The module requires JSPI, exception references and SIMD. Node.js 24 uses `--experimental-wasm-jspi --experimental-wasm-exnref`. The synchronous in-memory document export does not imply that the whole module can initialize without JSPI. Browser loading and browser support are deferred. There is no automatic fallback to WASI.

## Operations

| JavaScript API | Command and result |
| --- | --- |
| `probe`, `probeText` | `coreav probe`, the native probe document. |
| `ffprobe`, `ffprobeText` | Fixed `coreav ffprobe -of json -show_format -show_streams` document. |
| `check` | `coreav check`, the policy verdict. |
| `chapters` | `coreav chapters`, chapter document. |
| `clip` | `coreav clip`, keyframe-aligned MP4 output. |
| `extractAudio` | `coreav extract-audio`, AAC stream-copy output. |
| `extractSubtitles` | `coreav extract-subtitles`, WebVTT output. |
| `remux`, `sanitize` | The corresponding stream-copy commands and summaries. |
| `hlsIndex`, `hlsGet` | HLS index bytes and summary, or one resource cut from an index. |

Native probe, check and remux have MP4/MOV and Matroska/WebM paths. `ffprobe` also has MPEG-TS support. The remaining operations have their own input restrictions; the presence of a probe path does not make every operation support that container.

`probe` options are `allow`, `strict`, `limits`, `scanFragments` and `scanFrameSizes`. Fragment scanning is off by default. It accepts neither `format` nor `filename`. Its Matroska path uses the library's limits; its explicit limit overrides apply to MP4/MOV.

`ffprobe` accepts `filename` and `limits`, with `filename` defaulting to `-`. Its limits reach each container. It does not accept arbitrary argv, packet/frame listings or another output format. It calls `ffprobe::probe_report` and `ffprobe::emit_json`, which leave the code that lists and decodes packets out of the module; `ffprobe::probe` and `ffprobe::emit` link it. Applications must use a label rather than a credential-bearing URL as the filename.

Rust validates operation options. JS passes them through rather than duplicating Rust's field lists. Decimal times are passed as text. `probeText` and `ffprobeText` return the module's JSON unchanged. Their parsed variants use `JSON.parse`, which can round integers above 2^53. `CoreAVError.documentText` likewise preserves the original error text.

## Source sessions

Each operation opens a new session. A memory session has synchronous `readInto`; a remote session has asynchronous `read`, optional cached `readNow`, and advisory `plan` and `planRegions`. Sessions expose a safe nonnegative integer size and can be closed. The engine validates foreign session reads before handing bytes to the module.

`bytesSource` serves existing buffers. `rangeSource` owns the shared reader, pipelines, cache, retries, cancellation and counters. `httpSource` adapts fetch responses; `r2Source` adapts only the R2 binding's `get` method. There is no SDK dependency or secret lookup.

Strong HTTP ETags are pinned with `If-Match`; R2 reads use `onlyIf.etagMatches` after the first response. Size changes are also rejected. Without a strong ETag, same-size replacement cannot be detected. HTTP redirects are refused unless explicitly enabled. This does not implement an application's SSRF policy or the native host's DNS-address policy.

The HTTP adapter refuses userinfo in URLs, requests `Accept-Encoding: identity`, and rejects compressed responses before reading their bodies. Fetch can decode a response whose length and range headers still describe compressed bytes, so accepting it would silently change the input size. Redirects are followed manually, at most five per range request, with no HTTPS downgrade. Caller headers are preserved on same-origin hops and permanently removed for the remainder of a chain after its first cross-origin hop. The adapter owns `Range`, `If-Match` and `Accept-Encoding` on each hop.

`maxRequests` counts range-reader requests and retries, not redirect hops. With redirects enabled, each reader request can make up to six platform subrequests. Reader statistics describe the latest closed session. The defaults are session settings, not a deployment-wide subrequest quota.

## Streaming and memory

An output operation returns after the first bytes are available. The host copies module memory views before yielding and queues approximately 1 MiB before waiting for the consumer. Reading or forwarding `body` allows `summary` to finish. Cancelling the body closes the session and releases pending reads. Failures before the first write reject the call; later failures error the body and reject the summary.

The shared reader defaults retain up to 48 MiB across forward buffers, recent bytes and the cache. R2 raises this to 72 MiB. `remux` and `sanitize` open their readers with a 40 MiB bound because output sample tables also occupy memory, up to the module's 64 MiB table limit. A source's stricter reader bound still wins.

These are not isolate-wide guarantees. Response bodies, output queues, index copies and JS objects also occupy memory. WASM linear memory never shrinks, so an earlier operation's high-water mark matters for later ones. Concurrent sessions add their allocations. `hlsIndex` buffers the entire completed index and `hlsGet` copies index bytes into the module. No 128 MiB safety claim follows from a per-session reader bound.

## Errors and application policy

`CoreAVError` carries a `coreav.error/1` document, exact `documentText` and an optional source/sink cause. Usage errors are `TypeError`. Missing objects use `SourceNotFoundError`; object changes and request caps use `SourceChangedError` and `RequestLimitError` as causes of I/O errors.

`errorResponse` maps usage errors to 400, missing objects to 404, parser rejections to 422 and I/O errors to 502; unrelated errors are rethrown. HTTP/R2 missing-object errors do not include the URL or key. For host I/O failures, the original exception stays only in `cause`; it is not copied to the public error message or response document. Applications must not log arbitrary causes.

Upload byte caps, HTTPS/host/userinfo policy, authorization, tenant scoping and HLS cache identity are application responsibilities. Example applications and their security tests are a separate change, not a blanket permission to expose arbitrary remote inputs.

## Package validation gates

The compressed size of the exact shipped WASM must be at most 1,048,576 bytes under `gzip -9 -n`. Validation requires the pinned Binaryen optimizer, a matching artifact fingerprint and current build provenance. Raw WASM, JavaScript and tarball sizes are recorded without introducing a growth tolerance.

The module job also prints how much each module's compressed size differs from main's, and the room left below the limit. A run on main keeps its two sizes and its commit in the Actions cache, which pull requests from forks can read too. A pull request is compared with the newest entry, and the job names that entry's commit. If there is none or it can't be read, the job says so. Neither the change nor a missing entry fails the job.

The example check reads its sixteen WebAssembly linear-memory bars only from the [registered plan](wasm-memory-bars.md): nine fresh operations, four HLS stages and writer batches at concurrency 1, 4 and 6. It rejects missing or duplicate steps, changed isolate/build identities, incomplete responses or deferred work, and inexact harness concurrency peaks. Warm mixed sequences, read-only batches, library-default readers, JavaScript heap and process resident memory remain diagnostic. The existing module tests retain their own concurrent-read assertion. No local measurement establishes a production isolate-memory guarantee.

The installed tarball is the package boundary. Its file set, exports, declarations, licences, notices and build fingerprint must agree with the built package. Generated notices cover the locked normal project Cargo graph with the build's target flags, excluding procedural macros, and the pinned standard-library dependency closure compiled for wasm32. This closure is a conservative superset of linker-retained code, not a claim of minimal linkage. This adds distribution notices without changing any licence.

## Application examples

The [Worker examples](../../packages/wasm/examples/README.md) show these application boundaries without adding them to the library. One media Worker owns the input policy for every document and stream-copy route. A separate HLS Worker serves only R2 objects. Each refuses requests until its authentication hook is replaced; anonymous access is enabled only by the local test harness.

Uploads count actual bytes, URLs require an explicitly allowed HTTPS host without credentials, and response messages and outcome logs do not copy arbitrary host exceptions. Every remote source explicitly sets a 40 MiB reader bound. HLS cache identities include the tenant-prefixed key, ETag, options and exact WASM fingerprint, with separate hash-named stored records. Admission precedes stored reads; retained and reserved bytes share an 8 MiB cap, with at most 16 ready or loading entries and one build. Rebuilds distinguish stored bytes from freshly built bytes and keep one loading owner per identity.

These are retention limits, not isolate-wide memory guarantees. A completed index is generated before its size can be refused, serving copies it into WASM, pending writes and evicted in-use arrays can retain bytes, and warm memory does not shrink. Local checks compare synthetic fixtures with the native operations and enforce the registered HLS linear-memory bars. Deployment, publishing and real R2 validation are outside these examples.

## Build and verification

The build reads the wasm-bindgen pin from `crates/coreav-wasm/Cargo.toml`, compiles profile `edge` for `wasm32-unknown-unknown` with SIMD, and generates web-target glue. It refuses `CARGO_ENCODED_RUSTFLAGS`, which would override the target flags, and remaps workspace and Cargo source paths out of the module. `wasm-opt` is optional for development; package validation requires the shared Binaryen pin, a positive SIMD instruction count and matching provenance. After optimization, the build writes a SHA-256 fingerprint of the exact module bytes. `moduleInfo().build` exposes this packaged-artifact fingerprint; a root caller must supply the corresponding module, not an arbitrary compatible build. The prepack check recomputes the hash and refuses stale metadata. Generated artifacts, provenance and legal files are ignored by Git; the archive contains the two licenses, root notice, generated upstream notices and fingerprint, but not provenance.

The contract tier runs byte-reader, local HTTP, mocked R2-binding, fingerprint and error tests without a module build. The module tier needs Node.js 24, the JSPI flags, the generated module and generated fixtures; missing fixtures are failures. It checks initialization, exact document text, operation parity between memory and ranges, output cancellation and concurrent sessions. The path-filtered, non-required `wasm.yml` workflow runs contracts on package changes and the module tier on ready pull requests, main pushes and manual runs, with one Linux environment and no credentials. Draft pull requests do not run the module build.

The existing module job also validates the tarball in an offline temporary consumer, compiles installed declarations against real Workers types, checks neutral bundles and runs copied examples against the native reference. The shared optimizer installer does not add a workflow, job, matrix or required check. These checks add build and fixture work to that job; changing the shared optimizer also selects the existing npm validation that consumes it. The memory-gate change widens the existing workflow's paths to every crate and the native reference, and runs example unit regressions in the existing contract job. Full format parity and real-runtime memory remain separate work; no timing or production isolate-memory result is claimed here.

The workflow remains non-required. A failed package or preflight step on main or an explicit `workflow_dispatch` verdict run records a release blocker, without blocking intervening merges. Each failing step has one open tracking issue; later failures append the commit and run rather than creating an issue per commit. PR failures stay on their PR, including forks. A separate reporter job owns issue writes and has no shared concurrency group that could discard a pending different-class failure. Concurrent creators recheck for the oldest matching issue, record the run there and close their higher-numbered duplicate only afterward. A reporting API failure leaves the new issue visible. A runner loss or whole-job cancellation still needs a manual report. The example check retains its five-minute timeout. Release still requires the separately named `workflow_dispatch` run at the frozen candidate SHA, with its URL recorded before judging, as the registered plan specifies. Ordinary CI and local passes are not that release verdict. This reporting policy supersedes the registered plan's earlier per-PR issue instruction without changing its bars or judging rules.

workerd listens on ports that it chooses itself and reports on a control descriptor (`--control-fd`), and the harness asks the worker for its first reading only after both reports. Ports that the harness finds free and hands over can be taken by then, or be the same port twice: with a taken inspector port, workerd stays alive, prints nothing and never answers.

Startup failures remain fatal. A start has 60 seconds, so that a loaded runner does not fail it. It also fails if the process ends, if the control descriptor carries anything but two different ports before the start is accepted, or if a successful answer is not JSON. The public diagnostic identifies the worker, the launch/exit/control/answer/deadline reason, the exit status, the time, the ports reported so far, the status or error name of the last answer, and how many bytes the process wrote. It never contains those bytes: each process's stdout and stderr are retained separately in the runner-local `.harness/runtime.log`, with the startup-failure status captured before cleanup. A successful probe from an earlier worker is not evidence that the failing worker started.

The build probes offline metadata before fetching locked workspace sources. Metadata needs manifests beyond the selected build, including host-specific packages. Graph queries use the pinned compiler and recorded non-remap Rust flags. Remap arguments are unit-separated so checkout and Cargo paths can contain spaces. The build remains the only legal-file writer. Packing verifies the generated notice record with Node's filesystem and crypto modules, without Cargo, rustc, rust-src or the raw target artifact. The record binds notice and shipped-artifact hashes to the pin, selection, manifests, lock, policy and generator inputs; it detects staleness, not forgery. CI regenerates the notices and independently checks artifact evidence.

The Rust distribution version and commit live in `scripts/rust-dist.env`, shared by the WASM package and the CLI's native and WASI distributions. Other workspace builds keep their existing toolchain. The shared generator lives in `scripts/notices/`. The generator selects the closure rooted at `std` and `panic_abort` in rust-src's library lock, retaining packages with a unique target rlib. In-tree copyright comes from the compiler's library copyright statement and its named license texts. `compiler_builtins` has an explicit row for its own and bundled libm texts. Vendored crate and copied-file checksums must agree with the toolchain lock and vendor metadata. Unknown in-tree licenses or missing upstream files fail with the library named.

Independent verification reads paths from both final and pre-strip module bytes, plus owner crate names from the pre-strip name section. The raw-module hash must match the build-owned notice record, source compiler commits must match the pin, and every observed identity must have notice coverage. This does not repeat the generator's Cargo query. Evidence is only a lower bound: a crate with no surviving path or name relies on the conservative closures, and the two recorded hashes do not themselves prove the raw-to-final transformation.

## Alternatives

Separate runtime packages would duplicate versions and contracts without independent release needs. Conditional root exports would make one import execute different loaders and make its declarations ambiguous. A factory/plugin API would add instance-replacement behavior that no current caller needs. Replacing the JS range planner with Rust would change cache placement, copies and suspension points; it is a separate measured change, not part of this host migration.
