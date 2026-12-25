//! The API behind the module's methods: the sound table (uploads), limits, and the calls that
//! start, stop, pause and move voices. Every reply is a JSON object; errors are `{"ok":false,"why":"…"}`.
//!
//! Uploads are decoded and appended here, outside the mixer lock. A PCM sound becomes immutable
//! samples at end(), and only then can it play. A file is checked and measured at end(): a short one
//! (MEMORY_SECONDS or less) is decoded into memory then and plays like PCM; a longer one keeps its
//! compressed bytes and each song or track that plays it opens its own decoder.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::{json, Value};

use crate::b64;
use crate::decode::{sane, sniff, Decoder, Format};
use crate::device::{lock, Backend, Clock, Output, Shared, DEFAULT_RATE};
use crate::ids::{parse_id, valid_client};
use crate::mixer::{Mixer, Pcm, PcmData, Stream, Voice};
use crate::resample::Kernel;

pub const VERSION: &str = "0.2.0";
/// A part of an upload, in base64 characters.
pub const MAX_PART_CHARS: usize = 262_144;
/// PCM samples in memory in all, across every client (64M = 64 x 2^20; a stereo frame is 2 samples).
pub const MAX_LOADED: usize = 64 * 1024 * 1024;
/// One PCM sound lasts at most this long at its own rate.
pub const MAX_SECONDS: usize = 600;
pub const MIN_RATE: u32 = 8000;
pub const MAX_RATE: u32 = 192_000;
/// One file, in bytes (256 MB).
pub const MAX_FILE_BYTES: usize = 256 * 1024 * 1024;
/// One MP3 file, in bytes (32 MB). dr_mp3 resets its decoder at each damaged frame, so a hostile MP3
/// of tiny free-format frames costs end() far more time a byte than any other file.
pub const MAX_MP3_BYTES: usize = 32 * 1024 * 1024;
/// Compressed file bytes in memory in all (512 MB).
pub const MAX_FILE_BYTES_ALL: usize = 512 * 1024 * 1024;
/// Files this long or shorter are decoded into memory at end().
pub const MEMORY_SECONDS: f64 = 30.0;
/// The longest length a file's header is believed for, in frames (about 66 days at 192 kHz). A header
/// can claim any 64-bit count; a longer claim is cut to this, so that positions cannot overflow, and a
/// stream learns its real length when it reaches the end.
pub const MAX_FRAMES: u64 = 1 << 40;
/// A file whose header gives no length is measured by decoding it, at most this many samples (all its
/// channels counted). Decoding costs time per sample, and a few KB of FLAC can hold hours of silence.
pub const COUNT_SAMPLES: u64 = 1 << 26;
/// Songs and tracks that decode a file, in all.
pub const MAX_STREAMS: usize = 16;
/// Resampler tables kept for reuse.
const MAX_KERNELS: usize = 16;
pub const FORMATS: [&str; 7] = ["s16", "s24", "f32", "wav", "flac", "mp3", "vorbis"];

/// The limits in force (the constants above; the tests shrink some).
#[derive(Clone, Copy)]
pub struct Limits {
    pub loaded: usize,
    pub file_bytes: usize,
    pub mp3_bytes: usize,
    pub file_bytes_all: usize,
    pub memory_seconds: f64,
    pub streams: usize,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            loaded: MAX_LOADED,
            file_bytes: MAX_FILE_BYTES,
            mp3_bytes: MAX_MP3_BYTES,
            file_bytes_all: MAX_FILE_BYTES_ALL,
            memory_seconds: MEMORY_SECONDS,
            streams: MAX_STREAMS,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PcmFormat {
    S16,
    S24,
    F32,
}

impl PcmFormat {
    fn parse(s: &str) -> Option<PcmFormat> {
        match s {
            "s16" => Some(PcmFormat::S16),
            "s24" => Some(PcmFormat::S24),
            "f32" => Some(PcmFormat::F32),
            _ => None,
        }
    }

