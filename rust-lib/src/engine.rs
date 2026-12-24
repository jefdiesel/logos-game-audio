//! The API behind the module's methods: the sound table (uploads), limits, and the calls that
//! start and stop voices. Every reply is a JSON object; errors are `{"ok":false,"why":"…"}`.
//!
//! Uploads are decoded and appended here, outside the mixer lock; a sound becomes an immutable
//! `Arc<[i16]>` at end(), and only then can it play.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value};

use crate::b64;
use crate::device::{lock, Backend, Clock, Output, Shared, DEVICE_RATE};
use crate::ids::{parse_id, valid_client};
use crate::mixer::Voice;

pub const VERSION: &str = "0.1.0";
/// A part of an upload, in base64 characters.
pub const MAX_PART_CHARS: usize = 262_144;
/// Samples loaded in all, across every client (16M = 16 x 2^20).
pub const MAX_LOADED: usize = 16 * 1024 * 1024;
/// One sound lasts at most this long at its own rate.
pub const MAX_SECONDS: usize = 48;
pub const MIN_RATE: u32 = 8000;
pub const MAX_RATE: u32 = 48000;

enum Data {
    /// Being uploaded; `odd` holds a byte whose partner is in the next part.
    Building { pcm: Vec<i16>, odd: Option<u8> },
    Ended(Arc<[i16]>),
}

struct Sound {
    rate: u32,
    data: Data,
}

impl Sound {
    fn samples(&self) -> usize {
        match &self.data {
            Data::Building { pcm, .. } => pcm.len(),
            Data::Ended(pcm) => pcm.len(),
        }
    }
}

/// How the engine reaches a device.
pub enum Mode {
    /// The real device, falling back to null, then to no-device mode (`flags` 0 in the module;
    /// the tests skip the real backends with `device::SKIP_REAL`).
    Device(i32),
    /// No device and no threads: the tests drive the mixer by hand.
    #[allow(dead_code)]
    Detached,
}

pub struct Engine {
    shared: Arc<Shared>,
    output: Option<Output>,
    sounds: HashMap<String, Sound>,
    loaded: usize,
}

fn fail(why: &str) -> Value {
    json!({ "ok": false, "why": why })
}

fn ok() -> Value {
    json!({ "ok": true })
}

/// A rate: plain digits, 8000-48000.
fn parse_rate(s: &str) -> Option<u32> {
    if s.is_empty() || s.len() > 5 || !s.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    s.parse::<u32>().ok().filter(|r| (MIN_RATE..=MAX_RATE).contains(r))
}

/// A gain or volume: a decimal number from 0 to 1.
fn parse_unit(s: &str) -> Option<f32> {
    if s.is_empty() || s.len() > 32 || !s.bytes().all(|c| c.is_ascii_digit() || c == b'.') {
        return None;
    }
    s.parse::<f32>().ok().filter(|g| g.is_finite() && (0.0..=1.0).contains(g))
}

impl Engine {
    pub fn new(mode: Mode) -> Engine {
        Engine::with_clock(mode, Clock::Real(Instant::now()))
    }

    pub fn with_clock(mode: Mode, clock: Clock) -> Engine {
        let shared = Arc::new(Shared::new(clock));
        let output = match mode {
            Mode::Device(flags) => Some(Output::open(&shared, flags)),
            Mode::Detached => None,
        };
        Engine { shared, output, sounds: HashMap::new(), loaded: 0 }
    }

    fn now(&self) -> u64 {
        self.shared.clock.now_ms()
    }

    fn backend(&self) -> Backend {
        self.output.as_ref().map_or(Backend::Null, |o| o.backend())
    }

    fn rate(&self) -> u32 {
        self.output.as_ref().map_or(DEVICE_RATE, |o| o.rate())
    }

    /// Keep-alive expiry and dropping finished voices, on every call (the housekeeping thread
    /// does it too while a device is open).
    fn tick(&self) {
        let now = self.now();
        lock(&self.shared.mixer).tick(now);
    }

    fn wake(&self) {
        if let Some(o) = &self.output {
            o.wake(&self.shared);
        }
    }

    pub fn version(&mut self) -> Value {
        json!({ "version": VERSION, "backend": self.backend().name(), "rate": self.rate().to_string() })
    }

