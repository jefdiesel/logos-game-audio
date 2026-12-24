# logos-game-audio

`game_audio`, a Logos Basecamp core module that plays sound for QML game pages. Basecamp ships
without QtMultimedia, so a game uploads its sounds to this module as mono PCM16 and asks for them
to play. The module mixes them on one playback device through [miniaudio](https://miniaud.io):
Core Audio on macOS, PulseAudio or ALSA on Linux, and miniaudio's null device when there is no
sound card.

## Calls

Every argument is a string and every reply is a JSON string. Errors look like
`{"ok":false,"why":"…"}`; no call crashes the module.

Ids are `<client>:<name>`. The client is 1-16 of `a-z 0-9 _ -` and the name is 1-128 of
`A-Z a-z 0-9 : _ . -`. A bad id gets `{"ok":false,"why":"bad id"}`.

| Call | Reply |
|---|---|
| `version()` | `{"version":"0.1.0","backend":"coreaudio"\|"alsa"\|"pulseaudio"\|"null","rate":"48000"}` |
| `begin(id, rate)` | `{"ok":true}`: starts an upload; rate `"8000"`-`"48000"`. It replaces an existing id and stops anything playing that id. |
| `append(id, partBase64)` | `{"ok":true,"samples":"<total so far>"}`: little-endian PCM16, at most 262144 base64 characters a part |
| `end(id)` | `{"ok":true,"samples":"N"}`: only an ended sound can play |
| `play(id, gain)` | `{"ok":true}`: an effect, gain `"0"`-`"1"`. At most 8 effects play at once; a 9th replaces the oldest. |
| `song(id, loop)` | `{"ok":true}`: loop `"1"` or `"0"`. Each client has one song; a new one replaces it. |
| `stopSong(client)` | `{"ok":true}` |
| `volume(client, v)` | `{"ok":true}`: the client's master gain, `"0"`-`"1"` |
| `alive(client)` | `{"ok":true}`: keep-alive. A client that sends no `alive`, `play` or `song` for 3 s has its song stopped. |
| `stopAll(client)` | `{"ok":true}`: stops the client's song and effects |
| `unload(client)` | `{"ok":true,"freed":"<samples>"}`: stops and frees every id of the client |
| `status()` | `{"backend":"…","voices":"n","loadedSamples":"n","clients":["…"],"frames":"n"}` |

In `status()`:
- `voices` counts the effects and songs that are playing.
- `clients` lists the clients that have sounds or settings.
- `frames` counts the device frames processed so far, which shows that the device callback runs.

From QML: `logos.callModuleAsync("game_audio", "play", ["mygame:jump", "0.8"], function(reply) { … })`.

## Limits and rules

- **Memory:** 16M samples (16 × 2^20) can be loaded in all. A sound lasts at most 48 s at its own rate.
- **Uploads:** a part may end in the middle of a sample; the leftover byte waits for the next part.
  `end()` refuses an odd total byte count.
- **Mixing:** each sound is resampled linearly to the device rate (48 kHz). The voices are summed with
  their gains and clipped to ±1.
- **The device:**
  - It opens on the first call and starts when something plays.
  - It stops after 10 s with nothing playing, because a running stream keeps a Mac from idle sleep.
  - If no real device opens, the null backend takes its place; if that fails too, a timer thread does.
    Every call still works either way.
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

## Third-party code

`rust-lib/miniaudio/miniaudio.h` is miniaudio 0.11.26 by David Reid, under public domain
(Unlicense) or MIT-0, your choice; see `rust-lib/miniaudio/LICENSE`. The module builds only its
device layer and keeps its run-time linking, so the system audio libraries are opened when the
device opens and none are linked at build time.
