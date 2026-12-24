//! The mixer: what plays now, and how it becomes samples.
//!
//! The device callback calls [`Mixer::render`] under a `try_lock`; everything else (adding,
//! stopping and dropping voices) runs on the control side. `render` never allocates and never
//! drops a voice: a voice that ends is only marked done, and [`Mixer::tick`] drops it later on the
//! control side, so the last reference to a sound's samples is never released in the callback.

use std::collections::HashMap;
use std::sync::Arc;

/// Effect voices playing at once; a 9th replaces the oldest.
pub const MAX_EFFECTS: usize = 8;
/// A client's song stops when the client sends no alive/play/song for this long.
pub const KEEP_ALIVE_MS: u64 = 3000;

const FRAC_BITS: u32 = 32;
const FRAC_ONE: u64 = 1 << FRAC_BITS;
const FRAC_SCALE: f32 = 1.0 / FRAC_ONE as f32;

/// One playing sound: mono PCM16 at its own rate, read with linear interpolation at the device rate.
pub struct Voice {
    pub id: String,
    pub client: String,
    data: Arc<[i16]>,
    /// Read position in source samples, 32.32 fixed point.
    pos: u64,
    /// Source samples per device frame, 32.32 fixed point.
    step: u64,
    gain: f32,
    looping: bool,
    done: bool,
    seq: u64,
}

impl Voice {
    pub fn new(id: &str, client: &str, data: Arc<[i16]>, rate: u32, device_rate: u32, gain: f32, looping: bool) -> Voice {
        let device_rate = device_rate.max(1) as u64;
        let step = ((rate as u64) << FRAC_BITS) / device_rate;
        Voice {
            id: id.to_string(),
            client: client.to_string(),
            done: data.is_empty(),
            data,
            pos: 0,
            step: step.max(1),
            gain,
            looping,
            seq: 0,
        }
    }

    /// The next device-rate sample, in -1..1 (before gains); 0 once done.
    #[inline]
    fn next(&mut self) -> f32 {
        if self.done {
            return 0.0;
        }
        let len = self.data.len();
        let mut idx = (self.pos >> FRAC_BITS) as usize;
        if idx >= len {
            if self.looping && len > 0 {
                self.pos %= (len as u64) << FRAC_BITS;
                idx = (self.pos >> FRAC_BITS) as usize;
            } else {
                self.done = true;
                return 0.0;
            }
        }
        let a = self.data[idx] as f32;
        let b = if idx + 1 < len {
            self.data[idx + 1] as f32
        } else if self.looping {
            self.data[0] as f32
        } else {
            a
        };
        let frac = (self.pos & (FRAC_ONE - 1)) as f32 * FRAC_SCALE;
        self.pos = self.pos.wrapping_add(self.step);
        if !self.looping && (self.pos >> FRAC_BITS) as usize >= len {
            self.done = true;
        }
        (a + (b - a) * frac) * (1.0 / 32768.0)
    }
}

/// A client's master gain, its song (at most one) and when it was last heard from.
pub struct Client {
    pub gain: f32,
    pub song: Option<Voice>,
    pub last_seen: u64,
}

pub struct Mixer {
    effects: Vec<Voice>,
    clients: HashMap<String, Client>,
    seq: u64,
}

impl Mixer {
    pub fn new() -> Mixer {
        Mixer {
            effects: Vec::with_capacity(MAX_EFFECTS + 1),
            clients: HashMap::new(),
            seq: 0,
        }
    }

    fn client(&mut self, client: &str, now: u64) -> &mut Client {
        self.clients
            .entry(client.to_string())
            .or_insert_with(|| Client { gain: 1.0, song: None, last_seen: now })
    }

    /// Keep-alive: alive(), play() and song() all count.
    pub fn touch(&mut self, client: &str, now: u64) {
        self.client(client, now).last_seen = now;
    }

    pub fn set_gain(&mut self, client: &str, gain: f32, now: u64) {
        self.client(client, now).gain = gain;
    }

    /// Starts an effect; past MAX_EFFECTS the oldest playing effect makes room.
    pub fn play(&mut self, mut voice: Voice, now: u64) {
        self.touch(&voice.client.clone(), now);
        self.effects.retain(|v| !v.done);
        while self.effects.len() >= MAX_EFFECTS {
            let oldest = (0..self.effects.len()).min_by_key(|&i| self.effects[i].seq).unwrap_or(0);
            self.effects.remove(oldest);
        }
        self.seq += 1;
        voice.seq = self.seq;
        self.effects.push(voice);
    }