    pub fn begin(&mut self, id: &str, rate: &str) -> Value {
        self.tick();
        if parse_id(id).is_none() {
            return fail("bad id");
        }
        let Some(rate) = parse_rate(rate) else { return fail("bad rate (8000 to 48000)") };
        if let Some(old) = self.sounds.remove(id) {
            self.loaded -= old.samples();
            // Whatever played the old sound stops with it (it is dropped here, not in the callback).
            lock(&self.shared.mixer).stop_id(id);
        }
        self.sounds.insert(id.to_string(), Sound { rate, data: Data::Building { pcm: Vec::new(), odd: None } });
        ok()
    }

    pub fn append(&mut self, id: &str, part: &str) -> Value {
        if parse_id(id).is_none() {
            return fail("bad id");
        }
        if part.len() > MAX_PART_CHARS {
            return fail("part too big (at most 262144 base64 characters)");
        }
        let Some(sound) = self.sounds.get_mut(id) else { return fail("no such sound (begin it first)") };
        let rate = sound.rate as usize;
        let Data::Building { pcm, odd } = &mut sound.data else { return fail("sound already ended") };
        let bytes = match b64::decode(part) {
            Ok(b) => b,
            Err(why) => return fail(why),
        };
        let total_bytes = bytes.len() + odd.is_some() as usize;
        let new = total_bytes / 2;
        if pcm.len() + new > MAX_SECONDS * rate {
            return fail("sound too long (at most 48 s at its rate)");
        }
        if self.loaded + new > MAX_LOADED {
            return fail("too much loaded (16777216 samples in all)");
        }
        pcm.reserve(new);
        let mut it = bytes.iter().copied();
        if let Some(lo) = odd.take() {
            match it.next() {
                Some(hi) => pcm.push(i16::from_le_bytes([lo, hi])),
                None => *odd = Some(lo),
            }
        }
        loop {
            match (it.next(), it.next()) {
                (Some(lo), Some(hi)) => pcm.push(i16::from_le_bytes([lo, hi])),
                (Some(lo), None) => {
                    *odd = Some(lo);
                    break;
                }
                _ => break,
            }
        }
        self.loaded += new;
        json!({ "ok": true, "samples": pcm.len().to_string() })
    }

    pub fn end(&mut self, id: &str) -> Value {
        if parse_id(id).is_none() {
            return fail("bad id");
        }
        let Some(sound) = self.sounds.get_mut(id) else { return fail("no such sound (begin it first)") };
        match &mut sound.data {
            Data::Ended(pcm) => json!({ "ok": true, "samples": pcm.len().to_string() }),
            Data::Building { odd: Some(_), .. } => fail("odd number of bytes (PCM16 has 2 bytes a sample)"),
            Data::Building { pcm, .. } => {
                let pcm: Arc<[i16]> = Arc::from(std::mem::take(pcm).into_boxed_slice());
                let n = pcm.len();
                sound.data = Data::Ended(pcm);
                json!({ "ok": true, "samples": n.to_string() })
            }
        }
    }

    /// The ended sound behind an id, for a new voice.
    fn ended(&self, id: &str) -> Result<(Arc<[i16]>, u32), Value> {
        match self.sounds.get(id) {
            None => Err(fail("no such sound")),
            Some(Sound { data: Data::Building { .. }, .. }) => Err(fail("sound not ended")),
            Some(Sound { data: Data::Ended(pcm), rate }) => Ok((Arc::clone(pcm), *rate)),
        }
    }

    pub fn play(&mut self, id: &str, gain: &str) -> Value {
        self.tick();
        let Some((client, _)) = parse_id(id) else { return fail("bad id") };
        let Some(gain) = parse_unit(gain) else { return fail("bad gain (0 to 1)") };
        let (pcm, rate) = match self.ended(id) {
            Ok(s) => s,
            Err(e) => return e,
        };
        let now = self.now();
        let voice = Voice::new(id, client, pcm, rate, self.rate(), gain, false);
        lock(&self.shared.mixer).play(voice, now);
        self.wake();
        ok()
    }