    fn bytes(self) -> usize {
        match self {
            PcmFormat::S16 => 2,
            PcmFormat::S24 => 3,
            PcmFormat::F32 => 4,
        }
    }
}

enum Samples {
    I16(Vec<i16>),
    F32(Vec<f32>),
}

impl Samples {
    fn len(&self) -> usize {
        match self {
            Samples::I16(v) => v.len(),
            Samples::F32(v) => v.len(),
        }
    }
}

/// A PCM upload in progress; `carry` holds the bytes of a sample whose rest is in the next part.
struct PcmBuild {
    format: PcmFormat,
    channels: usize,
    samples: Samples,
    carry: Vec<u8>,
}

impl PcmBuild {
    fn push(&mut self, b: &[u8]) {
        match (&mut self.samples, self.format) {
            (Samples::I16(v), _) => v.push(i16::from_le_bytes([b[0], b[1]])),
            (Samples::F32(v), PcmFormat::S24) => {
                v.push((i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8) as f32 * (1.0 / 8_388_608.0))
            }
            (Samples::F32(v), _) => v.push(sane(f32::from_le_bytes([b[0], b[1], b[2], b[3]]))),
        }
    }
}

/// A compressed file that plays by decoding (a song's or track's own decoder each time).
pub struct FileData {
    bytes: Arc<Vec<u8>>,
    format: Format,
    rate: u32,
    frames: u64,
}

enum Data {
    /// PCM being uploaded.
    Pcm(PcmBuild),
    /// A file being uploaded.
    File(Vec<u8>),
    /// Ended, in memory.
    Sound(Pcm),
    /// Ended, compressed.
    Stream(Arc<FileData>),
}

struct Sound {
    rate: u32,
    data: Data,
    /// A file's end() reply, given again by a later end().
    info: Option<Value>,
}

impl Sound {
    fn samples(&self) -> usize {
        match &self.data {
            Data::Pcm(b) => b.samples.len(),
            Data::Sound(p) => p.samples(),
            _ => 0,
        }
    }

