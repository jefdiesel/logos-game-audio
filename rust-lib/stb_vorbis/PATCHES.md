# stb_vorbis: what is vendored here

`stb_vorbis.c` is upstream stb_vorbis 1.25 (nothings/stb commit 033efa1, 2026-11-19), plus every
later upstream change to the file as of 2026-12-25. Those changes are on stb's `dev` branch, not
yet in a release. The file now equals `stb_vorbis.c` at stb `dev` commit 142a31d (2026-12-08).

The five patches, applied in order (`git apply --directory=rust-lib/stb_vorbis patches/*.patch` on
1.25 from the repository root):

| Patch | Upstream commit | What it fixes |
|---|---|---|
| `0001-prep-huffman-invalid-bits.patch` | e154e9c | Undefined behaviour in `prep_huffman` when the bit reader is already past the end (`valid_bits` negative). Found by upstream fuzzing. |
| `0002-zero-entry-codebooks.patch` | 0eef9eb | A codebook with 0 entries is refused as a bad setup header. libvorbis never writes one and does not handle it. |
| `0003-residue-fixes.patch` | 317255d | Residue decoding: a failed temporary allocation is checked, type-2 residue no longer allocates `channels` times too much, and a packet with more residue partitions than a limit is refused. Hostile files could ask for about 128k partitions. Prompted by oss-fuzz cases. |
| `0004-sparse-codebook-sentinel.patch` | a641b1e | A sparse codebook with an empty sorted table left `sorted_values` NULL, and a failed decode then read `sorted_values[-1]`: the SEGV in `decode_residue` of stb issue #2073. |
| `0005-residue-partition-limit.patch` | 142a31d | Raises the limit from patch 0003 (1024 to 8192 partitions) so that no real file reaches it. |

Not applied, because game_audio cannot reach it:
- stb issue #2076 (`vorbis_search_for_page_pushdata` and single-page buffers) is in the push API.
  miniaudio opens a file held in memory with `stb_vorbis_open_memory`, the pull API.
- The CVE fixes and the other bad-file fixes through 1.23, 1.24 and 1.25 are already in 1.25.