    pub fn song(&mut self, id: &str, looping: &str) -> Value {
        self.tick();
        let Some((client, _)) = parse_id(id) else { return fail("bad id") };
        let looping = match looping {
            "1" => true,
            "0" => false,
            _ => return fail("bad loop (1 or 0)"),
        };
        let (pcm, rate) = match self.ended(id) {
            Ok(s) => s,
            Err(e) => return e,
        };
        let now = self.now();
        let voice = Voice::new(id, client, pcm, rate, self.rate(), 1.0, looping);
        lock(&self.shared.mixer).song(voice, now);
        self.wake();
        ok()
    }

    pub fn stop_song(&mut self, client: &str) -> Value {
        if !valid_client(client) {
            return fail("bad client");
        }
        lock(&self.shared.mixer).stop_song(client);
        self.tick();
        ok()
    }

    pub fn volume(&mut self, client: &str, v: &str) -> Value {
        if !valid_client(client) {
            return fail("bad client");
        }
        let Some(v) = parse_unit(v) else { return fail("bad volume (0 to 1)") };
        let now = self.now();
        lock(&self.shared.mixer).set_gain(client, v, now);
        ok()
    }

    pub fn alive(&mut self, client: &str) -> Value {
        if !valid_client(client) {
            return fail("bad client");
        }
        let now = self.now();
        lock(&self.shared.mixer).touch(client, now);
        self.tick();
        ok()
    }

    pub fn stop_all(&mut self, client: &str) -> Value {
        if !valid_client(client) {
            return fail("bad client");
        }
        lock(&self.shared.mixer).stop_all(client);
        self.tick();
        ok()
    }

    pub fn unload(&mut self, client: &str) -> Value {
        if !valid_client(client) {
            return fail("bad client");
        }
        // Voices first, so the samples are freed here when the table lets go of them.
        lock(&self.shared.mixer).remove_client(client);
        let prefix = format!("{client}:");
        let mut freed = 0;
        self.sounds.retain(|id, s| {
            if id.starts_with(&prefix) {
                freed += s.samples();
                false
            } else {
                true
            }
        });
        self.loaded -= freed;
        json!({ "ok": true, "freed": freed.to_string() })
    }

    pub fn status(&mut self) -> Value {
        self.tick();
        let (voices, mut clients) = {
            let m = lock(&self.shared.mixer);
            (m.voices(), m.client_names().cloned().collect::<BTreeSet<String>>())
        };
        for id in self.sounds.keys() {
            if let Some((c, _)) = parse_id(id) {
                clients.insert(c.to_string());
            }
        }
        json!({
            "backend": self.backend().name(),
            "voices": voices.to_string(),
            "loadedSamples": self.loaded.to_string(),
            "clients": clients.into_iter().collect::<Vec<_>>(),
            "frames": self.shared.frames.load(std::sync::atomic::Ordering::Relaxed).to_string(),
        })
    }

    /// Tests: renders by hand (Detached mode), as the device would.
    #[cfg(test)]
    pub fn render(&self, out: &mut [f32], channels: usize) {
        self.shared.render(out, channels);
    }