    /// Starts (or replaces) the client's song.
    pub fn song(&mut self, voice: Voice, now: u64) {
        let c = self.client(&voice.client.clone(), now);
        c.last_seen = now;
        c.song = Some(voice);
    }

    pub fn stop_song(&mut self, client: &str) {
        if let Some(c) = self.clients.get_mut(client) {
            c.song = None;
        }
    }

    pub fn stop_all(&mut self, client: &str) {
        self.stop_song(client);
        self.effects.retain(|v| v.client != client);
    }

    /// Stops everything of a client and forgets it (its gain too).
    pub fn remove_client(&mut self, client: &str) {
        self.effects.retain(|v| v.client != client);
        self.clients.remove(client);
    }

    /// Stops every voice that plays this sound id (the id was replaced).
    pub fn stop_id(&mut self, id: &str) {
        self.effects.retain(|v| v.id != id);
        for c in self.clients.values_mut() {
            if c.song.as_ref().map_or(false, |s| s.id == id) {
                c.song = None;
            }
        }
    }

    /// Control side: stops expired songs and drops finished voices.
    pub fn tick(&mut self, now: u64) {
        self.effects.retain(|v| !v.done);
        for c in self.clients.values_mut() {
            let expired = now.saturating_sub(c.last_seen) >= KEEP_ALIVE_MS;
            if expired || c.song.as_ref().map_or(false, |s| s.done) {
                c.song = None;
            }
        }
    }

    /// Voices that still make sound: effects plus songs.
    pub fn voices(&self) -> usize {
        self.effects.iter().filter(|v| !v.done).count()
            + self.clients.values().filter(|c| c.song.as_ref().map_or(false, |s| !s.done)).count()
    }

    pub fn effect_ids(&self) -> Vec<String> {
        self.effects.iter().filter(|v| !v.done).map(|v| v.id.clone()).collect()
    }

    pub fn song_id(&self, client: &str) -> Option<String> {
        self.clients.get(client).and_then(|c| c.song.as_ref()).filter(|s| !s.done).map(|s| s.id.clone())
    }

    pub fn client_names(&self) -> impl Iterator<Item = &String> {
        self.clients.keys()
    }