    fn bytes(&self) -> usize {
        match &self.data {
            Data::File(v) => v.len(),
            Data::Stream(f) => f.bytes.len(),
            _ => 0,
        }
    }
}

/// An ended sound, ready for a voice.
enum Ended {
    Pcm(Pcm),
    File(Arc<FileData>),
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
    detached_rate: u32,
    sounds: HashMap<String, Sound>,
    loaded: usize,
    loaded_bytes: usize,
    kernels: HashMap<(u32, u32), Arc<Kernel>>,
    limits: Limits,
}

fn fail(why: &str) -> Value {
    json!({ "ok": false, "why": why })
}

fn ok() -> Value {
    json!({ "ok": true })
}

/// A rate: plain digits without a leading zero, 8000-192000.
fn parse_rate(s: &str) -> Option<u32> {
    if s.is_empty() || s.len() > 6 || s.starts_with('0') || !s.bytes().all(|c| c.is_ascii_digit()) {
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

/// Seconds: a decimal number, 0 or more.
fn parse_seconds(s: &str) -> Option<f64> {
    if s.is_empty() || s.len() > 32 || !s.bytes().all(|c| c.is_ascii_digit() || c == b'.') {
        return None;
    }
    s.parse::<f64>().ok().filter(|x| x.is_finite() && *x >= 0.0)
}

/// Whether a file upload is an MP3, from its first bytes: `v` so far, then `more`. This is the
/// sniff() that end() decides by; a head too short for it (an ID3 tag needs 10 bytes) is read
/// together with the new part.
fn is_mp3(v: &[u8], more: &[u8]) -> bool {
    let head = if v.len() >= 4096 { sniff(v) } else { sniff(&[v, more].concat()) };
    head == Ok(Format::Mp3)
}

fn secs(frames: u64, rate: u32) -> String {
    format!("{:.3}", frames as f64 / rate.max(1) as f64)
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
        Engine {
            shared,
            output,
            detached_rate: DEFAULT_RATE,
            sounds: HashMap::new(),
            loaded: 0,
            loaded_bytes: 0,
            kernels: HashMap::new(),
            limits: Limits::default(),
        }
    }

    /// Tests and the fuzz harness: a detached engine whose "device" runs at `rate`.
    #[cfg(any(test, fuzzing))]
    pub fn detached_at(rate: u32, clock: Clock) -> Engine {
        let mut e = Engine::with_clock(Mode::Detached, clock);
        e.detached_rate = rate;
        e
    }

    #[cfg(any(test, fuzzing))]
    pub fn set_limits(&mut self, limits: Limits) {
        self.limits = limits;
    }

    fn now(&self) -> u64 {
        self.shared.clock.now_ms()
    }

    fn backend(&self) -> Backend {
        self.output.as_ref().map_or(Backend::Null, |o| o.backend())
    }

    fn rate(&self) -> u32 {
        self.output.as_ref().map_or(self.detached_rate, |o| o.rate())
    }

    /// Runs `f` on the mixer, then drops whatever it removed after the lock is released.
    fn mix<R>(&self, f: impl FnOnce(&mut Mixer) -> R) -> R {
        let (r, trash) = {
            let mut m = lock(&self.shared.mixer);
            let r = f(&mut m);
            (r, m.take_trash())
        };
        drop(trash);
        r
    }

    /// The resampler from `src` to the device rate (None when they match), shared by every voice
    /// at that rate.
    fn kernel(&mut self, src: u32) -> Option<Arc<Kernel>> {
        let dst = self.rate();
        if src == dst {
            return None;
        }
        if let Some(k) = self.kernels.get(&(src, dst)) {
            return Some(Arc::clone(k));
        }
        if self.kernels.len() >= MAX_KERNELS {
            self.kernels.retain(|_, k| Arc::strong_count(k) > 1);
        }
        let k = Arc::new(Kernel::new(src, dst));
        self.kernels.insert((src, dst), Arc::clone(&k));
        Some(k)
    }

    /// Keep-alive expiry and dropping finished voices, on every call (the housekeeping thread
    /// does it too while a device is open).
    fn tick(&self) {
        let now = self.now();
        self.mix(|m| m.tick(now));
    }

    fn wake(&self) {
        if let Some(o) = &self.output {
            o.wake(&self.shared);
        }
    }

    pub fn version(&mut self) -> Value {
        json!({
            "version": VERSION,
            "backend": self.backend().name(),
            "rate": self.rate().to_string(),
            "formats": FORMATS,
        })
    }

    /// Removes a sound and stops whatever plays it.
    fn forget(&mut self, id: &str) {
        if let Some(old) = self.sounds.remove(id) {
            self.loaded -= old.samples();
            self.loaded_bytes -= old.bytes();
            // Whatever played the old sound stops with it (dropped here, not in the callback).
            self.mix(|m| m.stop_id(id));
        }
    }

    pub fn begin(&mut self, id: &str, rate: &str) -> Value {
        self.begin2(id, rate, "1", "s16")
    }

    pub fn begin2(&mut self, id: &str, rate: &str, channels: &str, format: &str) -> Value {
        self.tick();
        if parse_id(id).is_none() {
            return fail("bad id");
        }
        let Some(rate) = parse_rate(rate) else { return fail("bad rate (8000 to 192000)") };
        let channels = match channels {
            "1" => 1,
            "2" => 2,
            _ => return fail("bad channels (1 or 2)"),
        };
        let Some(format) = PcmFormat::parse(format) else { return fail("bad format (s16, s24 or f32)") };
        self.forget(id);
        let samples = if format == PcmFormat::S16 { Samples::I16(Vec::new()) } else { Samples::F32(Vec::new()) };
        let build = PcmBuild { format, channels, samples, carry: Vec::new() };
        self.sounds.insert(id.to_string(), Sound { rate, data: Data::Pcm(build), info: None });
        ok()
    }

    pub fn begin_file(&mut self, id: &str) -> Value {
        self.tick();
        if parse_id(id).is_none() {
            return fail("bad id");
        }
        self.forget(id);
        self.sounds.insert(id.to_string(), Sound { rate: 0, data: Data::File(Vec::new()), info: None });
        ok()
    }

    pub fn append(&mut self, id: &str, part: &str) -> Value {
        if parse_id(id).is_none() {
            return fail("bad id");
        }
        if part.len() > MAX_PART_CHARS {
            return fail("part too big (at most 262144 base64 characters)");
        }
        let limits = self.limits;
        let Engine { sounds, loaded, loaded_bytes, .. } = self;
        let Some(sound) = sounds.get_mut(id) else { return fail("no such sound (begin it first)") };
        let rate = sound.rate as usize;
        match &mut sound.data {
            Data::Pcm(build) => {
                let bytes = match b64::decode(part) {
                    Ok(b) => b,
                    Err(why) => return fail(why),
                };
                let bps = build.format.bytes();
                let new = (build.carry.len() + bytes.len()) / bps;
                if build.samples.len() + new > MAX_SECONDS * rate * build.channels {
                    return fail("sound too long (at most 10 minutes at its rate)");
                }
                if *loaded + new > limits.loaded {
                    return fail(&format!("too much loaded ({} samples in all)", limits.loaded));
                }
                match &mut build.samples {
                    Samples::I16(v) => v.reserve(new),
                    Samples::F32(v) => v.reserve(new),
                }
                let mut rest: &[u8] = &bytes;
                if !build.carry.is_empty() {
                    let need = bps - build.carry.len();
                    if rest.len() < need {
                        build.carry.extend_from_slice(rest);
                        rest = &[];
                    } else {
                        let mut one = std::mem::take(&mut build.carry);
                        one.extend_from_slice(&rest[..need]);
                        build.push(&one);
                        rest = &rest[need..];
                    }
                }
                let whole = rest.len() / bps * bps;
                for s in rest[..whole].chunks_exact(bps) {
                    build.push(s);
                }
                build.carry.extend_from_slice(&rest[whole..]);
                *loaded += new;
                json!({ "ok": true, "samples": build.samples.len().to_string() })
            }
            Data::File(v) => {
                let bytes = match b64::decode(part) {
                    Ok(b) => b,
                    Err(why) => return fail(why),
                };
                if v.len() + bytes.len() > limits.file_bytes {
                    return fail(&format!("file too big (at most {} bytes)", limits.file_bytes));
                }
                if v.len() + bytes.len() > limits.mp3_bytes && is_mp3(v, &bytes) {
                    return fail(&format!("MP3 files over {} MB are refused", limits.mp3_bytes >> 20));
                }
                if *loaded_bytes + bytes.len() > limits.file_bytes_all {
                    return fail(&format!("too many file bytes loaded ({} in all)", limits.file_bytes_all));
                }
                v.extend_from_slice(&bytes);
                *loaded_bytes += bytes.len();
                json!({ "ok": true, "bytes": v.len().to_string() })
            }
            _ => fail("sound already ended"),
        }
    }

    pub fn end(&mut self, id: &str) -> Value {
        if parse_id(id).is_none() {
            return fail("bad id");
        }
        let Some(sound) = self.sounds.get_mut(id) else { return fail("no such sound (begin it first)") };
        if let Some(info) = &sound.info {
            return info.clone();
        }
        match &mut sound.data {
            Data::Sound(p) => json!({ "ok": true, "samples": p.samples().to_string() }),
            Data::Stream(_) => json!({ "ok": true }),
            Data::Pcm(b) if !b.carry.is_empty() => match b.format {
                PcmFormat::S16 => fail("odd number of bytes (PCM16 has 2 bytes a sample)"),
                PcmFormat::S24 => fail("incomplete sample (s24 has 3 bytes a sample)"),
                PcmFormat::F32 => fail("incomplete sample (f32 has 4 bytes a sample)"),
            },
            Data::Pcm(b) if b.samples.len() % b.channels != 0 => {
                fail("incomplete frame (2 channels: an even number of samples)")
            }
            Data::Pcm(b) => {
                let data = match std::mem::replace(&mut b.samples, Samples::I16(Vec::new())) {
                    Samples::I16(v) => PcmData::I16(Arc::from(v.into_boxed_slice())),
                    Samples::F32(v) => PcmData::F32(Arc::from(v.into_boxed_slice())),
                };
                let pcm = Pcm::new(data, b.channels, sound.rate);
                let n = pcm.samples();
                sound.data = Data::Sound(pcm);
                json!({ "ok": true, "samples": n.to_string() })
            }
            Data::File(_) => self.end_file(id),
        }
    }

    /// end() of a file: sniff, open, measure; decode a short one into memory.
    fn end_file(&mut self, id: &str) -> Value {
        let limits = self.limits;
        let Some(sound) = self.sounds.get_mut(id) else { return fail("no such sound (begin it first)") };
        let Data::File(v) = &mut sound.data else { return fail("sound already ended") };
        let mut v = std::mem::take(v);
        v.shrink_to_fit();
        let bytes = Arc::new(v);
        let result = Engine::measure(&bytes, limits, self.loaded);
        let sound = self.sounds.get_mut(id).expect("still there");
        match result {
            Err(why) => {
                // keep the bytes: the client can append more, or begin again
                drop(bytes_back(&mut sound.data, bytes));
                fail(&why)
            }
            Ok((format, rate, channels, frames, decoded)) => {
                let in_memory = decoded.is_some();
                let frames = decoded.as_ref().map_or(frames, |d| (d.len() / channels) as u64);
                let info = json!({
                    "ok": true,
                    "format": format.name(),
                    "rate": rate.to_string(),
                    "channels": channels.to_string(),
                    "seconds": secs(frames, rate),
                    "stream": if in_memory { "0" } else { "1" },
                });
                sound.rate = rate;
                sound.info = Some(info.clone());
                match decoded {
                    Some(samples) => {
                        self.loaded_bytes -= bytes.len();
                        self.loaded += samples.len();
                        let pcm = Pcm::new(PcmData::F32(Arc::from(samples.into_boxed_slice())), channels, rate);
                        sound.data = Data::Sound(pcm);
                    }
                    None => {
                        sound.data = Data::Stream(Arc::new(FileData { bytes, format, rate, frames }));
                    }
                }
                info
            }
        }
    }

    /// A file's format, rate, channels and length in frames, plus its samples when it is short
    /// enough to keep decoded. Err: why it cannot play.
    #[allow(clippy::type_complexity)]
    fn measure(bytes: &Arc<Vec<u8>>, limits: Limits, loaded: usize) -> Result<(Format, u32, usize, u64, Option<Vec<f32>>), String> {
        let format = sniff(bytes)?;
        let mut dec = Decoder::open(Arc::clone(bytes), format)?;
        let (rate, channels) = (dec.rate, dec.channels);
        if !(MIN_RATE..=MAX_RATE).contains(&rate) {
            return Err(format!("unsupported rate {rate} (8000 to 192000)"));
        }
        let mut frames = dec.length().min(MAX_FRAMES);
        let mut buf = vec![0.0f32; 4096 * channels];
        if frames == 0 {
            // the decoder does not know: count by decoding, as far as COUNT_SAMPLES
            let most = COUNT_SAMPLES / dec.native_channels.max(1) as u64;
            loop {
                match dec.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => frames += n as u64,
                    Err(_) => return Err(format!("bad {} file (decoding failed)", format.name())),
                }
                if frames > most {
                    return Err(format!(
                        "the file's header gives no length, and it is too long to measure (at most {} s for this file)",
                        most / rate as u64
                    ));
                }
            }
            dec = Decoder::open(Arc::clone(bytes), format)?;
        }
        if frames == 0 {
            return Err("the file has no audio".into());
        }
        let short = frames as f64 / rate as f64 <= limits.memory_seconds;
        let fits = (frames as usize).saturating_mul(channels).saturating_add(loaded) <= limits.loaded;
        if !(short && fits) {
            return Ok((format, rate, channels, frames, None));
        }
        // decode it all, up to a little more than reported (a reported length can be short)
        let cap = (frames as usize + rate as usize) * channels;
        let mut out: Vec<f32> = Vec::with_capacity(frames as usize * channels);
        loop {
            match dec.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => out.extend(buf[..n * channels].iter().map(|&x| sane(x))),
                Err(_) => return Err(format!("bad {} file (decoding failed)", format.name())),
            }
            if out.len() >= cap {
                out.truncate(cap);
                break;
            }
        }
        if out.len() < channels {
            return Err("the file has no audio".into());
        }
        out.truncate(out.len() / channels * channels);
        if loaded + out.len() > limits.loaded {
            return Ok((format, rate, channels, frames, None));
        }
        Ok((format, rate, channels, frames, Some(out)))
    }