    #[cfg(test)]
    pub fn output_started(&self) -> bool {
        self.output.as_ref().map_or(false, |o| o.started())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn s(v: &Value, k: &str) -> String {
        v[k].as_str().unwrap_or_default().to_string()
    }

    fn pcm_part(samples: &[i16]) -> String {
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        b64::encode(&bytes)
    }

    fn upload(e: &mut Engine, id: &str, rate: &str, samples: &[i16]) {
        assert_eq!(e.begin(id, rate)["ok"], true);
        assert_eq!(e.append(id, &pcm_part(samples))["ok"], true);
        assert_eq!(e.end(id)["ok"], true);
    }

    fn manual() -> (Engine, Arc<AtomicU64>) {
        let t = Arc::new(AtomicU64::new(0));
        (Engine::with_clock(Mode::Detached, Clock::Manual(Arc::clone(&t))), t)
    }

    #[test]
    fn upload_in_parts() {
        let (mut e, _) = manual();
        let samples: Vec<i16> = (0..1000).map(|i| (i * 31 - 15000) as i16).collect();
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        assert_eq!(e.begin("lnsb:fx.1", "22050")["ok"], true);
        // split at an odd byte: the stray byte waits for its partner in the next part
        let r = e.append("lnsb:fx.1", &b64::encode(&bytes[..999]));
        assert_eq!(s(&r, "samples"), "499");
        let r = e.append("lnsb:fx.1", &b64::encode(&bytes[999..]));
        assert_eq!(s(&r, "samples"), "1000");
        assert_eq!(e.play("lnsb:fx.1", "1")["why"], "sound not ended");
        let r = e.end("lnsb:fx.1");
        assert_eq!((r["ok"].clone(), s(&r, "samples")), (json!(true), "1000".to_string()));
        assert_eq!(e.append("lnsb:fx.1", "AAAA")["why"], "sound already ended");
        assert_eq!(s(&e.end("lnsb:fx.1"), "samples"), "1000", "end again is harmless");
        assert_eq!(s(&e.status(), "loadedSamples"), "1000");
    }

    #[test]
    fn parts_and_their_refusals() {
        let (mut e, _) = manual();
        assert_eq!(e.append("a:x", "AAAA")["why"], "no such sound (begin it first)");
        assert_eq!(e.end("a:x")["why"], "no such sound (begin it first)");
        e.begin("a:x", "8000");
        assert_eq!(e.append("a:x", "AA*A")["why"], "bad base64");
        assert_eq!(e.append("a:x", &"A".repeat(MAX_PART_CHARS + 4))["why"], "part too big (at most 262144 base64 characters)");
        let r = e.append("a:x", &"A".repeat(MAX_PART_CHARS));
        assert_eq!(s(&r, "samples"), (MAX_PART_CHARS / 4 * 3 / 2).to_string(), "a full-size part is fine");
        // an odd byte left at the end is refused
        e.begin("a:odd", "8000");
        e.append("a:odd", &b64::encode(&[1, 2, 3]));
        assert_eq!(e.end("a:odd")["why"], "odd number of bytes (PCM16 has 2 bytes a sample)");
        e.append("a:odd", &b64::encode(&[4]));
        assert_eq!(s(&e.end("a:odd"), "samples"), "2");
    }

    #[test]
    fn bad_arguments() {
        let (mut e, _) = manual();
        for id in ["", "x", "X:y", "lnsb:", "lnsb:a b", "toolongclientname:x"] {
            assert_eq!(e.begin(id, "22050"), json!({"ok": false, "why": "bad id"}), "{id:?}");
            assert_eq!(e.append(id, "AAAA")["why"], "bad id");
            assert_eq!(e.end(id)["why"], "bad id");
            assert_eq!(e.play(id, "1")["why"], "bad id");
            assert_eq!(e.song(id, "1")["why"], "bad id");
        }
        for rate in ["", "7999", "48001", "22050.0", "-8000", " 8000", "abc", "1e4", "080000"] {
            assert_eq!(e.begin("a:x", rate)["ok"], false, "rate {rate:?}");
        }
        for rate in ["8000", "22050", "44100", "48000"] {
            assert_eq!(e.begin("a:x", rate)["ok"], true, "rate {rate:?}");
        }
        upload(&mut e, "a:x", "8000", &[1, 2, 3]);
        for g in ["", "1.5", "-0.1", "NaN", "inf", "0.5 ", "1e-1", "+1", "abc"] {
            assert_eq!(e.play("a:x", g)["why"], "bad gain (0 to 1)", "gain {g:?}");
            assert_eq!(e.volume("a", g)["why"], "bad volume (0 to 1)", "volume {g:?}");
        }
        for g in ["0", "1", "0.35", "0.8", "1.0", ".5"] {
            assert_eq!(e.play("a:x", g)["ok"], true, "gain {g:?}");
        }
        for l in ["", "2", "true", "yes", "01"] {
            assert_eq!(e.song("a:x", l)["why"], "bad loop (1 or 0)", "loop {l:?}");
        }
        for c in ["", "A", "a:x", "a b", "seventeen_chars_x"] {
            for r in [e.stop_song(c), e.volume(c, "1"), e.alive(c), e.stop_all(c), e.unload(c)] {
                assert_eq!(r, json!({"ok": false, "why": "bad client"}), "client {c:?}");
            }
        }
        assert_eq!(e.play("a:missing", "1")["why"], "no such sound");
    }

    #[test]
    fn length_limit_per_sound() {
        let (mut e, _) = manual();
        e.begin("a:x", "8000");
        let max = vec![0i16; 48 * 8000];
        // 384000 samples in 262144-character parts
        for chunk in max.chunks(98_304) {
            assert_eq!(e.append("a:x", &pcm_part(chunk))["ok"], true);
        }
        assert_eq!(s(&e.status(), "loadedSamples"), "384000");
        assert_eq!(e.append("a:x", &pcm_part(&[0]))["why"], "sound too long (at most 48 s at its rate)");
        assert_eq!(s(&e.end("a:x"), "samples"), "384000", "the refused part changed nothing");
    }

    #[test]
    fn total_limit() {
        let (mut e, _) = manual();
        let part = pcm_part(&vec![7i16; 98_304]);
        let mut loaded = 0usize;
        let mut refused = None;
        'outer: for n in 0..8 {
            let id = format!("c{n}:song");
            e.begin(&id, "48000");
            for _ in 0..23 {
                let r = e.append(&id, &part);
                if r["ok"] != true {
                    refused = Some(r);
                    break 'outer;
                }
                loaded += 98_304;
            }
        }
        let r = refused.expect("refused past 16M samples");
        assert_eq!(r["why"], "too much loaded (16777216 samples in all)");
        assert!(loaded <= MAX_LOADED && loaded + 98_304 > MAX_LOADED, "{loaded}");
        assert_eq!(s(&e.status(), "loadedSamples"), loaded.to_string());
        // freeing a client makes room again
        let freed: usize = s(&e.unload("c0"), "freed").parse().unwrap();
        assert_eq!(freed, 23 * 98_304);
        assert_eq!(e.append("c7:song", &part)["ok"], true);
    }

