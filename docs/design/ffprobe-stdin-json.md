# ffprobe input from standard input

## Goal

`coreav ffprobe` answers natively for media on standard input, named `pipe:0`, `pipe:` or `-`, wherever its answer is the pinned FFmpeg 9.0.2's answer for the same bytes on the same kind of descriptor. Everything else goes to the fallback, which receives the original arguments and every byte of the input. The reference is used only as black-box executables.

A pipe is not a file that happens to have no name. `ffprobe` cannot return to bytes it has let go, so the same MP4 file gives a different answer from a pipe than from disk, depending on where its movie box is. Matching that answer is the contract; printing the fuller one that a spooled copy would allow is not.

## What FFmpeg does

Measured with generated media through real pipes, on the pinned Linux and macOS builds. The container fields come from ISO/IEC 14496-12; the rest is observable behaviour of the executable.

| Input | `ffprobe`'s answer |
|---|---|
| `pipe:0`, `pipe:` | `filename` as spelled, no `size`, no format `bit_rate` |
| `-` on a pipe or socket | `filename` is `fd:`, `size` is 0, no format `bit_rate` |
| `-` on a redirected file at its start | `filename` is `fd:`, otherwise the file's own answer |
| Movie box before the samples | The file's stream facts, once the first sample of every track has arrived; it does not wait for the end of the input |
| Movie box after the samples, first sample at most 64 KiB before the end of the movie box | The same facts, given as soon as the movie box ends. Below 64 KiB the cut-off moves with how the writer divides its writes; the smallest file that failed was about 33 KB |
| Movie box after the samples, further away | Exit status 0 and a reduced answer: only what the movie box says. H.264 loses `profile`, `pix_fmt`, `chroma_location`, `field_order` and `bits_per_raw_sample`, its `level` is -99, and the colour entries that its parameter sets carry are absent. AAC loses `profile`. One error names the track stored first and its offset: `partial file` |
| Text, zeros, no input at all, a cut-off movie box | Exit status 1 and an empty document |

Without the samples, FFmpeg's H.264 decoder thread sometimes loses a race with the printing thread, and the same command then prints `is_avc` as `false` instead of `true`. CoreAV prints `true`, which is what the `avc1` sample entry means.

## Media of any size

`probe_stdin` walks the top-level boxes and reads no further than the next decision needs. It names the reach that the pipe gives `ffprobe`:

- **Any**: the movie box is first and the file is shorter than 1 MiB. The input is read to its end, so a producer that keeps the pipe open delays the answer. Only the complete JSON document of formats and streams under `pipe:0` or `pipe:` uses this reach, with every track kind the file reader knows; other commands on such a file are held to the rules of **Held**.
- **Forward**: the movie box is first and the media reaches past 1 MiB. Native when the first samples of all tracks lie within 1 MiB and, over the first 5 MB, storage order and decode order agree to within two seconds. The input is read to 2 MiB past the start of the media box, twice what the first samples may span.
- **Held**: the movie box is last and ends within 32 KiB, which is below every measured cut-off. A redirected file under the name `-` has this reach at any size, because `ffprobe` can seek in it.
- **Tables**: the movie box is last and every track's first sample is more than 64 KiB before its end. Native for `avc1` H.264 without a `colr` or `fiel` box, and for AAC-LC whose configuration states that it has no spectral band replication. The entries that need samples are rebuilt from the movie box alone, and the `partial file` error is printed at `-v error` and above, without the memory address that FFmpeg puts in it.

These go to the fallback:

- a movie box that ends between 32 KiB and 64 KiB, or samples in that distance, where the answer depends on the writer's timing;
- a summary without sections of a **Tables** file, because FFmpeg's summary text there contains a memory address;
- packets, frames, counts, read intervals, detailed diagnostics, a forced format other than MP4 and descriptors other than 0, all before any input is read;
- containers other than MP4, fragmented files, and any top-level box that the walk does not know;
- in every reach but **Any**: cover pictures, chapter, subtitle and timecode tracks, and H.264 whose `field_order` needs decoding;
- input that no container reader recognises, so the fallback reports the error.

## Bounds

Standard input is untrusted and may never end.

- **Disk.** One private file, created exclusively with mode 0600 in the temporary directory and removed when the command ends. A process that is killed, or a directory that refuses the removal, leaves it behind. It holds at most 1 GiB. A movie box that starts later, or a full disk, selects the fallback; the bytes already read, including any that could not be stored, go to it first.
- **Memory.** The input passes through one 64 KiB buffer. Parsing uses the existing container limits, a movie box may not exceed the table limit, and the answer is staged under the retained-byte limit before standard output is touched.
- **Time.** A box that cannot lead to a native answer stops the walk at its header. The placement check reads at most 65,536 samples of the tables.

A read error is terminal with exit status 3: the rest of the input is unknown, so no fallback runs. A redirected file under the name `-` is probed in place and rewound for the fallback. A descriptor that is already part-way through a file always goes to the fallback.

## Replay

Input that was read to its end is handed over as a file under `pipe:0` and `pipe:`, since `ffprobe` never seeks under those names. Under `-` the same file would be seekable and change the answer, so the fallback gets a pipe. A pipe also joins the stored bytes to whatever the producer has yet to send. One thread copies; the parent waits for the child, not for the producer, and keeps the child's exit status.

## Alternatives

- Probing the spooled copy as a file gives a fuller answer than `ffprobe` does for a large file whose movie box is last, so a script would see different values.
- Sending every such file to the fallback is correct but leaves the most common layout that encoders write without a native answer.
- A forward-only source in each container reader would avoid the temporary file but duplicate the readers.

## Verification

`scripts/ffprobe_stdin_check.py` runs in CI against the pinned FFmpeg. It generates every layout above, compares exact standard output, exit status and errors under each name with several writers and selections, and requires a refusal and a byte-identical replay for the rest. It also covers rearranged chunks, sockets, redirected and part-read files, a producer that stays open, a full disk, a read error, an unusable temporary directory and cleanup. Unit tests cover the box walk, how far it reads and the spool's limit.
