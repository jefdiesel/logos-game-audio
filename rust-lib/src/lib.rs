//! game_audio: sound for Basecamp apps (games, players, anything): Basecamp ships without
//! QtMultimedia, so an app uploads its sounds here and asks for them to play; this module mixes them on
//! one playback device at the output's native rate (miniaudio: Core Audio on macOS, PulseAudio or ALSA
//! on Linux, else a null device).
//!
//! Sounds come as PCM (s16, s24 or f32, mono or stereo, 8-192 kHz) or as files (WAV, FLAC, MP3, Ogg
//! Vorbis) decoded inside the module, both uploaded in base64 parts. Each client plays effects, one
//! song (keep-alive bound) and one track (pause, resume, seek, position).
//!
//! Every argument is a string and every reply a JSON string; errors are `{"ok":false,"why":"…"}`.
//! Ids are `<client>:<name>` (client 1-16 of a-z 0-9 _ -, name 1-128 of A-Z a-z 0-9 : _ . -).
//! Nothing here panics across the module boundary: each call runs under `catch_unwind`.

use std::panic::{catch_unwind, AssertUnwindSafe};

mod b64;
mod decode;
mod device;
mod engine;
mod ids;
mod mixer;
mod resample;

use engine::{Engine, Mode};

/// The module's methods (the LIDL contract is derived from this trait; the doc comments become
/// the method descriptions).
#[allow(non_snake_case)]
pub trait GameAudioModule: Send + 'static {
    /// Module version, the audio backend in use (coreaudio, alsa, pulseaudio or null), the device's native rate and the formats it takes: {"version","backend","rate","formats":[...]}.
    fn version(&mut self) -> String;
    /// Starts uploading a mono PCM16 sound: id "<client>:<name>", rate "8000"-"192000" (the same as begin2(id, rate, "1", "s16")). Replaces an existing id and stops what played it. {"ok":true}
    fn begin(&mut self, id: String, rate: String) -> String;
    /// Starts uploading a PCM sound: rate "8000"-"192000", channels "1" or "2", format "s16", "s24" (packed) or "f32", little-endian and interleaved. Replaces an existing id and stops what played it. {"ok":true}
    fn begin2(&mut self, id: String, rate: String, channels: String, format: String) -> String;
    /// Starts uploading a sound file (WAV, FLAC, MP3 or Ogg Vorbis; at most 256 MB, an MP3 at most 32 MB): append its bytes, then end(). Replaces an existing id and stops what played it. {"ok":true}
    fn beginFile(&mut self, id: String) -> String;
    /// Adds a base64 part (at most 262144 characters) to a begun sound: PCM samples {"ok":true,"samples":"<total so far>"}, or file bytes {"ok":true,"bytes":"<total so far>"}.
    fn append(&mut self, id: String, part: String) -> String;
    /// Finishes an upload; only an ended sound can play. PCM: {"ok":true,"samples":"N"}. A file: {"ok":true,"format","rate","channels","seconds","stream":"0"|"1"} (stream "1": longer than 30 s, decoded while it plays).
    fn end(&mut self, id: String) -> String;
    /// Plays a sound as an effect, gain "0"-"1". At most 8 effects per client at once; a 9th replaces the client's oldest. {"ok":true}
    fn play(&mut self, id: String, gain: String) -> String;
    /// Plays a sound as its client's song, looping "1" or once "0"; replaces that client's song. {"ok":true}
    fn song(&mut self, id: String, looping: String) -> String;
    /// Plays a sound on its client's track, looping "1" or once "0"; replaces that client's track. A track needs no keep-alive. {"ok":true}
    fn track(&mut self, id: String, looping: String) -> String;
    /// Stops the client's song. {"ok":true}
    fn stopSong(&mut self, client: String) -> String;
    /// Stops the client's track. {"ok":true}
    fn stopTrack(&mut self, client: String) -> String;
    /// Pauses the client's track. {"ok":true}
    fn pause(&mut self, client: String) -> String;
    /// Resumes the client's track (an ended track starts again). {"ok":true}
    fn resume(&mut self, client: String) -> String;
    /// Moves the client's track to "seconds" from its start (past the end: the end). {"ok":true,"seconds":"<where>"}
    fn seek(&mut self, client: String, seconds: String) -> String;
    /// Where the client's track is: {"ok":true,"id","seconds","duration","playing":"1"|"0"}.
    fn position(&mut self, client: String) -> String;
    /// Sets the client's master gain, "0"-"1". {"ok":true}
    fn volume(&mut self, client: String, level: String) -> String;
    /// Keep-alive: a client that sends no alive, play or song for 3 s has its song stopped. {"ok":true}
    fn alive(&mut self, client: String) -> String;
    /// Stops the client's effects, song and track. {"ok":true}
    fn stopAll(&mut self, client: String) -> String;
    /// Stops and frees every sound of the client. {"ok":true,"freed":"<samples>"}, plus "freedBytes" when it had files.
    fn unload(&mut self, client: String) -> String;
    /// {"backend","voices","loadedSamples","clients":[...],"frames","tracks","loadedBytes"}: voices playing (effects and songs), PCM samples in memory, clients with sounds or settings, device frames processed so far, tracks playing, file bytes in memory.
    fn status(&mut self) -> String;
    fn on_context_ready(&mut self, _ctx: &RustModuleContext) {}
}