    /// The ended sound behind an id, for a new voice.
    fn ended(&self, id: &str) -> Result<Ended, Value> {
        match self.sounds.get(id) {
            None => Err(fail("no such sound")),
            Some(Sound { data: Data::Sound(p), .. }) => Ok(Ended::Pcm(p.clone())),
            Some(Sound { data: Data::Stream(f), .. }) => Ok(Ended::File(Arc::clone(f))),
            Some(_) => Err(fail("sound not ended")),
        }
    }

    /// A song's or track's voice for an ended sound (a file opens its own decoder).
    fn voice(&mut self, id: &str, client: &str, sound: Ended, looping: bool, track: bool) -> Result<Voice, Value> {
        let rate = self.rate();
        match sound {
            Ended::Pcm(p) => {
                let k = self.kernel(p.rate);
                Ok(Voice::pcm(id, client, p, rate, k, 1.0, looping))
            }
            Ended::File(f) => {
                let limit = self.limits.streams;
                let full = self.mix(|m| m.streams() >= limit && !m.slot_is_stream(client, track));
                if full {
                    return Err(fail(&format!("too many files playing ({limit} songs and tracks in all)")));
                }
                let dec = Decoder::open(Arc::clone(&f.bytes), f.format).map_err(|why| fail(&why))?;
                let k = self.kernel(f.rate);
                Ok(Voice::stream(id, client, Stream::new(dec, f.frames), f.rate, rate, k, 1.0, looping))
            }
        }
    }

