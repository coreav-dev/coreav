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

Without the samples, FFmpeg's H.264 decoder thread sometimes loses a race with the printing thread, and the same command then prints what the decoder had not yet set: `is_avc` as `false`, and other values for `nal_length_size`, `extradata_size`, `mime_codec_string`, `sample_aspect_ratio` and `display_aspect_ratio`. CoreAV prints what the `avc1` sample entry and its configuration say.

## Media of any size

`probe_stdin` walks the top-level boxes and reads no further than the next decision needs. It names the reach that the pipe gives `ffprobe`:

- **Whole**: the complete JSON document of formats and streams under `pipe:0` or `pipe:`, for a file shorter than 1 MiB whose movie box is first. The input is read to its end, so a producer that keeps the pipe open delays the answer. Every track kind that the file reader knows is native. `ffprobe` cannot go back in a pipe, so its answer lacks what a file on disk gives: the `timecode` tag of a stream; the chapter use of a text track, which it lists as `mov_text` subtitles instead of `bin_data`; and, where chunks are stored out of order, whatever samples show of a track that it has not met when it stops. It reads the first in the file of the tracks' next samples, and stops at one that lies more than 64 KiB behind what it has read. Whether it finds one less far behind varies from run to run, so CoreAV counts that one as met. H.264 and AAC tracks that it has not met are described as in **Tables**; tracks that **Tables** does not take, such as H.264 with a `colr` or `fiel` box, and other codecs keep the entries of a file on disk.
- **Forward**: the movie box is first, for every other command and for longer files. Native when the first samples of all tracks lie within 1 MiB and, over the first 5 MB, storage order and decode order agree to within two seconds; stored in another order, a track's samples may arrive after `ffprobe` has stopped reading, and its answer then lacks their facts. CoreAV answers once the first samples and 4 KiB after them have arrived, which holds the longest AC-3 or E-AC-3 frame. The readers' look-ahead can ask for more, at most 1 MiB and between 4 KiB and 64 KiB in the files measured.
- **Held**: the file ends within 32 KiB, which is below every measured cut-off, up to its movie box when that is last and up to its first media box otherwise. The order of the samples does not matter there. A redirected file under the name `-` has this reach at any size, because `ffprobe` can seek in it. The first sample of every track must lie inside that part.
- **Tables**: the movie box is last and every track's first sample is more than 64 KiB before its end. Native for `avc1` H.264 without a `colr` or `fiel` box, and for AAC-LC whose configuration states that it has no spectral band replication. The entries that need samples are rebuilt from the movie box alone, and the `partial file` error is printed at `-v error` and above, without the memory address that FFmpeg puts in it.

These go to the fallback:

- a movie box that ends between 32 KiB and 64 KiB, or samples in that distance, where the answer depends on the writer's timing;
- a summary without sections of a **Tables** file, because FFmpeg's summary text there contains a memory address;
- packets, frames, counts, read intervals, detailed diagnostics, a forced format other than MP4 and descriptors other than 0, all before any input is read;
- containers other than MP4, fragmented files, and any top-level box that the walk does not know;
- in every reach but **Whole**: cover pictures, chapter, subtitle and timecode tracks, and H.264 whose `field_order` is `unknown`, which FFmpeg may still decode, unless its edit list holds only empty edits;
- input that no container reader recognises, so the fallback reports the error.

## Bounds

Standard input is untrusted and may never end.

- **Disk.** One private file, created exclusively with mode 0600 in the temporary directory. On Unix it loses its name before the first byte is read, so it goes with the process however that ends; elsewhere it is removed when the command ends, and a process that is killed leaves it behind. It holds at most 1 GiB. A movie box that starts later, or a full disk, selects the fallback; the bytes already read, including any that could not be stored, go to it first.
- **Memory.** The input passes through one 64 KiB buffer. Parsing uses the existing container limits, a movie box may not exceed the table limit, and the answer is staged in memory before standard output is touched. The staged answer is limited to the retained-byte limit plus 192 MiB for long tags: 16 MiB of them, each printed under two names at most, with a byte of text written as up to six. An answer over the limit goes to the fallback.
- **Time.** A box that cannot lead to a native answer stops the walk at its header. The placement check reads at most 65,536 samples of the tables.

A read error is terminal with exit status 3: the rest of the input is unknown, so no fallback runs. A non-blocking descriptor that has nothing to read yet is not an error: CoreAV waits for it, both here and while it passes input on to the fallback. A redirected file under the name `-` is probed in place and rewound for the fallback. A descriptor that is already part-way through a file always goes to the fallback.

## Replay

Input that was read to its end is handed over as a file under `pipe:0` and `pipe:`, since `ffprobe` never seeks under those names. Under `-` the same file would be seekable and change the answer, so the fallback gets a pipe. A pipe also joins the stored bytes to whatever the producer has yet to send. One thread copies; the parent waits for the child, not for the producer, and keeps the child's exit status.

## Alternatives

- Probing the spooled copy as a file gives a fuller answer than `ffprobe` does for a large file whose movie box is last, so a script would see different values.
- Sending every such file to the fallback is correct but leaves the most common layout that encoders write without a native answer.
- A forward-only source in each container reader would avoid the temporary file but duplicate the readers.

## Verification

`scripts/ffprobe_stdin_check.py` runs in CI against the pinned FFmpeg. It generates every layout above, compares exact standard output, exit status and errors under each name with several writers and selections, and requires a refusal and a byte-identical replay for the rest. It also covers rearranged chunks, samples outside the first media box, sockets, non-blocking input, redirected and part-read files, a producer that stays open, a full disk, a read error, an unusable temporary directory and a killed command. Unit tests cover the box walk, how far it reads and the spool's limit.