/// snake_case names for the generated dispatcher, which calls `imp.stop_song(..)` while the
/// contract keeps the trait's camelCase names. (Not the contract trait, so the LIDL ignores it.)
#[allow(dead_code)]
pub trait GameAudioSnakeAliases {
    fn stop_song(&mut self, client: String) -> String;
    fn stop_all(&mut self, client: String) -> String;
    fn stop_track(&mut self, client: String) -> String;
    fn begin_file(&mut self, id: String) -> String;
}

impl<T: GameAudioModule + ?Sized> GameAudioSnakeAliases for T {
    fn stop_song(&mut self, client: String) -> String {
        self.stopSong(client)
    }
    fn stop_all(&mut self, client: String) -> String {
        self.stopAll(client)
    }
    fn stop_track(&mut self, client: String) -> String {
        self.stopTrack(client)
    }
    fn begin_file(&mut self, id: String) -> String {
        self.beginFile(id)
    }
}

#[cfg(not(test))]
include!(concat!(env!("CARGO_MANIFEST_DIR"), "/generated/provider_gen.rs"));

#[cfg(test)]
pub struct RustModuleContext;

/// The module: the engine opens the device on the first call.
pub struct GameAudio {
    engine: Option<Engine>,
    flags: i32,
}

impl Default for GameAudio {
    fn default() -> GameAudio {
        GameAudio { engine: None, flags: 0 }
    }
}

impl GameAudio {
    fn call(&mut self, f: impl FnOnce(&mut Engine) -> serde_json::Value) -> String {
        let flags = self.flags;
        let engine = &mut self.engine;
        let reply = catch_unwind(AssertUnwindSafe(move || {
            let e = engine.get_or_insert_with(|| Engine::new(Mode::Device(flags)));
            f(e)
        }));
        match reply {
            Ok(v) => v.to_string(),
            Err(_) => serde_json::json!({ "ok": false, "why": "internal error" }).to_string(),
        }
    }
}

#[allow(non_snake_case)]
impl GameAudioModule for GameAudio {
    fn version(&mut self) -> String {
        self.call(|e| e.version())
    }
    fn begin(&mut self, id: String, rate: String) -> String {
        self.call(|e| e.begin(&id, &rate))
    }
    fn begin2(&mut self, id: String, rate: String, channels: String, format: String) -> String {
        self.call(|e| e.begin2(&id, &rate, &channels, &format))
    }
    fn beginFile(&mut self, id: String) -> String {
        self.call(|e| e.begin_file(&id))
    }
    fn append(&mut self, id: String, part: String) -> String {
        self.call(|e| e.append(&id, &part))
    }
    fn end(&mut self, id: String) -> String {
        self.call(|e| e.end(&id))
    }
    fn play(&mut self, id: String, gain: String) -> String {
        self.call(|e| e.play(&id, &gain))
    }
    fn song(&mut self, id: String, looping: String) -> String {
        self.call(|e| e.song(&id, &looping))
    }
    fn track(&mut self, id: String, looping: String) -> String {
        self.call(|e| e.track(&id, &looping))
    }
    fn stopSong(&mut self, client: String) -> String {
        self.call(|e| e.stop_song(&client))
    }
    fn stopTrack(&mut self, client: String) -> String {
        self.call(|e| e.stop_track(&client))
    }
    fn pause(&mut self, client: String) -> String {
        self.call(|e| e.pause(&client))
    }
    fn resume(&mut self, client: String) -> String {
        self.call(|e| e.resume(&client))
    }
    fn seek(&mut self, client: String, seconds: String) -> String {
        self.call(|e| e.seek(&client, &seconds))
    }
    fn position(&mut self, client: String) -> String {
        self.call(|e| e.position(&client))
    }
    fn volume(&mut self, client: String, level: String) -> String {
        self.call(|e| e.volume(&client, &level))
    }
    fn alive(&mut self, client: String) -> String {
        self.call(|e| e.alive(&client))
    }
    fn stopAll(&mut self, client: String) -> String {
        self.call(|e| e.stop_all(&client))
    }
    fn unload(&mut self, client: String) -> String {
        self.call(|e| e.unload(&client))
    }
    fn status(&mut self) -> String {
        self.call(|e| e.status())
    }
}