    pub fn play(&mut self, id: &str, gain: &str) -> Value {
        self.tick();
        let Some((client, _)) = parse_id(id) else { return fail("bad id") };
        let Some(gain) = parse_unit(gain) else { return fail("bad gain (0 to 1)") };
        let pcm = match self.ended(id) {
            Ok(Ended::Pcm(p)) => p,
            Ok(Ended::File(_)) => return fail("a long file plays with song() or track(), not play()"),
            Err(e) => return e,
        };
        let now = self.now();
        let k = self.kernel(pcm.rate);
        let voice = Voice::pcm(id, client, pcm, self.rate(), k, gain, false);
        self.mix(|m| m.play(voice, now));
        self.wake();
        ok()
    }

    fn parse_loop(looping: &str) -> Option<bool> {
        match looping {
            "1" => Some(true),
            "0" => Some(false),
            _ => None,
        }
    }

    pub fn song(&mut self, id: &str, looping: &str) -> Value {
        self.tick();
        let Some((client, _)) = parse_id(id) else { return fail("bad id") };
        let Some(looping) = Engine::parse_loop(looping) else { return fail("bad loop (1 or 0)") };
        let sound = match self.ended(id) {
            Ok(s) => s,
            Err(e) => return e,
        };
        let voice = match self.voice(id, client, sound, looping, false) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let now = self.now();
        self.mix(|m| m.song(voice, now));
        self.wake();
        ok()
    }

