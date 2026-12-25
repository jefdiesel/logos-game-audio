# stb_vorbis: what is vendored here

`stb_vorbis.c` is upstream stb_vorbis 1.25 (nothings/stb commit 033efa1, 2026-11-19), plus every
later upstream change to the file as of 2026-12-25, plus one change of game_audio's own. The
upstream changes are on stb's `dev` branch, not yet in a release; with them alone the file equals
`stb_vorbis.c` at stb `dev` commit 142a31d (2026-12-08).

The six patches, applied in order to 1.25 (from the repository root:
`git apply --directory=rust-lib/stb_vorbis rust-lib/stb_vorbis/patches/*.patch`):

| Patch | From | What it fixes |
|---|---|---|
| `0001-prep-huffman-invalid-bits.patch` | upstream e154e9c | Undefined behaviour in `prep_huffman` when the bit reader is already past the end (`valid_bits` negative). Found by upstream fuzzing. |
| `0002-zero-entry-codebooks.patch` | upstream 0eef9eb | A codebook with 0 entries is refused as a bad setup header. libvorbis never writes one and does not handle it. |
| `0003-residue-fixes.patch` | upstream 317255d | Residue decoding: a failed temporary allocation is checked, type-2 residue no longer allocates `channels` times too much, and a packet with more residue partitions than a limit is refused. Hostile files could ask for about 128k partitions. Prompted by oss-fuzz cases. |
| `0004-sparse-codebook-sentinel.patch` | upstream a641b1e | A sparse codebook with an empty sorted table left `sorted_values` NULL, and a failed decode then read `sorted_values[-1]`: the SEGV in `decode_residue` of stb issue #2073. |
| `0005-residue-partition-limit.patch` | upstream 142a31d | Raises the limit from patch 0003 (1024 to 8192 partitions) so that no real file reaches it. |
| `0006-seek-asserts-are-errors.patch` | game_audio | Seven `assert`s on file data, in five places in the seek code, fail the seek instead. The module is built with asserts on, so a damaged file that was seeked into aborted the whole process. Found by `fuzz/`; the test is `vorbis_seeks_in_a_damaged_file`. |

Built with `STB_VORBIS_NO_COMMENTS` (defined in `../csrc/ga_ma.c`): stb_vorbis's own option to skip
the comment packet. miniaudio never reads the comments, and stb_vorbis read each one byte by byte
up to the length the file claims, into an allocation of that length: a 5 KB file took 1.3 GB and
seconds of work (test `huge_vorbis_comments_are_skipped`).

Not applied, because game_audio cannot reach it:
- stb issue #2076 (`vorbis_search_for_page_pushdata` and single-page buffers) is in the push API.
  miniaudio opens a file held in memory with `stb_vorbis_open_memory`, the pull API.
- The CVE fixes and the other bad-file fixes through 1.23, 1.24 and 1.25 are already in 1.25.