#[cfg(not(test))]
#[no_mangle]
pub extern "Rust" fn logos_module_install() {
    install::<GameAudio>();
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn parse(reply: String) -> Value {
        serde_json::from_str(&reply).expect("a JSON reply")
    }

    fn silent() -> GameAudio {
        GameAudio { engine: None, flags: device::SKIP_REAL }
    }

    /// The LNS Browser's 0.1 calls, as strings in and JSON strings out: every reply exactly as 0.1
    /// gave it (version() only gains "formats").
    #[test]
    fn browser_pattern_unchanged() {
        let mut m = silent();
        let v = parse(m.version());
        assert_eq!(
            v,
            json!({"version": "0.2.0", "backend": "null", "rate": "48000",
                   "formats": ["s16", "s24", "f32", "wav", "flac", "mp3", "vorbis"]})
        );
        assert_eq!(m.volume("lnsb".into(), "0.5".into()), r#"{"ok":true}"#);
        assert_eq!(m.stopAll("lnsb".into()), r#"{"ok":true}"#);
        let samples: Vec<u8> = (0..22050i32).flat_map(|i| (((i % 50) * 400 - 10000) as i16).to_le_bytes()).collect();
        let part = b64::encode(&samples);
        assert_eq!(m.begin("lnsb:fx.1.sfx_jump".into(), "22050".into()), r#"{"ok":true}"#);
        assert_eq!(m.append("lnsb:fx.1.sfx_jump".into(), part.clone()), r#"{"ok":true,"samples":"22050"}"#);
        assert_eq!(m.end("lnsb:fx.1.sfx_jump".into()), r#"{"ok":true,"samples":"22050"}"#);
        assert_eq!(m.play("lnsb:fx.1.sfx_jump".into(), "0.35".into()), r#"{"ok":true}"#);
        assert_eq!(m.begin("lnsb:song.0".into(), "22050".into()), r#"{"ok":true}"#);
        assert_eq!(m.append("lnsb:song.0".into(), part), r#"{"ok":true,"samples":"22050"}"#);
        assert_eq!(m.end("lnsb:song.0".into()), r#"{"ok":true,"samples":"22050"}"#);
        assert_eq!(m.song("lnsb:song.0".into(), "1".into()), r#"{"ok":true}"#);
        assert_eq!(m.alive("lnsb".into()), r#"{"ok":true}"#);
        let st = parse(m.status());
        assert_eq!(st["voices"], "2");
        assert_eq!(st["loadedSamples"], "44100");
        assert_eq!(st["clients"], json!(["lnsb"]));
        assert_eq!(st["tracks"], "0");
        assert_eq!(m.stopSong("lnsb".into()), r#"{"ok":true}"#);
        // serde_json writes keys in sorted order, as 0.1 did
        assert_eq!(m.unload("lnsb".into()), r#"{"freed":"44100","ok":true}"#);
        assert_eq!(m.play("bad".into(), "1".into()), r#"{"ok":false,"why":"bad id"}"#);
        // the snake_case names the generated dispatcher calls
        assert_eq!(parse(GameAudioSnakeAliases::stop_song(&mut m, "lnsb".into())), json!({"ok": true}));
        assert_eq!(parse(GameAudioSnakeAliases::stop_all(&mut m, "X".into()))["why"], "bad client");
        assert_eq!(parse(GameAudioSnakeAliases::stop_track(&mut m, "lnsb".into())), json!({"ok": true}));
        assert_eq!(parse(GameAudioSnakeAliases::begin_file(&mut m, "lnsb:f".into())), json!({"ok": true}));
    }

    /// The new calls through the trait: a stereo f32 track, paused, moved and watched.
    #[test]
    fn track_through_the_trait() {
        let mut m = silent();
        let frames: Vec<u8> = (0..96000).flat_map(|i| ((i as f32 / 96000.0) - 0.5).to_le_bytes()).collect();
        assert_eq!(m.begin2("mp:t".into(), "48000".into(), "2".into(), "f32".into()), r#"{"ok":true}"#);
        for part in frames.chunks(196_608) {
            assert_eq!(parse(m.append("mp:t".into(), b64::encode(part)))["ok"], true);
        }
        assert_eq!(m.end("mp:t".into()), r#"{"ok":true,"samples":"96000"}"#);
        assert_eq!(m.track("mp:t".into(), "0".into()), r#"{"ok":true}"#);
        assert_eq!(m.pause("mp".into()), r#"{"ok":true}"#);
        assert_eq!(m.seek("mp".into(), "0.5".into()), r#"{"ok":true,"seconds":"0.500"}"#);
        assert_eq!(
            parse(m.position("mp".into())),
            json!({"ok": true, "id": "mp:t", "seconds": "0.500", "duration": "1.000", "playing": "0"})
        );
        assert_eq!(m.resume("mp".into()), r#"{"ok":true}"#);
        assert_eq!(parse(m.position("mp".into()))["playing"], "1");
        assert_eq!(parse(m.status())["tracks"], "1");
        assert_eq!(m.stopTrack("mp".into()), r#"{"ok":true}"#);
        assert_eq!(m.position("mp".into()), r#"{"ok":false,"why":"no track"}"#);
    }

    /// Odd input of every kind gets a JSON answer, never a panic.
    #[test]
    fn hostile_input() {
        let mut m = silent();
        let long = "a".repeat(100_000);
        let odd = [
            "", ":", "::::", "\u{0}", "é:é", "lnsb:\u{202e}", "lnsb:x\n", long.as_str(), "lnsb:../../etc",
            "-1", "1e309", "NaN", "0x10", "99999999999999999999", "=", "====", "AAA=", "lnsb:fx", "22050", "lnsb",
            "1", "2", "s16", "f32", "0.5", "1e3", "inf",
        ];
        for a in odd {
            for b in odd {
                for reply in [
                    m.begin(a.into(), b.into()),
                    m.begin2(a.into(), b.into(), b.into(), a.into()),
                    m.begin2(a.into(), "44100".into(), b.into(), b.into()),
                    m.beginFile(a.into()),
                    m.append(a.into(), b.into()),
                    m.end(a.into()),
                    m.play(a.into(), b.into()),
                    m.song(a.into(), b.into()),
                    m.track(a.into(), b.into()),
                    m.stopSong(a.into()),
                    m.stopTrack(a.into()),
                    m.pause(a.into()),
                    m.resume(a.into()),
                    m.seek(a.into(), b.into()),
                    m.position(a.into()),
                    m.volume(a.into(), b.into()),
                    m.alive(a.into()),
                    m.stopAll(a.into()),
                    m.unload(a.into()),
                ] {
                    let v = parse(reply);
                    assert!(v["ok"].is_boolean(), "{v}");
                }
            }
        }
        let st = parse(m.status());
        assert!(st["voices"].is_string());
    }

    /// The default module opens this machine's real device (or falls back) and answers.
    #[test]
    fn default_device() {
        let mut m = GameAudio::default();
        let v = parse(m.version());
        let backend = v["backend"].as_str().unwrap().to_string();
        assert!(["coreaudio", "pulseaudio", "alsa", "null"].contains(&backend.as_str()), "{v}");
        let rate: u32 = v["rate"].as_str().unwrap().parse().unwrap();
        assert!((8000..=384_000).contains(&rate), "{v}");
        eprintln!("game_audio default backend here: {backend} at {rate} Hz");
    }
}
