//! The mixer: what plays now, and how it becomes samples.
//!
//! The device callback calls [`Mixer::render`] under a `try_lock`; everything else (adding, stopping
//! and dropping voices) runs on the control side. `render` never allocates and never drops a voice: a
//! voice that ends is only marked done, and the control side drops it later. Voices the control side
//! removes go to a trash list that the engine empties after it lets go of the lock, so even freeing a
//! sound's samples never holds up the callback.
//!
//! Every voice reads its source (in-memory PCM, or a file decoded while it plays) through the same
//! resampler (src/resample.rs), or copies it when the source rate is the device rate. A streamed file
//! is decoded in the callback into the voice's window, from a decoder behind its own lock: the control
//! side holds that lock only to seek, and the callback skips the voice (silent, not advancing) for a
//! buffer in which it cannot get it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, TryLockError};

use crate::decode::{sane, Decoder};
use crate::resample::{dot, Kernel, MAX_TAPS};

/// Effect voices one client plays at once; a 9th replaces the client's oldest.
pub const MAX_EFFECTS: usize = 8;
/// Effect voices playing at once in all; past this the oldest anywhere makes room.
pub const MAX_EFFECTS_ALL: usize = 64;
/// A client's song stops when the client sends no alive/play/song for this long.
pub const KEEP_ALIVE_MS: u64 = 3000;
/// Output frames mixed per pass (the size of the mix buffer).
const CHUNK: usize = 1024;
/// Frames of decoded audio a streamed voice keeps at hand.
pub const WINDOW: usize = 16384;

/// In-memory samples: PCM16 (as uploaded with "s16") or f32 (s24, f32 and decoded files).
#[derive(Clone)]
pub enum PcmData {
    I16(Arc<[i16]>),
    F32(Arc<[f32]>),
}

/// A sound held in memory: interleaved samples, 1 or 2 channels, at its own rate.
#[derive(Clone)]
pub struct Pcm {
    pub data: PcmData,
    pub channels: usize,
    pub frames: usize,
    pub rate: u32,
}

impl Pcm {
    pub fn new(data: PcmData, channels: usize, rate: u32) -> Pcm {
        let channels = channels.clamp(1, 2);
        let len = match &data {
            PcmData::I16(d) => d.len(),
            PcmData::F32(d) => d.len(),
        };
        Pcm { data, channels, frames: len / channels, rate }
    }

    pub fn samples(&self) -> usize {
        self.frames * self.channels
    }

    /// Frame `j` (< frames), in -1..1.
    #[inline]
    fn frame(&self, j: usize) -> (f32, f32) {
        match &self.data {
            PcmData::I16(d) => {
                if self.channels == 1 {
                    let v = d[j] as f32 * (1.0 / 32768.0);
                    (v, v)
                } else {
                    (d[2 * j] as f32 * (1.0 / 32768.0), d[2 * j + 1] as f32 * (1.0 / 32768.0))
                }
            }
            PcmData::F32(d) => {
                if self.channels == 1 {
                    (d[j], d[j])
                } else {
                    (d[2 * j], d[2 * j + 1])
                }
            }
        }
    }

    /// The taps `c` over frames j0 .. j0 + c.len() when they all lie inside the sound.
    #[inline]
    fn dot_at(&self, c: &[f32], j0: usize) -> (f32, f32) {
        let ch = self.channels;
        let (a, b) = (j0 * ch, (j0 + c.len()) * ch);
        match &self.data {
            PcmData::I16(d) => dot(c, &d[a..b], ch),
            PcmData::F32(d) => dot(c, &d[a..b], ch),
        }
    }
}

/// A file decoded while it plays: the decoder, and a window of decoded frames.
///
/// Positions are "virtual" frame indexes that keep counting across loops: frame `v` of the stream is
/// frame `v - base` of the file, where `base` is the index at which that pass through the file began.
pub struct Stream {
    pub dec: Arc<Mutex<Decoder>>,
    channels: usize,
    win: Box<[f32]>,
    /// First valid frame in `win`, and how many there are.
    off: usize,
    len: usize,
    /// The virtual index of `win[off]`; `start + len` is where the decoder stands.
    start: u64,
    eof: bool,
    base_prev: u64,
    base_cur: u64,
    /// The file's length in frames (from the decoder when it opened; exact once a pass has ended).
    pub duration: u64,
}

impl Stream {
    pub fn new(dec: Decoder, duration: u64) -> Stream {
        let channels = dec.channels.clamp(1, 2);
        Stream {
            dec: Arc::new(Mutex::new(dec)),
            channels,
            win: vec![0.0f32; WINDOW * channels].into_boxed_slice(),
            off: 0,
            len: 0,
            start: 0,
            eof: false,
            base_prev: 0,
            base_cur: 0,
            duration,
        }
    }

    /// The file position of virtual frame `v`.
    fn file_pos(&self, v: u64) -> u64 {
        if v >= self.base_cur {
            v - self.base_cur
        } else {
            v.saturating_sub(self.base_prev)
        }
    }

