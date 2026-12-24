//! game_audio: sound for the QML game players in Logos Basecamp.
//!
//! Basecamp ships without QtMultimedia, so a game page uploads its sounds here as mono PCM16
//! (base64 parts) and asks for them to play; this module mixes them on one playback device
//! (miniaudio: Core Audio on macOS, PulseAudio or ALSA on Linux, else a null device).
//!
//! Every argument is a string and every reply a JSON string; errors are `{"ok":false,"why":"…"}`.
//! Ids are `<client>:<name>` (client 1-16 of a-z 0-9 _ -, name 1-128 of A-Z a-z 0-9 : _ . -).
//! Nothing here panics across the module boundary: each call runs under `catch_unwind`.

use std::panic::{catch_unwind, AssertUnwindSafe};

mod b64;
mod device;
mod engine;
mod ids;
mod mixer;

use engine::{Engine, Mode};

/// The module's methods (the LIDL contract is derived from this trait; the doc comments become
/// the method descriptions).
#[allow(non_snake_case)]
pub trait GameAudioModule: Send + 'static {
    /// Module version, the audio backend in use (coreaudio, alsa, pulseaudio or null) and the device rate: {"version","backend","rate"}.
    fn version(&mut self) -> String;
    /// Starts uploading a sound: id "<client>:<name>", rate "8000"-"48000" (mono PCM16). Replaces an existing id and stops what played it. {"ok":true}
    fn begin(&mut self, id: String, rate: String) -> String;
    /// Adds a base64 part of little-endian PCM16 (at most 262144 characters) to a begun sound. {"ok":true,"samples":"<total so far>"}
    fn append(&mut self, id: String, part: String) -> String;
    /// Finishes an upload; only an ended sound can play. {"ok":true,"samples":"N"}
    fn end(&mut self, id: String) -> String;
    /// Plays a sound as an effect, gain "0"-"1". At most 8 effects at once; a 9th replaces the oldest. {"ok":true}
    fn play(&mut self, id: String, gain: String) -> String;
    /// Plays a sound as its client's song, looping "1" or once "0"; replaces that client's song. {"ok":true}
    fn song(&mut self, id: String, looping: String) -> String;
    /// Stops the client's song. {"ok":true}
    fn stopSong(&mut self, client: String) -> String;
    /// Sets the client's master gain, "0"-"1". {"ok":true}
    fn volume(&mut self, client: String, level: String) -> String;
    /// Keep-alive: a client that sends no alive, play or song for 3 s has its song stopped. {"ok":true}
    fn alive(&mut self, client: String) -> String;
    /// Stops the client's song and effects. {"ok":true}
    fn stopAll(&mut self, client: String) -> String;
    /// Stops and frees every sound of the client. {"ok":true,"freed":"<samples>"}
    fn unload(&mut self, client: String) -> String;
    /// {"backend","voices","loadedSamples","clients":[...],"frames"}: voices playing (effects and songs), samples loaded, clients with sounds or settings, device frames processed so far.
    fn status(&mut self) -> String;
    fn on_context_ready(&mut self, _ctx: &RustModuleContext) {}
}

/// snake_case names for the generated dispatcher, which calls `imp.stop_song(..)` while the
/// contract keeps the trait's camelCase names. (Not the contract trait, so the LIDL ignores it.)
#[allow(dead_code)]
pub trait GameAudioSnakeAliases {
    fn stop_song(&mut self, client: String) -> String;
    fn stop_all(&mut self, client: String) -> String;
}

impl<T: GameAudioModule + ?Sized> GameAudioSnakeAliases for T {
    fn stop_song(&mut self, client: String) -> String {
        self.stopSong(client)
    }
    fn stop_all(&mut self, client: String) -> String {
        self.stopAll(client)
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
    fn stopSong(&mut self, client: String) -> String {
        self.call(|e| e.stop_song(&client))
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

    /// The Browser's calls, as strings in and JSON strings out.
    #[test]
    fn through_the_trait() {
        let mut m = silent();
        let v = parse(m.version());
        assert_eq!(v, json!({"version": "0.1.0", "backend": "null", "rate": "48000"}));
        assert_eq!(parse(m.volume("lnsb".into(), "0.5".into())), json!({"ok": true}));
        assert_eq!(parse(m.stopAll("lnsb".into())), json!({"ok": true}));
        let samples: Vec<u8> = (0..22050i32).flat_map(|i| (((i % 50) * 400 - 10000) as i16).to_le_bytes()).collect();
        let part = b64::encode(&samples);
        assert_eq!(parse(m.begin("lnsb:fx.1.sfx_jump".into(), "22050".into())), json!({"ok": true}));
        assert_eq!(parse(m.append("lnsb:fx.1.sfx_jump".into(), part)), json!({"ok": true, "samples": "22050"}));
        assert_eq!(parse(m.end("lnsb:fx.1.sfx_jump".into())), json!({"ok": true, "samples": "22050"}));
        assert_eq!(parse(m.play("lnsb:fx.1.sfx_jump".into(), "0.35".into())), json!({"ok": true}));
        assert_eq!(parse(m.song("lnsb:fx.1.sfx_jump".into(), "1".into())), json!({"ok": true}));
        assert_eq!(parse(m.alive("lnsb".into())), json!({"ok": true}));
        let st = parse(m.status());
        assert_eq!(st["voices"], "2");
        assert_eq!(st["loadedSamples"], "22050");
        assert_eq!(st["clients"], json!(["lnsb"]));
        assert_eq!(parse(m.stopSong("lnsb".into())), json!({"ok": true}));
        assert_eq!(parse(m.unload("lnsb".into())), json!({"ok": true, "freed": "22050"}));
        assert_eq!(parse(m.play("bad".into(), "1".into())), json!({"ok": false, "why": "bad id"}));
        // the snake_case names the generated dispatcher calls
        assert_eq!(parse(GameAudioSnakeAliases::stop_song(&mut m, "lnsb".into())), json!({"ok": true}));
        assert_eq!(parse(GameAudioSnakeAliases::stop_all(&mut m, "X".into()))["why"], "bad client");
    }

    /// Odd input of every kind gets a JSON answer, never a panic.
    #[test]
    fn hostile_input() {
        let mut m = silent();
        let long = "a".repeat(100_000);
        let odd = [
            "", ":", "::::", "\u{0}", "é:é", "lnsb:\u{202e}", "lnsb:x\n", long.as_str(), "lnsb:../../etc",
            "-1", "1e309", "NaN", "0x10", "99999999999999999999", "=", "====", "AAA=", "lnsb:fx", "22050",
        ];
        for a in odd {
            for b in odd {
                for reply in [
                    m.begin(a.into(), b.into()),
                    m.append(a.into(), b.into()),
                    m.end(a.into()),
                    m.play(a.into(), b.into()),
                    m.song(a.into(), b.into()),
                    m.stopSong(a.into()),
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
        assert_eq!(v["rate"], "48000");
        eprintln!("game_audio default backend here: {backend}");
    }
}
