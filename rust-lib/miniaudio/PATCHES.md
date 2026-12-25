# miniaudio: what is vendored here

`miniaudio.h` is the miniaudio 0.11.26 release (the single-file amalgamation, which carries dr_wav
0.14.6, dr_flac 0.13.4 and dr_mp3 0.7.4 under `ma_dr_` names). miniaudio has no later fixes as of
2026-12-25. Two later fixes from upstream dr_libs (mackron/dr_libs) are ported by hand, each marked
in the file with a `game_audio:` comment:

| Where | dr_libs commit | What it fixes |
|---|---|---|
| dr_flac, `ma_dr_flac__seek_to_pcm_frame__binary_search_internal` | 84f04159 | The binary-search seek divided by zero when the frame it lands on starts at PCM frame 0, and turned the infinity into an integer (undefined behaviour). It now bisects the byte range instead. Found again by `fuzz/`; the test is `flac_seek_without_a_ratio` (UBSan only, see `fuzz/README.md`). |
| dr_wav, `ma_dr_wav_init__internal` | e586ef3b | The sample count in a RIFF or RF64 `fact` or `ds64` chunk is used for compressed formats only. A PCM file's count comes from its data size, so a file cannot claim more samples than it holds. |

Not ported: later dr_libs fixes in parts game_audio does not use, or where the fuzzing found no
problem (WAV, FLAC and MP3, with ID3v1, ID3v2, APE, LIST, `fact` and `smpl` seeds):
- dr_flac 09e1d687 (byte-swap helpers shifting a promoted `int`).
- dr_mp3 a4b6cb6d and 8af97d1f (APE and ID3 tag offsets), and c2d31fed, 5718b263 and fd13605a
  (minimp3 updates).
- dr_wav e381981a (files whose data chunk size is 0xFFFFFFFF), ebfea72a (metadata: miniaudio's
  decoder does not ask dr_wav for metadata), and 0901cdc5 and 3a3e120a (big-endian Wave64 and s24
  conversion on big-endian machines; the module runs on little-endian ones).