    /// Back to file frame `frame` (after the decoder was seeked there): an empty window.
    fn reset(&mut self, frame: u64, ok: bool) {
        self.off = 0;
        self.len = 0;
        self.start = frame;
        self.eof = !ok;
        self.base_prev = 0;
        self.base_cur = 0;
    }

    #[inline]
    fn frame(&self, j: i64) -> (f32, f32) {
        if j < self.start as i64 || j >= (self.start + self.len as u64) as i64 {
            return (0.0, 0.0);
        }
        let i = self.off + (j as u64 - self.start) as usize;
        if self.channels == 1 {
            (self.win[i], self.win[i])
        } else {
            (self.win[2 * i], self.win[2 * i + 1])
        }
    }
}

/// Keeps the window covering virtual frames lo..hi (as far as the file goes), decoding as needed.
fn fill(
    dec: &mut Decoder,
    win: &mut [f32],
    ch: usize,
    off: &mut usize,
    len: &mut usize,
    start: &mut u64,
    eof: &mut bool,
    bases: (&mut u64, &mut u64),
    duration: &mut u64,
    looping: bool,
    lo: u64,
    hi: u64,
) {
    let (base_prev, base_cur) = bases;
    if lo > *start {
        let d = ((lo - *start) as usize).min(*len);
        *off += d;
        *len -= d;
        *start += d as u64;
        if *len == 0 {
            *off = 0;
        }
    }
    let mut guard = 0;
    while !*eof && *start + (*len as u64) < hi && guard < 64 {
        guard += 1;
        if *off + *len >= WINDOW {
            win.copy_within(*off * ch..(*off + *len) * ch, 0);
            *off = 0;
        }
        let room = WINDOW - *off - *len;
        if room == 0 {
            break;
        }
        let need = (hi - (*start + *len as u64)) as usize;
        let want = need.max(2048).min(room);
        let at = (*off + *len) * ch;
        match dec.read(&mut win[at..at + want * ch]) {
            Ok(0) => {
                let end = *start + *len as u64;
                if looping && end > *base_cur && dec.seek(0).is_ok() {
                    // the file ended: go round again; the next frames are the file's first
                    *duration = end - *base_cur;
                    *base_prev = *base_cur;
                    *base_cur = end;
                } else {
                    if end >= *base_cur {
                        *duration = end - *base_cur;
                    }
                    *eof = true;
                }
            }
            Ok(n) => {
                for v in win[at..at + n * ch].iter_mut() {
                    *v = sane(*v);
                }
                *len += n;
            }
            Err(_) => *eof = true,
        }
    }
}

enum Src {
    Pcm(Pcm),
    Stream(Box<Stream>),
}

/// One playing sound, read at the device rate.
pub struct Voice {
    pub id: String,
    pub client: String,
    src: Src,
    /// The source rate.
    rate: u32,
    /// Set when the source rate differs from the device rate.
    kernel: Option<Arc<Kernel>>,
    /// Read position: virtual source frame + fraction (1/2^32).
    pos: u64,
    frac: u32,
    step_int: u64,
    step_frac: u32,
    gain: f32,
    looping: bool,
    done: bool,
    paused: bool,
    seq: u64,
}

impl Voice {
    fn with(id: &str, client: &str, src: Src, rate: u32, device_rate: u32, kernel: Option<Arc<Kernel>>, gain: f32, looping: bool) -> Voice {
        let (step_int, step_frac) = crate::resample::step(rate, device_rate);
        let kernel = if rate == device_rate { None } else { kernel.or_else(|| Some(Arc::new(Kernel::new(rate, device_rate)))) };
        Voice {
            id: id.to_string(),
            client: client.to_string(),
            src,
            rate,
            kernel,
            pos: 0,
            frac: 0,
            step_int,
            step_frac,
            gain,
            looping,
            done: false,
            paused: false,
            seq: 0,
        }
    }

    /// A voice over in-memory samples. `kernel` is the resampler for (pcm.rate, device_rate), from
    /// the engine's cache (made here when None and the rates differ).
    pub fn pcm(id: &str, client: &str, pcm: Pcm, device_rate: u32, kernel: Option<Arc<Kernel>>, gain: f32, looping: bool) -> Voice {
        let rate = pcm.rate;
        let empty = pcm.frames == 0;
        let mut v = Voice::with(id, client, Src::Pcm(pcm), rate, device_rate, kernel, gain, looping);
        v.done = empty;
        v
    }

    /// A voice that decodes a file while it plays.
    pub fn stream(id: &str, client: &str, stream: Stream, rate: u32, device_rate: u32, kernel: Option<Arc<Kernel>>, gain: f32, looping: bool) -> Voice {
        Voice::with(id, client, Src::Stream(Box::new(stream)), rate, device_rate, kernel, gain, looping)
    }

