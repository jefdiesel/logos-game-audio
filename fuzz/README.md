# game_audio fuzz harness

libFuzzer targets for the module's file and PCM uploads. They build on stable Rust: the crate
compiles the module's own sources (`../rust-lib/src`) with libFuzzer coverage, overflow checks and
debug asserts, and the C side (miniaudio with dr_wav, dr_flac and dr_mp3, stb_vorbis, and
`../rust-lib/csrc`) with AddressSanitizer and UBSan. UBSan stops at its first report. The Rust code
is not ASan-instrumented, but its heap goes through ASan's allocator.

| Target | What one input does |
|---|---|
| `file_wav`, `file_flac`, `file_mp3`, `file_vorbis` | `beginFile`, `append` in random part sizes (with some junk parts that must be refused), `end`, then plays it held in memory and streamed: `track`, `song`, `play`, `seek` to random and absurd places, `pause`, `resume`, `position`, rendering in between, and `unload`. An input that does not sniff as the target's format is skipped. |
| `pcm` | `begin2` with a random rate, channel count and format (valid and not), odd byte counts in random parts, then `end` and play. |

Each input also checks every reply's shape, that `end` again gives the same reply, that the output
is finite and within ±1, and that `unload` frees everything. A single call slower than
`GA_FUZZ_SLOW_MS` (10 s in sanitized runs) counts as a crash; re-time such an input on a plain
build with `./run.sh time`, where the line is 2 s. libFuzzer's memory limits are 256 MB for one
allocation and 2 GB in all.

```sh
./run.sh seeds                        # small valid files: needs python3, ffmpeg, flac, lame, libsndfile
./run.sh run file_flac 1200           # 20 minutes; add -fork=1 -ignore_crashes=1 to go on past findings
./run.sh replay file_flac out/artifacts/file_flac/crash-…
./run.sh time file_flac out/corpus/file_flac/*
./run.sh asan-tests                   # the module's cargo tests with the C side under ASan + UBSan
```

Inputs are at most 64 KB (`-max_len`), so costs that grow with file size were checked by hand, with
hostile 2 MB and 16 MB files of each format and larger ones of the slowest two (FLAC, MP3); the
MP3 figure is in the main README's limits.

`dicts/` has a libFuzzer dictionary for each format (chunk ids, frame syncs, tag magics). Corpora,
seeds and findings go to `out/` (or `$GA_FUZZ_OUT`), which is not kept in the repository. Tested on
macOS arm64 with Xcode's clang; the ASan runtime is found with `clang -print-resource-dir`.

## Found and fixed in 0.2.0

By the fuzzing:

- dr_flac: a binary-search seek divided by zero and turned the result into an integer (UBSan).
  Ported dr_libs 84f04159; see `../rust-lib/miniaudio/PATCHES.md`.
- stb_vorbis: a comment length was believed, up to 4 GB, and read byte by byte (seconds of work and
  gigabytes from a few KB). Built with `STB_VORBIS_NO_COMMENTS`.
- stb_vorbis: asserts on file data in the seek code aborted the process. Patch 0006; see
  `../rust-lib/stb_vorbis/PATCHES.md`.

By reading the code while writing the harness (cargo tests `absurd_lengths_do_not_overflow` and
`flac_bombs_stay_quick`):

- The module: a header's sample count near 2^64 (RF64, Wave64) overflowed the memory-limit sum.
  Lengths are now believed up to 2^40 frames.
- The module: a file with no length in its header was measured by decoding all of it, and a few
  hundred KB of FLAC silence holds hours (over 2 minutes in `end()` for 2 MB). Measuring now stops
  at 67108864 samples.

By the hand checks of big files:

- The module: a hostile MP3 of tiny damaged free-format frames held `end()` about 20 s at 256 MB.
  An MP3 is now refused past 32 MB (cargo test `mp3_files_over_32_mb_are_refused`).