    /// Audio side: fills `out` (interleaved, `channels` per frame) with the mix, clipped to -1..1.
    /// No allocation, no drop: finished and expired voices are only marked done.
    pub fn render(&mut self, out: &mut [f32], channels: usize, now: u64) {
        let channels = channels.max(1);
        let frames = out.len() / channels;
        for s in out.iter_mut() {
            *s = 0.0;
        }
        for c in self.clients.values_mut() {
            if now.saturating_sub(c.last_seen) >= KEEP_ALIVE_MS {
                if let Some(song) = c.song.as_mut() {
                    song.done = true;
                }
            }
        }
        for v in self.effects.iter_mut() {
            if v.done {
                continue;
            }
            let g = v.gain * self.clients.get(&v.client).map_or(1.0, |c| c.gain);
            for f in 0..frames {
                if v.done {
                    break;
                }
                out[f * channels] += v.next() * g;
            }
        }
        for c in self.clients.values_mut() {
            let master = c.gain;
            if let Some(v) = c.song.as_mut() {
                let g = v.gain * master;
                for f in 0..frames {
                    if v.done {
                        break;
                    }
                    out[f * channels] += v.next() * g;
                }
            }
        }
        for f in 0..frames {
            let s = out[f * channels].clamp(-1.0, 1.0);
            for k in 0..channels {
                out[f * channels + k] = s;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(v: &[i16]) -> Arc<[i16]> {
        Arc::from(v.to_vec().into_boxed_slice())
    }

    fn mono(m: &mut Mixer, frames: usize, now: u64) -> Vec<f32> {
        let mut out = vec![0.0f32; frames];
        m.render(&mut out, 1, now);
        out
    }

    fn close(a: &[f32], b: &[f32]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-4)
    }

    #[test]
    fn same_rate_is_the_samples() {
        let mut m = Mixer::new();
        m.play(Voice::new("a:x", "a", pcm(&[0, 16384, -16384, 32767]), 48000, 48000, 1.0, false), 0);
        let out = mono(&mut m, 6, 0);
        assert!(close(&out, &[0.0, 0.5, -0.5, 32767.0 / 32768.0, 0.0, 0.0]), "{out:?}");
        assert_eq!(m.voices(), 0, "done after its last sample");
    }

    #[test]
    fn half_rate_interpolates_midpoints() {
        let mut m = Mixer::new();
        m.play(Voice::new("a:x", "a", pcm(&[0, 16384, -16384]), 24000, 48000, 1.0, false), 0);
        let out = mono(&mut m, 8, 0);
        // 0, mid(0, .5), .5, mid(.5, -.5), -.5, hold at the end (-.5), then silence
        assert!(close(&out, &[0.0, 0.25, 0.5, 0.0, -0.5, -0.5, 0.0, 0.0]), "{out:?}");
    }

    #[test]
    fn rate_sets_the_length() {
        // a sound lasts len * device_rate / rate device frames (one more when the fixed-point step
        // rounds down: the last sample is then held for one extra frame)
        for (rate, len, frames) in [(8000u32, 100usize, 600usize), (16000, 160, 480), (24000, 3, 6), (48000, 10, 10), (44100, 441, 480)] {
            let mut m = Mixer::new();
            m.play(Voice::new("a:x", "a", pcm(&vec![8192; len]), rate, 48000, 1.0, false), 0);
            let out = mono(&mut m, frames + 50, 0);
            let sounding = out.iter().filter(|&&s| s != 0.0).count();
            assert!(sounding == frames || sounding == frames + 1, "rate {rate}, {len} samples: {sounding} frames");
        }
    }

    #[test]
    fn downsampling_steps_over_samples() {
        let mut m = Mixer::new();
        m.play(Voice::new("a:x", "a", pcm(&[0, 1000, 2000, 3000, 4000, 5000]), 48000, 24000, 1.0, false), 0);
        let out = mono(&mut m, 4, 0);
        let want: Vec<f32> = [0.0, 2000.0, 4000.0, 0.0].iter().map(|v| v / 32768.0).collect();
        assert!(close(&out, &want), "{out:?}");
    }

    #[test]
    fn gains_sum_and_clip() {
        let mut m = Mixer::new();
        m.set_gain("a", 0.5, 0);
        m.play(Voice::new("a:x", "a", pcm(&[16384; 4]), 48000, 48000, 0.5, false), 0);
        let out = mono(&mut m, 2, 0);
        assert!(close(&out, &[0.125, 0.125]), "effect gain x client gain: {out:?}");

        let mut m = Mixer::new();
        for i in 0..4 {
            m.play(Voice::new(&format!("a:{i}"), "a", pcm(&[24576; 4]), 48000, 48000, 1.0, false), 0);
        }
        let out = mono(&mut m, 2, 0);
        assert!(close(&out, &[1.0, 1.0]), "clipped at 1: {out:?}");
        let mut m = Mixer::new();
        m.play(Voice::new("a:0", "a", pcm(&[-32768; 4]), 48000, 48000, 1.0, false), 0);
        m.play(Voice::new("a:1", "a", pcm(&[-32768; 4]), 48000, 48000, 1.0, false), 0);
        assert!(close(&mono(&mut m, 2, 0), &[-1.0, -1.0]), "clipped at -1");
    }

    #[test]
    fn stereo_copies_the_mix() {
        let mut m = Mixer::new();
        m.play(Voice::new("a:x", "a", pcm(&[16384, -16384]), 48000, 48000, 1.0, false), 0);
        let mut out = vec![9.0f32; 6];
        m.render(&mut out, 2, 0);
        assert!(close(&out, &[0.5, 0.5, -0.5, -0.5, 0.0, 0.0]), "{out:?}");
    }

    #[test]
    fn looping_song_wraps() {
        let mut m = Mixer::new();
        m.song(Voice::new("a:s", "a", pcm(&[0, 16384]), 24000, 48000, 1.0, true), 0);
        let out = mono(&mut m, 8, 0);
        // 0, .25, .5, mid(.5, wrap to 0)=.25, 0, ...
        assert!(close(&out, &[0.0, 0.25, 0.5, 0.25, 0.0, 0.25, 0.5, 0.25]), "{out:?}");
        assert_eq!(m.voices(), 1);
    }

    #[test]
    fn effect_cap_replaces_the_oldest() {
        let mut m = Mixer::new();
        for i in 0..9 {
            m.play(Voice::new(&format!("a:{i}"), "a", pcm(&[1; 1000]), 48000, 48000, 1.0, false), i);
        }
        assert_eq!(m.voices(), MAX_EFFECTS);
        let ids = m.effect_ids();
        assert!(!ids.contains(&"a:0".to_string()), "the oldest made room: {ids:?}");
        assert!(ids.contains(&"a:8".to_string()));
        // finished voices don't count against the cap
        let mut m = Mixer::new();
        for i in 0..8 {
            m.play(Voice::new(&format!("a:{i}"), "a", pcm(&[1; 2]), 48000, 48000, 1.0, false), 0);
        }
        mono(&mut m, 4, 0);
        m.play(Voice::new("a:new", "a", pcm(&[1; 1000]), 48000, 48000, 1.0, false), 0);
        assert_eq!(m.effect_ids(), vec!["a:new".to_string()]);
    }

    #[test]
    fn one_song_per_client() {
        let mut m = Mixer::new();
        m.song(Voice::new("a:one", "a", pcm(&[1; 100]), 48000, 48000, 1.0, true), 0);
        m.song(Voice::new("b:one", "b", pcm(&[1; 100]), 48000, 48000, 1.0, true), 0);
        m.song(Voice::new("a:two", "a", pcm(&[1; 100]), 48000, 48000, 1.0, true), 0);
        assert_eq!(m.song_id("a").as_deref(), Some("a:two"));
        assert_eq!(m.song_id("b").as_deref(), Some("b:one"));
        assert_eq!(m.voices(), 2);
        m.stop_song("a");
        assert_eq!(m.song_id("a"), None);
        assert_eq!(m.song_id("b").as_deref(), Some("b:one"));
    }

    #[test]
    fn keep_alive_expiry() {
        let mut m = Mixer::new();
        m.song(Voice::new("a:s", "a", pcm(&[1; 100]), 48000, 48000, 1.0, true), 1000);
        m.song(Voice::new("b:s", "b", pcm(&[1; 100]), 48000, 48000, 1.0, true), 1000);
        m.tick(3999);
        assert_eq!(m.voices(), 2, "2999 ms of silence: still playing");
        m.touch("a", 3500);
        m.tick(4000);
        assert_eq!(m.song_id("a").as_deref(), Some("a:s"));
        assert_eq!(m.song_id("b"), None, "b went quiet for 3 s");
        // the callback stops it too, without the control side
        mono(&mut m, 4, 6500);
        assert_eq!(m.song_id("a"), None);
        // effects are not keep-alive bound
        m.play(Voice::new("a:fx", "a", pcm(&[1; 100]), 48000, 48000, 1.0, false), 7000);
        m.tick(20000);
        assert_eq!(m.effect_ids(), vec!["a:fx".to_string()]);
    }

    #[test]
    fn stop_all_and_remove_are_per_client() {
        let mut m = Mixer::new();
        for c in ["a", "b"] {
            m.play(Voice::new(&format!("{c}:fx"), c, pcm(&[1; 100]), 48000, 48000, 1.0, false), 0);
            m.song(Voice::new(&format!("{c}:s"), c, pcm(&[1; 100]), 48000, 48000, 1.0, true), 0);
        }
        m.stop_all("a");
        assert_eq!(m.effect_ids(), vec!["b:fx".to_string()]);
        assert_eq!(m.song_id("a"), None);
        assert_eq!(m.song_id("b").as_deref(), Some("b:s"));
        m.set_gain("b", 0.25, 0);
        m.remove_client("b");
        assert_eq!(m.voices(), 0);
        assert_eq!(m.client_names().count(), 1, "only a is left");
    }

    #[test]
    fn stop_id_stops_its_voices() {
        let mut m = Mixer::new();
        m.play(Voice::new("a:x", "a", pcm(&[1; 100]), 48000, 48000, 1.0, false), 0);
        m.play(Voice::new("a:y", "a", pcm(&[1; 100]), 48000, 48000, 1.0, false), 0);
        m.song(Voice::new("a:x", "a", pcm(&[1; 100]), 48000, 48000, 1.0, true), 0);
        m.stop_id("a:x");
        assert_eq!(m.effect_ids(), vec!["a:y".to_string()]);
        assert_eq!(m.song_id("a"), None);
    }
}