    pub fn track(&mut self, id: &str, looping: &str) -> Value {
        self.tick();
        let Some((client, _)) = parse_id(id) else { return fail("bad id") };
        let Some(looping) = Engine::parse_loop(looping) else { return fail("bad loop (1 or 0)") };
        let sound = match self.ended(id) {
            Ok(s) => s,
            Err(e) => return e,
        };
        let voice = match self.voice(id, client, sound, looping, true) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let now = self.now();
        self.mix(|m| m.track(voice, now));
        self.wake();
        ok()
    }

    pub fn stop_song(&mut self, client: &str) -> Value {
        if !valid_client(client) {
            return fail("bad client");
        }
        self.mix(|m| m.stop_song(client));
        self.tick();
        ok()
    }

    pub fn stop_track(&mut self, client: &str) -> Value {
        if !valid_client(client) {
            return fail("bad client");
        }
        self.mix(|m| m.stop_track(client));
        ok()
    }

    pub fn pause(&mut self, client: &str) -> Value {
        if !valid_client(client) {
            return fail("bad client");
        }
        match self.mix(|m| m.track_mut(client).map(|t| t.set_paused(true))) {
            Some(()) => ok(),
            None => fail("no track"),
        }
    }

    pub fn resume(&mut self, client: &str) -> Value {
        if !valid_client(client) {
            return fail("bad client");
        }
        let Some(ended) = self.mix(|m| m.track_mut(client).map(|t| t.done())) else { return fail("no track") };
        if ended {
            // like a media element: playing an ended track starts it again
            if let Err(e) = self.seek_to(client, 0) {
                return e;
            }
        }
        self.mix(|m| m.track_mut(client).map(|t| t.set_paused(false)));
        self.wake();
        ok()
    }

    pub fn seek(&mut self, client: &str, seconds: &str) -> Value {
        if !valid_client(client) {
            return fail("bad client");
        }
        let Some(s) = parse_seconds(seconds) else { return fail("bad seconds (0 or more)") };
        let Some((rate, duration)) = self.mix(|m| m.track_mut(client).map(|t| (t.rate(), t.duration()))) else {
            return fail("no track");
        };
        let frame = ((s * rate as f64).round() as u64).min(duration);
        if let Err(e) = self.seek_to(client, frame) {
            return e;
        }
        json!({ "ok": true, "seconds": secs(frame, rate) })
    }

