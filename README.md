# logos-game-audio

`game_audio` is a Logos Basecamp core module that plays sound for any Basecamp app: game pages,
music players, the LNS Browser. Basecamp ships without QtMultimedia, so an app uploads its sound to
this module and asks for it to play. The upload is raw PCM or a WAV, FLAC, MP3 or Ogg Vorbis file.
The module mixes everything on one playback device through [miniaudio](https://miniaud.io):
Core Audio on macOS, PulseAudio or ALSA on Linux, and miniaudio's null device when there is no
sound card. The device runs at the system's own rate, and a windowed-sinc resampler converts each
sound whose rate differs.

## Calls

Every argument is a string and every reply is a JSON string. An error looks like
`{"ok":false,"why":"…"}`; no call crashes the module.

Ids are `<client>:<name>`:
- The client is 1-16 characters of `a-z 0-9 _ -`.
- The name is 1-128 characters of `A-Z a-z 0-9 : _ . -`.
- A bad id gets `{"ok":false,"why":"bad id"}`.

Each client has:
- up to 8 **effects** (`play`)
- one **song** (`song`): kept alive by `alive`
- one **track** (`track`): pausable and seekable, needs no `alive`
- one **volume**, which applies to all three.

### Uploading

| Call | Reply |
|---|---|
| `begin(id, rate)` | `{"ok":true}`: starts a mono PCM16 upload, rate `"8000"`-`"192000"`. Same as `begin2(id, rate, "1", "s16")`. |
| `begin2(id, rate, channels, format)` | `{"ok":true}`: starts a PCM upload. channels `"1"` or `"2"` (interleaved). format `"s16"`, `"s24"` (3 bytes, packed) or `"f32"`, all little-endian. |
| `beginFile(id)` | `{"ok":true}`: starts a file upload (WAV, FLAC, MP3 or Ogg Vorbis). |
| `append(id, partBase64)` | PCM: `{"ok":true,"samples":"<total so far>"}`. File: `{"ok":true,"bytes":"<total so far>"}`. At most 262144 base64 characters a part. |
| `end(id)` | PCM: `{"ok":true,"samples":"N"}`. File: see below. Only an ended sound can play. Calling `end` again gives the same reply. |

A `begin` call on an existing id replaces it and stops anything playing that id.

A PCM part may end in the middle of a sample; the leftover bytes wait for the next part. `end()`
refuses a PCM upload that stops in the middle of a sample or, in stereo, of a frame. `samples`
counts every sample, so a stereo second at 48 kHz is 96000.

For a file, `end()` reads the header and answers:

```json
{"ok":true,"format":"flac","rate":"44100","channels":"2","seconds":"180.000","stream":"1"}
```

- `format` is `wav`, `flac`, `mp3` or `vorbis`, found from the bytes (the file name plays no part).
- Opus, AAC, MP4/M4A, AIFF, CAF and WebM are refused with a `why` that says so.
- A file with more than 2 channels is mixed down to stereo.
- A file of 30 s or less is decoded into memory at `end()` (`"stream":"0"`). It then works like
  PCM: `play`, `song` and `track` all take it, and its compressed bytes are let go.
- A longer file keeps its compressed bytes and is decoded while it plays (`"stream":"1"`). Only
  `song` and `track` play it, and it has no length cap beyond the file size limit.
- A file whose header gives no length (a FLAC file written as a stream, for one) is measured at
  `end()` by decoding it, as far as 67108864 samples with all channels counted (11.6 minutes of
  48 kHz stereo). A longer one is refused: `the file's header gives no length, and it is too long
  to measure (at most N s for this file)`.

### Playing

| Call | Reply |
|---|---|
| `play(id, gain)` | `{"ok":true}`: an effect, gain `"0"`-`"1"`. A 9th effect of a client replaces its oldest. |
| `song(id, loop)` | `{"ok":true}`: loop `"1"` or `"0"`. A new song replaces the client's song. |
| `stopSong(client)` | `{"ok":true}` |
| `track(id, loop)` | `{"ok":true}`: plays on the client's track channel, apart from its song and effects. A new track replaces the old one. |
| `stopTrack(client)` | `{"ok":true}` |
| `pause(client)` | `{"ok":true}` or `"why":"no track"` |
| `resume(client)` | `{"ok":true}`: a track that played to its end starts again from the beginning. |
| `seek(client, seconds)` | `{"ok":true,"seconds":"12.500"}`: moves the track, decimal seconds `"0"` or more. Past the end it goes to the end. A paused track stays paused. |
| `position(client)` | `{"ok":true,"id":"…","seconds":"…","duration":"…","playing":"1"\|"0"}`: a looping track's position stays within its duration. A track that ended stays (at its duration, `"playing":"0"`) until it is replaced or stopped. |
| `volume(client, v)` | `{"ok":true}`: the client's master gain, `"0"`-`"1"`. |
| `alive(client)` | `{"ok":true}`: keep-alive. A client that sends no `alive`, `play` or `song` for 3 s has its song stopped. Tracks and effects are not affected. |
| `stopAll(client)` | `{"ok":true}`: stops the client's song, effects and track. |
| `unload(client)` | `{"ok":true,"freed":"<samples>"}`: stops and frees every id of the client. Adds `"freedBytes"` when file bytes were freed. |

### Information

| Call | Reply |
|---|---|
| `version()` | `{"version":"0.2.0","backend":"coreaudio"\|"alsa"\|"pulseaudio"\|"null","rate":"<device rate>","formats":["s16","s24","f32","wav","flac","mp3","vorbis"]}` |
| `status()` | `{"backend":"…","voices":"n","tracks":"n","loadedSamples":"n","loadedBytes":"n","clients":["…"],"frames":"n"}` |

In `status()`:
- `voices` counts the effects and songs that are playing.
- `tracks` counts the tracks that are playing (neither paused nor ended).
- `loadedSamples` counts the PCM samples held, and `loadedBytes` the compressed file bytes held.
- `clients` lists the clients that have sounds or settings.
- `frames` counts the device frames processed so far, which shows that the device callback runs.

JSON keys come out in sorted order, so compare parsed values rather than strings.

## Examples

Over Basecamp's IPC a reply arrives as a JSON string inside a JSON string, so parse it until it is
an object:

```js
function parse(r) {
    var v = r
    for (var i = 0; i < 2 && typeof v === "string"; i++) v = JSON.parse(v)
    return v
}
function call(m, args, cb) {
    logos.callModuleAsync("game_audio", m, args, function(r) { if (cb) cb(parse(r)) }, 60000)
}
```

An effect:

```js
call("begin", ["mygame:jump", "22050"])
// … call("append", ["mygame:jump", <base64 of little-endian PCM16>]) in parts, then end …
call("end", ["mygame:jump"], function(r) { call("play", ["mygame:jump", "0.8"]) })
```

A music file. A ui_qml app cannot read files with XMLHttpRequest (Basecamp's sandbox blocks
`file://` and the network), so the bytes come from another module, such as Storage, usually as
base64 already. Send the base64 in slices of 262144 characters:

```js
function uploadFile(id, b64, done) {            // b64: the whole .flac/.mp3/.ogg/.wav as base64
    var step = 262144                           // a multiple of 4, so each slice decodes alone
    call("beginFile", [id], function() {
        (function next(at) {
            if (at < b64.length) call("append", [id, b64.substring(at, at + step)], function() { next(at + step) })
            else call("end", [id], done)        // done(reply): {"ok":true,"format":"mp3",...}
        })(0)
    })
}

uploadFile("player:song1", b64, function(info) {
    if (info.ok) call("track", ["player:song1", "0"])
})
// later
call("pause", ["player"])
call("seek", ["player", "95.5"])
call("resume", ["player"])
call("position", ["player"], function(p) { console.log(p.seconds + " / " + p.duration) })
```

Stereo float PCM from a synthesizer: `begin2("synth:pad", "48000", "2", "f32")`, then append the
little-endian float32 frames (L, R, L, R …).

## Limits

| What | Limit | `why` when it is passed |
|---|---|---|
| A part | 262144 base64 characters | `part too big (at most 262144 base64 characters)` |
| PCM held, in all | 64M samples (64 × 2^20, 256 MB as float) | `too much loaded (67108864 samples in all)` |
| One PCM sound | 10 minutes at its own rate | `sound too long (at most 10 minutes at its rate)` |
| One file | 256 MB | `file too big (at most 268435456 bytes)` |
| One MP3 file | 32 MB | `MP3 files over 32 MB are refused` |
| File bytes held, in all | 512 MB | `too many file bytes loaded (536870912 in all)` |
| Rates | 8000-192000 Hz (PCM and files) | `bad rate (8000 to 192000)`, `unsupported rate …` |
| Effects | 8 a client, 64 in all | the oldest effect is replaced |
| Files streaming at once | 16 songs and tracks in all | `too many files playing (16 songs and tracks in all)` |

- A file of 30 s or less is held decoded, and counts against the PCM limit.
- `end()` takes time in proportion to the file. The slowest is a hostile MP3 made of tiny damaged
  free-format frames (dr_mp3 resets its decoder at each one): 256 MB of it held `end()` about 20 s,
  so an MP3 is refused past 32 MB, where the same file takes about 1.6 s. Other formats keep the
  256 MB limit. Measured on M4 Macs.
- Refusals change nothing: a part that would pass a limit is not added.
- `unload(client)` frees the client's share.

## How it plays

- **Device rate:** the device opens at the system's own rate, reported by `version()`. A sound
  at that rate is copied as it is, with no resampling.
- **Resampling:** any other sound goes through a Kaiser-windowed sinc resampler. It uses 32 zero
  crossings, 512 phases with linear blending, and a cutoff at 94% of the lower Nyquist frequency.
  Measured with the unit tests, a 1 kHz tone at 22050 Hz played on a 48 kHz device has all its
  images at -117.9 dB or below and everything other than the tone at -114.7 dB. The same test with linear
  interpolation (0.1) gives -53 dB and -50 dB.
- **Mixing:** the voices are summed with their gains and clipped to ±1. Mono sounds play on both
  sides.
- **Streaming:** a streamed file decodes in the audio callback, from a window of 16384 frames.
  `seek` holds the decoder for a moment, and the callback plays that track silent meanwhile.
- **The device:**
  - It opens on the first call and starts when something plays.
  - It stops after 10 s with nothing playing, because a running stream keeps a Mac from idle sleep.
  - If no real device opens, the null backend takes its place; if that fails too, a timer thread
    does. Every call still works either way.
- **The audio callback** never waits: if the mixer is busy, that buffer is silent.

## Build

```sh
nix build '.#lgx-portable'
```

To run the tests, link the Logos Rust SDK source as `logos-rust-sdk-src` next to `rust-lib/`
(the module builder does the same), then run:

```sh
cargo test --manifest-path rust-lib/Cargo.toml
```

The test files in `rust-lib/testdata/` are short synthetic tones made with ffmpeg, and four damaged
files from the fuzz harness. The tests print the resampler measurements (`-- --nocapture`).

`fuzz/` holds a fuzz harness for the decoders and the upload calls, with AddressSanitizer and
UBSan on the C side; see `fuzz/README.md`.

## Third-party code

- `rust-lib/miniaudio/miniaudio.h` is miniaudio 0.11.26 by David Reid, under public domain
  (Unlicense) or MIT-0, your choice; see `rust-lib/miniaudio/LICENSE`.
  - Two later fixes from upstream dr_libs are ported into it (a FLAC seek and RF64 sample
    counts); see `rust-lib/miniaudio/PATCHES.md`.
  - The module builds its device layer and its WAV, FLAC and MP3 decoders (dr_wav, dr_flac,
    dr_mp3), with no engine, resource manager or encoders.
  - It keeps miniaudio's run-time linking: the system audio libraries are opened when the device
    opens, and none are linked at build time.
- `rust-lib/stb_vorbis/stb_vorbis.c` is stb_vorbis 1.25 by Sean Barrett, under MIT or public
  domain (Unlicense), your choice; see `rust-lib/stb_vorbis/LICENSE`. miniaudio uses it to decode
  Ogg Vorbis.
  - It has the five later upstream fixes from stb's `dev` branch, and one of the module's own
    (seek checks); it is built without reading Vorbis comments. See
    `rust-lib/stb_vorbis/PATCHES.md`.
- None of their symbols are exported from the module.