    pub fn is_stream(&self) -> bool {
        matches!(self.src, Src::Stream(_))
    }

    pub fn decoder(&self) -> Option<Arc<Mutex<Decoder>>> {
        match &self.src {
            Src::Stream(s) => Some(Arc::clone(&s.dec)),
            Src::Pcm(_) => None,
        }
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// Whether this voice reads through `dec`.
    pub fn uses(&self, dec: &Arc<Mutex<Decoder>>) -> bool {
        match &self.src {
            Src::Stream(s) => Arc::ptr_eq(&s.dec, dec),
            Src::Pcm(_) => false,
        }
    }

    pub fn done(&self) -> bool {
        self.done
    }

    pub fn set_paused(&mut self, p: bool) {
        self.paused = p;
    }

    /// Sounding: neither ended nor paused.
    pub fn playing(&self) -> bool {
        !self.done && !self.paused
    }

    /// The source's length in frames.
    pub fn duration(&self) -> u64 {
        match &self.src {
            Src::Pcm(p) => p.frames as u64,
            Src::Stream(s) => s.duration,
        }
    }

    /// Where in the source the voice is, in frames (within the current pass when it loops).
    pub fn position(&self) -> u64 {
        let d = self.duration();
        let p = match &self.src {
            Src::Pcm(_) => {
                if self.looping && d > 0 {
                    self.pos % d
                } else {
                    self.pos
                }
            }
            Src::Stream(s) => s.file_pos(self.pos),
        };
        if self.done {
            d
        } else if d > 0 {
            p.min(d)
        } else {
            p
        }
    }

    /// Moves to source frame `frame`. For a stream the decoder must already be there (`ok` false
    /// when its seek failed: the voice then ends).
    pub fn set_position(&mut self, frame: u64, ok: bool) {
        self.pos = frame;
        self.frac = 0;
        match &mut self.src {
            Src::Pcm(p) => self.done = !self.looping && frame >= p.frames as u64,
            Src::Stream(s) => {
                s.reset(frame, ok);
                self.done = !ok;
            }
        }
    }

    #[inline]
    fn advance(&mut self) {
        let (f, carry) = self.frac.overflowing_add(self.step_frac);
        self.frac = f;
        self.pos += self.step_int + carry as u64;
    }

    /// Adds this voice's next `n` frames into `mix` (interleaved stereo) at gain `g`. Allocates nothing.
    fn add(&mut self, mix: &mut [f32], n: usize, g: f32) {
        if self.done || self.paused {
            return;
        }
        if matches!(self.src, Src::Pcm(_)) {
            self.add_pcm(mix, n, g);
        } else {
            self.add_stream(mix, n, g);
        }
    }

    fn add_pcm(&mut self, mix: &mut [f32], n: usize, g: f32) {
        let Src::Pcm(pcm) = &self.src else { return };
        let pcm = pcm.clone(); // an Arc clone: the samples outlive this call either way
        let frames = pcm.frames;
        if frames == 0 {
            self.done = true;
            return;
        }
        let kernel = self.kernel.clone();
        let mut c = [0f32; MAX_TAPS];
        let mut gather = [0f32; 2 * MAX_TAPS];
        for f in 0..n {
            if !self.looping && self.pos >= frames as u64 {
                self.done = true;
                break;
            }
            let (l, r) = match &kernel {
                None => {
                    let j = if self.looping { (self.pos % frames as u64) as usize } else { self.pos as usize };
                    pcm.frame(j)
                }
                Some(k) => {
                    let taps = k.taps;
                    k.coefs(self.frac, &mut c);
                    let j0 = self.pos as i64 - k.half as i64 + 1;
                    let start = if self.looping { j0.rem_euclid(frames as i64) } else { j0 };
                    if start >= 0 && start as usize + taps <= frames {
                        pcm.dot_at(&c[..taps], start as usize)
                    } else {
                        for t in 0..taps {
                            let j = j0 + t as i64;
                            let (a, b) = if self.looping {
                                pcm.frame(j.rem_euclid(frames as i64) as usize)
                            } else if j >= 0 && (j as usize) < frames {
                                pcm.frame(j as usize)
                            } else {
                                (0.0, 0.0)
                            };
                            gather[2 * t] = a;
                            gather[2 * t + 1] = b;
                        }
                        dot(&c[..taps], &gather[..2 * taps], 2)
                    }
                }
            };
            mix[2 * f] += l * g;
            mix[2 * f + 1] += r * g;
            self.advance();
            if !self.looping && self.pos >= frames as u64 {
                self.done = true;
                break;
            }
        }
    }

    fn add_stream(&mut self, mix: &mut [f32], n: usize, g: f32) {
        let looping = self.looping;
        let kernel = self.kernel.clone();
        let (half, taps) = kernel.as_ref().map_or((1usize, 1usize), |k| (k.half, k.taps));
        let Src::Stream(st) = &mut self.src else { return };
        let st: &mut Stream = st;
        let dec_arc = &st.dec;
        let mut dec = match dec_arc.try_lock() {
            Ok(d) => d,
            Err(TryLockError::WouldBlock) => return, // being seeked: silent, not advancing
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
        };
        let ch = st.channels;
        let mut c = [0f32; MAX_TAPS];
        let mut gather = [0f32; 2 * MAX_TAPS];
        // in blocks small enough that one block's frames fit the window
        let block = ((WINDOW - taps - 4) as u64 / (self.step_int + 1)).max(1) as usize;
        let mut f = 0;
        while f < n && !self.done {
            let b = block.min(n - f);
            let span = b as u64 * self.step_int + ((self.frac as u64 + b as u64 * self.step_frac as u64) >> 32);
            let lo = (self.pos + 1).saturating_sub(half as u64);
            let hi = self.pos + span + half as u64 + 1;
            fill(
                &mut dec,
                &mut st.win,
                ch,
                &mut st.off,
                &mut st.len,
                &mut st.start,
                &mut st.eof,
                (&mut st.base_prev, &mut st.base_cur),
                &mut st.duration,
                looping,
                lo,
                hi,
            );
            let end = st.start + st.len as u64;
            for i in f..f + b {
                if st.eof && self.pos >= end {
                    self.done = true;
                    break;
                }
                let (l, r) = match &kernel {
                    None => st.frame(self.pos as i64),
                    Some(k) => {
                        k.coefs(self.frac, &mut c);
                        let j0 = self.pos as i64 - k.half as i64 + 1;
                        if j0 >= st.start as i64 && (j0 as u64 + taps as u64) <= end {
                            let a = (st.off + (j0 as u64 - st.start) as usize) * ch;
                            dot(&c[..taps], &st.win[a..a + taps * ch], ch)
                        } else {
                            for t in 0..taps {
                                let (a, b2) = st.frame(j0 + t as i64);
                                gather[2 * t] = a;
                                gather[2 * t + 1] = b2;
                            }
                            dot(&c[..taps], &gather[..2 * taps], 2)
                        }
                    }
                };
                mix[2 * i] += l * g;
                mix[2 * i + 1] += r * g;
                let (fr, carry) = self.frac.overflowing_add(self.step_frac);
                self.frac = fr;
                self.pos += self.step_int + carry as u64;
            }
            if st.eof && self.pos >= st.start + st.len as u64 {
                self.done = true;
            }
            f += b;
        }
    }
}

/// A client's master gain, effects, song and track, and when it was last heard from.
pub struct Client {
    pub gain: f32,
    pub effects: Vec<Voice>,
    pub song: Option<Voice>,
    pub track: Option<Voice>,
    pub last_seen: u64,
}

pub struct Mixer {
    clients: HashMap<String, Client>,
    seq: u64,
    mix: Box<[f32]>,
    trash: Vec<Voice>,
}

impl Default for Mixer {
    fn default() -> Mixer {
        Mixer::new()
    }
}

/// Moves the voices `dead` picks from `v` to `trash`.
fn sweep(v: &mut Vec<Voice>, trash: &mut Vec<Voice>, dead: impl Fn(&Voice) -> bool) {
    let mut i = 0;
    while i < v.len() {
        if dead(&v[i]) {
            trash.push(v.swap_remove(i));
        } else {
            i += 1;
        }
    }
}

fn clip(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

impl Mixer {
    pub fn new() -> Mixer {
        Mixer { clients: HashMap::new(), seq: 0, mix: vec![0.0f32; CHUNK * 2].into_boxed_slice(), trash: Vec::new() }
    }

    fn client(&mut self, client: &str, now: u64) -> &mut Client {
        self.clients.entry(client.to_string()).or_insert_with(|| Client {
            gain: 1.0,
            effects: Vec::new(),
            song: None,
            track: None,
            last_seen: now,
        })
    }

    /// The voices the control side removed since the last call: drop them outside the lock.
    pub fn take_trash(&mut self) -> Vec<Voice> {
        std::mem::take(&mut self.trash)
    }

    /// Keep-alive: alive(), play() and song() all count.
    pub fn touch(&mut self, client: &str, now: u64) {
        self.client(client, now).last_seen = now;
    }

    pub fn set_gain(&mut self, client: &str, gain: f32, now: u64) {
        self.client(client, now).gain = gain;
    }

    /// Starts an effect. Past MAX_EFFECTS for its client the client's oldest makes room, and past
    /// MAX_EFFECTS_ALL the oldest anywhere.
    pub fn play(&mut self, mut voice: Voice, now: u64) {
        let name = voice.client.clone();
        self.touch(&name, now);
        let trash = &mut self.trash;
        for c in self.clients.values_mut() {
            sweep(&mut c.effects, trash, |v| v.done);
        }
        let c = self.clients.get_mut(&name).expect("touched");
        while c.effects.len() >= MAX_EFFECTS {
            let oldest = (0..c.effects.len()).min_by_key(|&i| c.effects[i].seq).unwrap_or(0);
            self.trash.push(c.effects.remove(oldest));
        }
        loop {
            let total: usize = self.clients.values().map(|c| c.effects.len()).sum();
            if total < MAX_EFFECTS_ALL {
                break;
            }
            let oldest = self
                .clients
                .iter()
                .flat_map(|(k, c)| c.effects.iter().enumerate().map(move |(i, v)| (v.seq, k.clone(), i)))
                .min();
            match oldest {
                Some((_, k, i)) => {
                    let v = self.clients.get_mut(&k).expect("listed").effects.remove(i);
                    self.trash.push(v);
                }
                None => break,
            }
        }
        self.seq += 1;
        voice.seq = self.seq;
        self.clients.get_mut(&name).expect("touched").effects.push(voice);
    }

    /// Starts (or replaces) the client's song.
    pub fn song(&mut self, voice: Voice, now: u64) {
        let c = self.client(&voice.client.clone(), now);
        c.last_seen = now;
        if let Some(old) = c.song.replace(voice) {
            self.trash.push(old);
        }
    }

    /// Starts (or replaces) the client's track. A track needs no keep-alive.
    pub fn track(&mut self, voice: Voice, now: u64) {
        let c = self.client(&voice.client.clone(), now);
        if let Some(old) = c.track.replace(voice) {
            self.trash.push(old);
        }
    }

    pub fn track_mut(&mut self, client: &str) -> Option<&mut Voice> {
        self.clients.get_mut(client).and_then(|c| c.track.as_mut())
    }

    pub fn stop_song(&mut self, client: &str) {
        if let Some(c) = self.clients.get_mut(client) {
            if let Some(v) = c.song.take() {
                self.trash.push(v);
            }
        }
    }

    pub fn stop_track(&mut self, client: &str) {
        if let Some(c) = self.clients.get_mut(client) {
            if let Some(v) = c.track.take() {
                self.trash.push(v);
            }
        }
    }

    /// Stops the client's effects, song and track.
    pub fn stop_all(&mut self, client: &str) {
        self.stop_song(client);
        self.stop_track(client);
        if let Some(c) = self.clients.get_mut(client) {
            self.trash.append(&mut c.effects);
        }
    }

    /// Stops everything of a client and forgets it (its gain too).
    pub fn remove_client(&mut self, client: &str) {
        if let Some(mut c) = self.clients.remove(client) {
            self.trash.append(&mut c.effects);
            self.trash.extend(c.song.take());
            self.trash.extend(c.track.take());
        }
    }

    /// Stops every voice that plays this sound id (the id was replaced).
    pub fn stop_id(&mut self, id: &str) {
        let trash = &mut self.trash;
        for c in self.clients.values_mut() {
            sweep(&mut c.effects, trash, |v| v.id == id);
            if c.song.as_ref().map_or(false, |s| s.id == id) {
                trash.extend(c.song.take());
            }
            if c.track.as_ref().map_or(false, |s| s.id == id) {
                trash.extend(c.track.take());
            }
        }
    }

    /// Control side: stops expired songs and drops finished effects and songs. A finished track stays,
    /// so its position still answers, until it is replaced or stopped.
    pub fn tick(&mut self, now: u64) {
        let trash = &mut self.trash;
        for c in self.clients.values_mut() {
            sweep(&mut c.effects, trash, |v| v.done);
            let expired = now.saturating_sub(c.last_seen) >= KEEP_ALIVE_MS;
            if expired || c.song.as_ref().map_or(false, |s| s.done) {
                trash.extend(c.song.take());
            }
        }
    }

    /// Voices that still make sound: effects plus songs (tracks are counted by `tracks`).
    pub fn voices(&self) -> usize {
        self.clients
            .values()
            .map(|c| c.effects.iter().filter(|v| !v.done).count() + c.song.as_ref().map_or(0, |s| !s.done as usize))
            .sum()
    }

    /// Tracks playing now (not paused, not ended).
    pub fn tracks(&self) -> usize {
        self.clients.values().filter(|c| c.track.as_ref().map_or(false, |t| t.playing())).count()
    }

    /// Everything that keeps the device running.
    pub fn sounding(&self) -> usize {
        self.voices() + self.tracks()
    }

    /// Songs and tracks that decode a file.
    pub fn streams(&self) -> usize {
        self.clients
            .values()
            .map(|c| c.song.as_ref().map_or(0, |v| v.is_stream() as usize) + c.track.as_ref().map_or(0, |v| v.is_stream() as usize))
            .sum()
    }

    /// Whether the client's song (or track) decodes a file.
    pub fn slot_is_stream(&self, client: &str, track: bool) -> bool {
        self.clients
            .get(client)
            .and_then(|c| if track { c.track.as_ref() } else { c.song.as_ref() })
            .map_or(false, |v| v.is_stream())
    }

    pub fn effect_ids(&self) -> Vec<String> {
        let mut v: Vec<(u64, String)> =
            self.clients.values().flat_map(|c| c.effects.iter().filter(|v| !v.done).map(|v| (v.seq, v.id.clone()))).collect();
        v.sort();
        v.into_iter().map(|(_, id)| id).collect()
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
        for c in self.clients.values_mut() {
            if now.saturating_sub(c.last_seen) >= KEEP_ALIVE_MS {
                if let Some(song) = c.song.as_mut() {
                    song.done = true;
                }
            }
        }
        let mut at = 0;
        while at < frames {
            let n = CHUNK.min(frames - at);
            let mix = &mut self.mix[..2 * n];
            mix.iter_mut().for_each(|s| *s = 0.0);
            for c in self.clients.values_mut() {
                let master = c.gain;
                for v in c.effects.iter_mut() {
                    let g = v.gain * master;
                    v.add(mix, n, g);
                }
                if let Some(v) = c.song.as_mut() {
                    let g = v.gain * master;
                    v.add(mix, n, g);
                }
                if let Some(v) = c.track.as_mut() {
                    let g = v.gain * master;
                    v.add(mix, n, g);
                }
            }
            for f in 0..n {
                let o = &mut out[(at + f) * channels..(at + f + 1) * channels];
                if channels == 1 {
                    o[0] = clip((mix[2 * f] + mix[2 * f + 1]) * 0.5);
                } else {
                    o[0] = clip(mix[2 * f]);
                    o[1] = clip(mix[2 * f + 1]);
                    for s in o[2..].iter_mut() {
                        *s = 0.0;
                    }
                }
            }
            at += n;
        }
        for s in out[frames * channels..].iter_mut() {
            *s = 0.0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(v: &[i16]) -> Pcm {
        Pcm::new(PcmData::I16(Arc::from(v.to_vec().into_boxed_slice())), 1, 48000)
    }

    fn pcm_at(v: &[i16], rate: u32) -> Pcm {
        Pcm::new(PcmData::I16(Arc::from(v.to_vec().into_boxed_slice())), 1, rate)
    }

    fn voice(id: &str, p: Pcm, gain: f32, looping: bool) -> Voice {
        let client = id.split(':').next().unwrap().to_string();
        Voice::pcm(id, &client, p, 48000, None, gain, looping)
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
        m.play(voice("a:x", pcm(&[0, 16384, -16384, 32767]), 1.0, false), 0);
        let out = mono(&mut m, 6, 0);
        assert!(close(&out, &[0.0, 0.5, -0.5, 32767.0 / 32768.0, 0.0, 0.0]), "{out:?}");
        assert_eq!(m.voices(), 0, "done after its last sample");
    }

    #[test]
    fn same_rate_is_bit_exact() {
        // no resampling at the device rate: every sample comes out as it went in
        let samples: Vec<i16> = (0..5000).map(|i| ((i * 7919) % 65536 - 32768) as i16).collect();
        let mut m = Mixer::new();
        m.play(voice("a:x", pcm(&samples), 1.0, false), 0);
        let mut out = vec![0.0f32; 2 * 5000];
        m.render(&mut out, 2, 0);
        for (i, &s) in samples.iter().enumerate() {
            assert_eq!(out[2 * i], s as f32 / 32768.0, "frame {i}");
            assert_eq!(out[2 * i + 1], s as f32 / 32768.0);
        }
    }

    #[test]
    fn rate_sets_the_length() {
        // a sound lasts len * device_rate / rate device frames (one more when the fixed-point step
        // rounds down)
        for (rate, len, frames) in [(8000u32, 100usize, 600usize), (16000, 160, 480), (24000, 3, 6), (48000, 10, 10), (44100, 441, 480), (96000, 960, 480)] {
            let mut m = Mixer::new();
            m.play(Voice::pcm("a:x", "a", pcm_at(&vec![8192; len], rate), 48000, None, 1.0, false), 0);
            let out = mono(&mut m, frames + 50, 0);
            let sounding = out.iter().filter(|&&s| s != 0.0).count();
            assert!(sounding == frames || sounding == frames + 1, "rate {rate}, {len} samples: {sounding} frames");
        }
    }

    #[test]
    fn resampled_constant_stays_constant() {
        // rows sum to 1: a constant comes out as the same constant once the start has passed
        for rate in [8000u32, 22050, 44100, 96000, 192000] {
            let mut m = Mixer::new();
            m.play(Voice::pcm("a:x", "a", pcm_at(&vec![8192; rate as usize], rate), 48000, None, 1.0, false), 0);
            let out = mono(&mut m, 24000, 0);
            for &s in &out[2000..20000] {
                assert!((s - 0.25).abs() < 1e-4, "rate {rate}: {s}");
            }
        }
    }

    #[test]
    fn gains_sum_and_clip() {
        let mut m = Mixer::new();
        m.set_gain("a", 0.5, 0);
        m.play(voice("a:x", pcm(&[16384; 4]), 0.5, false), 0);
        let out = mono(&mut m, 2, 0);
        assert!(close(&out, &[0.125, 0.125]), "effect gain x client gain: {out:?}");

        let mut m = Mixer::new();
        for i in 0..4 {
            m.play(voice(&format!("a:{i}"), pcm(&[24576; 4]), 1.0, false), 0);
        }
        let out = mono(&mut m, 2, 0);
        assert!(close(&out, &[1.0, 1.0]), "clipped at 1: {out:?}");
        let mut m = Mixer::new();
        m.play(voice("a:0", pcm(&[-32768; 4]), 1.0, false), 0);
        m.play(voice("a:1", pcm(&[-32768; 4]), 1.0, false), 0);
        assert!(close(&mono(&mut m, 2, 0), &[-1.0, -1.0]), "clipped at -1");
    }

    #[test]
    fn stereo_copies_the_mix() {
        let mut m = Mixer::new();
        m.play(voice("a:x", pcm(&[16384, -16384]), 1.0, false), 0);
        let mut out = vec![9.0f32; 6];
        m.render(&mut out, 2, 0);
        assert!(close(&out, &[0.5, 0.5, -0.5, -0.5, 0.0, 0.0]), "{out:?}");
    }

    #[test]
    fn stereo_sources_keep_their_sides() {
        let data: Arc<[f32]> = Arc::from(vec![0.5f32, -0.25, 0.1, 0.2].into_boxed_slice());
        let mut m = Mixer::new();
        m.play(Voice::pcm("a:x", "a", Pcm::new(PcmData::F32(data), 2, 48000), 48000, None, 1.0, false), 0);
        let mut out = vec![9.0f32; 6];
        m.render(&mut out, 2, 0);
        assert!(close(&out, &[0.5, -0.25, 0.1, 0.2, 0.0, 0.0]), "{out:?}");
        // and a mono device gets the average
        let data: Arc<[f32]> = Arc::from(vec![0.5f32, -0.25].into_boxed_slice());
        let mut m = Mixer::new();
        m.play(Voice::pcm("a:x", "a", Pcm::new(PcmData::F32(data), 2, 48000), 48000, None, 1.0, false), 0);
        assert!(close(&mono(&mut m, 2, 0), &[0.125, 0.0]));
    }

    #[test]
    fn looping_song_wraps() {
        let mut m = Mixer::new();
        m.song(voice("a:s", pcm(&[0, 16384, -16384]), 1.0, true), 0);
        let out = mono(&mut m, 8, 0);
        assert!(close(&out, &[0.0, 0.5, -0.5, 0.0, 0.5, -0.5, 0.0, 0.5]), "{out:?}");
        assert_eq!(m.voices(), 1);
    }

    #[test]
    fn effect_cap_replaces_the_clients_oldest() {
        let mut m = Mixer::new();
        for i in 0..9 {
            m.play(voice(&format!("a:{i}"), pcm(&[1; 1000]), 1.0, false), i);
        }
        assert_eq!(m.voices(), MAX_EFFECTS);
        let ids = m.effect_ids();
        assert!(!ids.contains(&"a:0".to_string()), "the oldest made room: {ids:?}");
        assert!(ids.contains(&"a:8".to_string()));
        // another client has its own 8
        for i in 0..8 {
            m.play(voice(&format!("b:{i}"), pcm(&[1; 1000]), 1.0, false), 10 + i);
        }
        assert_eq!(m.voices(), 2 * MAX_EFFECTS, "b took nothing from a");
        // finished voices don't count against the cap
        let mut m = Mixer::new();
        for i in 0..8 {
            m.play(voice(&format!("a:{i}"), pcm(&[1; 2]), 1.0, false), 0);
        }
        mono(&mut m, 4, 0);
        m.play(voice("a:new", pcm(&[1; 1000]), 1.0, false), 0);
        assert_eq!(m.effect_ids(), vec!["a:new".to_string()]);
    }

    #[test]
    fn effect_cap_in_all() {
        let mut m = Mixer::new();
        for c in 0..10 {
            for i in 0..8 {
                m.play(voice(&format!("c{c}:{i}"), pcm(&[1; 1000]), 1.0, false), 0);
            }
        }
        assert_eq!(m.voices(), MAX_EFFECTS_ALL);
        let ids = m.effect_ids();
        assert!(!ids.contains(&"c0:0".to_string()) && ids.contains(&"c9:7".to_string()), "the oldest anywhere made room");
    }

    #[test]
    fn one_song_per_client() {
        let mut m = Mixer::new();
        m.song(voice("a:one", pcm(&[1; 100]), 1.0, true), 0);
        m.song(voice("b:one", pcm(&[1; 100]), 1.0, true), 0);
        m.song(voice("a:two", pcm(&[1; 100]), 1.0, true), 0);
        assert_eq!(m.song_id("a").as_deref(), Some("a:two"));
        assert_eq!(m.song_id("b").as_deref(), Some("b:one"));
        assert_eq!(m.voices(), 2);
        assert_eq!(m.take_trash().len(), 1, "the replaced song waits in the trash");
        m.stop_song("a");
        assert_eq!(m.song_id("a"), None);
        assert_eq!(m.song_id("b").as_deref(), Some("b:one"));
    }

    #[test]
    fn keep_alive_expiry() {
        let mut m = Mixer::new();
        m.song(voice("a:s", pcm(&[1; 100]), 1.0, true), 1000);
        m.song(voice("b:s", pcm(&[1; 100]), 1.0, true), 1000);
        m.tick(3999);
        assert_eq!(m.voices(), 2, "2999 ms of silence: still playing");
        m.touch("a", 3500);
        m.tick(4000);
        assert_eq!(m.song_id("a").as_deref(), Some("a:s"));
        assert_eq!(m.song_id("b"), None, "b went quiet for 3 s");
        // the callback stops it too, without the control side
        mono(&mut m, 4, 6500);
        assert_eq!(m.song_id("a"), None);
        // effects and tracks are not keep-alive bound
        m.play(voice("a:fx", pcm(&[1; 100]), 1.0, false), 7000);
        m.track(voice("a:t", pcm(&[1; 100]), 1.0, true), 7000);
        m.tick(20000);
        assert_eq!(m.effect_ids(), vec!["a:fx".to_string()]);
        assert_eq!(m.tracks(), 1);
    }

    #[test]
    fn tracks_pause_and_stay_when_ended() {
        let mut m = Mixer::new();
        m.track(voice("a:t", pcm(&[8192; 10]), 1.0, false), 0);
        assert_eq!((m.voices(), m.tracks(), m.sounding()), (0, 1, 1));
        m.track_mut("a").unwrap().set_paused(true);
        assert_eq!(m.tracks(), 0);
        assert!(mono(&mut m, 4, 0).iter().all(|&s| s == 0.0), "paused: silent");
        assert_eq!(m.track_mut("a").unwrap().position(), 0, "and not advancing");
        m.track_mut("a").unwrap().set_paused(false);
        let out = mono(&mut m, 12, 0);
        assert_eq!(out.iter().filter(|&&s| s != 0.0).count(), 10);
        m.tick(100_000);
        let t = m.track_mut("a").expect("an ended track stays");
        assert!(t.done());
        assert_eq!((t.position(), t.duration()), (10, 10));
        assert_eq!(m.sounding(), 0);
        m.stop_track("a");
        assert!(m.track_mut("a").is_none());
    }

    #[test]
    fn stop_all_and_remove_are_per_client() {
        let mut m = Mixer::new();
        for c in ["a", "b"] {
            m.play(voice(&format!("{c}:fx"), pcm(&[1; 100]), 1.0, false), 0);
            m.song(voice(&format!("{c}:s"), pcm(&[1; 100]), 1.0, true), 0);
            m.track(voice(&format!("{c}:t"), pcm(&[1; 100]), 1.0, true), 0);
        }
        m.stop_all("a");
        assert_eq!(m.effect_ids(), vec!["b:fx".to_string()]);
        assert_eq!(m.song_id("a"), None);
        assert!(m.track_mut("a").is_none());
        assert_eq!(m.song_id("b").as_deref(), Some("b:s"));
        assert_eq!(m.tracks(), 1);
        m.set_gain("b", 0.25, 0);
        m.remove_client("b");
        assert_eq!(m.sounding(), 0);
        assert_eq!(m.client_names().count(), 1, "only a is left");
    }

    #[test]
    fn stop_id_stops_its_voices() {
        let mut m = Mixer::new();
        m.play(voice("a:x", pcm(&[1; 100]), 1.0, false), 0);
        m.play(voice("a:y", pcm(&[1; 100]), 1.0, false), 0);
        m.song(voice("a:x", pcm(&[1; 100]), 1.0, true), 0);
        m.track(voice("a:x", pcm(&[1; 100]), 1.0, true), 0);
        m.stop_id("a:x");
        assert_eq!(m.effect_ids(), vec!["a:y".to_string()]);
        assert_eq!(m.song_id("a"), None);
        assert!(m.track_mut("a").is_none());
    }

    #[test]
    fn odd_output_shapes() {
        let mut m = Mixer::new();
        m.play(voice("a:x", pcm(&[16384; 5000]), 1.0, true), 0);
        // longer than one mix chunk, and a trailing partial frame
        let mut out = vec![9.0f32; 2 * 3000 + 1];
        m.render(&mut out, 2, 0);
        assert!(out[..6000].iter().all(|&s| s == 0.5));
        assert_eq!(out[6000], 0.0);
        let mut out = vec![9.0f32; 4 * 10];
        m.render(&mut out, 4, 0);
        assert_eq!(&out[..4], &[0.5, 0.5, 0.0, 0.0]);
    }
}