    /// Moves the client's track to source frame `frame`. A file's decoder is seeked outside the
    /// mixer lock, holding the decoder's own lock (the callback skips the track meanwhile).
    fn seek_to(&mut self, client: &str, frame: u64) -> Result<(), Value> {
        let Some(dec) = self.mix(|m| m.track_mut(client).map(|t| t.decoder())) else { return Err(fail("no track")) };
        match dec {
            None => {
                self.mix(|m| m.track_mut(client).map(|t| t.set_position(frame, true)));
                Ok(())
            }
            Some(dec) => {
                let mut d = lock(&dec);
                let seeked = d.seek(frame).is_ok();
                self.mix(|m| {
                    if let Some(t) = m.track_mut(client) {
                        if t.uses(&dec) {
                            t.set_position(frame, seeked);
                        }
                    }
                });
                drop(d);
                drop(dec);
                if seeked {
                    Ok(())
                } else {
                    Err(fail("seek failed"))
                }
            }
        }
    }

    pub fn position(&mut self, client: &str) -> Value {
        if !valid_client(client) {
            return fail("bad client");
        }
        let Some((id, pos, dur, rate, playing)) =
            self.mix(|m| m.track_mut(client).map(|t| (t.id.clone(), t.position(), t.duration(), t.rate(), t.playing())))
        else {
            return fail("no track");
        };
        json!({
            "ok": true,
            "id": id,
            "seconds": secs(pos, rate),
            "duration": secs(dur, rate),
            "playing": if playing { "1" } else { "0" },
        })
    }

    pub fn volume(&mut self, client: &str, v: &str) -> Value {
        if !valid_client(client) {
            return fail("bad client");
        }
        let Some(v) = parse_unit(v) else { return fail("bad volume (0 to 1)") };
        let now = self.now();
        self.mix(|m| m.set_gain(client, v, now));
        ok()
    }

    pub fn alive(&mut self, client: &str) -> Value {
        if !valid_client(client) {
            return fail("bad client");
        }
        let now = self.now();
        self.mix(|m| m.touch(client, now));
        self.tick();
        ok()
    }

    pub fn stop_all(&mut self, client: &str) -> Value {
        if !valid_client(client) {
            return fail("bad client");
        }
        self.mix(|m| m.stop_all(client));
        self.tick();
        ok()
    }

    pub fn unload(&mut self, client: &str) -> Value {
        if !valid_client(client) {
            return fail("bad client");
        }
        // Voices first, so the samples are freed here when the table lets go of them.
        self.mix(|m| m.remove_client(client));
        let prefix = format!("{client}:");
        let (mut freed, mut freed_bytes) = (0, 0);
        self.sounds.retain(|id, s| {
            if id.starts_with(&prefix) {
                freed += s.samples();
                freed_bytes += s.bytes();
                false
            } else {
                true
            }
        });
        self.loaded -= freed;
        self.loaded_bytes -= freed_bytes;
        if freed_bytes > 0 {
            json!({ "ok": true, "freed": freed.to_string(), "freedBytes": freed_bytes.to_string() })
        } else {
            json!({ "ok": true, "freed": freed.to_string() })
        }
    }

    pub fn status(&mut self) -> Value {
        self.tick();
        let (voices, tracks, mut clients) =
            self.mix(|m| (m.voices(), m.tracks(), m.client_names().cloned().collect::<BTreeSet<String>>()));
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
            "tracks": tracks.to_string(),
            "loadedBytes": self.loaded_bytes.to_string(),
        })
    }

    /// Tests and the fuzz harness: renders by hand (Detached mode), as the device would.
    #[cfg(any(test, fuzzing))]
    pub fn render(&self, out: &mut [f32], channels: usize) {
        self.shared.render(out, channels);
    }

    #[cfg(test)]
    pub fn output_started(&self) -> bool {
        self.output.as_ref().map_or(false, |o| o.started())
    }
}

/// Puts a file's bytes back into its upload after a failed end() (the decoder is gone by now).
fn bytes_back(data: &mut Data, bytes: Arc<Vec<u8>>) -> Option<Arc<Vec<u8>>> {
    match Arc::try_unwrap(bytes) {
        Ok(v) => {
            *data = Data::File(v);
            None
        }
        Err(still_shared) => {
            *data = Data::File((*still_shared).clone());
            Some(still_shared)
        }
    }
}

#[allow(dead_code)]
fn _assert_send() {
    fn is_send<T: Send>() {}
    is_send::<Engine>();
    is_send::<Mutex<Decoder>>();
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