    #[test]
    fn begin_replaces_and_stops_what_played_it() {
        let (mut e, _) = manual();
        upload(&mut e, "lnsb:song.0", "22050", &vec![9000; 22050]);
        assert_eq!(e.song("lnsb:song.0", "1")["ok"], true);
        assert_eq!(e.play("lnsb:song.0", "1")["ok"], true);
        assert_eq!(s(&e.status(), "voices"), "2");
        // re-using the slot while it plays: its voices stop, the old samples are freed
        assert_eq!(e.begin("lnsb:song.0", "22050")["ok"], true);
        let st = e.status();
        assert_eq!((s(&st, "voices"), s(&st, "loadedSamples")), ("0".to_string(), "0".to_string()));
        let mut buf = vec![1.0f32; 512];
        e.render(&mut buf, 2);
        assert!(buf.iter().all(|&x| x == 0.0), "silence, not the old or half-new samples");
        assert_eq!(e.song("lnsb:song.0", "1")["why"], "sound not ended");
        e.append("lnsb:song.0", &pcm_part(&vec![-9000; 100]));
        e.end("lnsb:song.0");
        assert_eq!(e.song("lnsb:song.0", "1")["ok"], true);
        e.render(&mut buf, 2);
        assert!((buf[0] - (-9000.0 / 32768.0)).abs() < 1e-4, "the new song plays: {}", buf[0]);
    }

    #[test]
    fn voice_cap_through_the_api() {
        let (mut e, _) = manual();
        for i in 0..9 {
            upload(&mut e, &format!("lnsb:fx.{i}"), "22050", &vec![100; 22050]);
            assert_eq!(e.play(&format!("lnsb:fx.{i}"), "0.8")["ok"], true);
        }
        assert_eq!(s(&e.status(), "voices"), "8");
    }

    #[test]
    fn song_per_client_and_keep_alive() {
        let (mut e, t) = manual();
        upload(&mut e, "lnsb:song.0", "22050", &vec![100; 22050]);
        upload(&mut e, "lnsb:song.1", "22050", &vec![100; 22050]);
        upload(&mut e, "lb:song", "22050", &vec![100; 22050]);
        e.song("lnsb:song.0", "1");
        e.song("lb:song", "1");
        e.song("lnsb:song.1", "1");
        assert_eq!(s(&e.status(), "voices"), "2", "lnsb's second song replaced its first");
        t.store(2000, Ordering::SeqCst);
        e.alive("lnsb");
        t.store(3500, Ordering::SeqCst);
        assert_eq!(s(&e.status(), "voices"), "1", "lb was quiet for 3 s: its song stopped");
        t.store(4999, Ordering::SeqCst);
        assert_eq!(s(&e.status(), "voices"), "1");
        t.store(5000, Ordering::SeqCst);
        assert_eq!(s(&e.status(), "voices"), "0", "lnsb too, 3 s after its last alive");
        // a play keeps a client alive as well
        e.song("lnsb:song.0", "1");
        t.store(7000, Ordering::SeqCst);
        upload(&mut e, "lnsb:fx", "22050", &vec![100; 22050 * 2]);
        e.play("lnsb:fx", "0.35");
        t.store(9500, Ordering::SeqCst);
        assert_eq!(s(&e.status(), "voices"), "2");
        e.stop_song("lnsb");
        assert_eq!(s(&e.status(), "voices"), "1");
    }

    #[test]
    fn unload_is_per_client() {
        let (mut e, _) = manual();
        upload(&mut e, "lnsb:fx.1.sfx_jump", "22050", &vec![100; 1000]);
        upload(&mut e, "lnsb:song.0", "22050", &vec![100; 5000]);
        upload(&mut e, "lb:fx", "22050", &vec![200; 3000]);
        upload(&mut e, "lb:song", "22050", &vec![200; 7000]);
        e.begin("lnsb:half", "22050");
        e.append("lnsb:half", &pcm_part(&[1, 2]));
        e.volume("lnsb", "0.5");
        e.play("lnsb:fx.1.sfx_jump", "0.35");
        e.song("lnsb:song.0", "1");
        e.play("lb:fx", "0.8");
        e.song("lb:song", "1");
        assert_eq!(e.status()["clients"], json!(["lb", "lnsb"]));
        assert_eq!(e.unload("lnsb"), json!({"ok": true, "freed": "6002"}));
        let st = e.status();
        assert_eq!(s(&st, "voices"), "2", "lb plays on");
        assert_eq!(s(&st, "loadedSamples"), "10000");
        assert_eq!(st["clients"], json!(["lb"]));
        assert_eq!(e.play("lnsb:song.0", "1")["why"], "no such sound");
        assert_eq!(e.play("lb:fx", "1")["ok"], true);
        assert_eq!(e.unload("nobody"), json!({"ok": true, "freed": "0"}));
        e.stop_all("lb");
        assert_eq!(s(&e.status(), "voices"), "0");
    }

    #[test]
    fn mix_through_the_api() {
        let (mut e, _) = manual();
        upload(&mut e, "a:x", "24000", &[0, 16384, -16384]);
        e.volume("a", "0.5");
        e.play("a:x", "1");
        let mut buf = vec![0.0f32; 12];
        e.render(&mut buf, 2);
        let left: Vec<f32> = buf.iter().step_by(2).copied().collect();
        let want = [0.0, 0.125, 0.25, 0.0, -0.25, -0.25];
        assert!(left.iter().zip(want).all(|(a, b)| (a - b).abs() < 1e-4), "{left:?}");
        assert_eq!(s(&e.status(), "frames"), "6");
    }

    #[test]
    fn version_and_status_shape() {
        let (mut e, _) = manual();
        assert_eq!(e.version(), json!({"version": "0.1.0", "backend": "null", "rate": "48000"}));
        let st = e.status();
        for k in ["backend", "voices", "loadedSamples", "frames"] {
            assert!(st[k].is_string(), "{k}");
        }
        assert!(st["clients"].is_array());
    }

    #[test]
    fn device_starts_on_play() {
        let mut e = Engine::new(Mode::Device(crate::device::SKIP_REAL));
        assert_eq!(e.version()["backend"], "null");
        assert!(!e.output_started(), "nothing plays yet");
        upload(&mut e, "a:x", "22050", &vec![0; 22050]);
        e.play("a:x", "0");
        assert!(e.output_started());
        let f0: u64 = s(&e.status(), "frames").parse().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        let f1: u64 = s(&e.status(), "frames").parse().unwrap();
        assert!(f1 > f0 + 4800, "{f0} -> {f1}");
    }
}
