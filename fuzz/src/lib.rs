//! The fuzz harness of game_audio: the module's own Rust sources, compiled into this crate as they
//! are (so `crate::` paths resolve here), driven through the engine's calls the way an app makes them.
//!
//! - `file`: beginFile, the file in parts of random sizes, end, then (if it ended) effects, a song or
//!   a track, buffers of random sizes, seeks to random places, pause, resume, position, stop and
//!   unload. Each input runs twice: decoded into memory at end(), and streamed while it plays.
//! - `pcm`: begin2 with odd rates, channel counts and formats, the bytes in parts of any size
//!   (samples split across parts), end, and the same playback.
//!
//! Every choice comes from a hash of the input, so an input always replays the same way. A call
//! that takes longer than GA_FUZZ_SLOW_MS (default 2000), output that is not finite or not within
//! -1..1, a reply that is not the documented shape, or a panic, is a crash.

#![allow(dead_code)]

#[path = "../../rust-lib/src/b64.rs"]
mod b64;
#[path = "../../rust-lib/src/decode.rs"]
mod decode;
#[path = "../../rust-lib/src/device.rs"]
mod device;
#[path = "../../rust-lib/src/engine.rs"]
mod engine;
#[path = "../../rust-lib/src/ids.rs"]
mod ids;
#[path = "../../rust-lib/src/mixer.rs"]
mod mixer;
#[path = "../../rust-lib/src/resample.rs"]
mod resample;

use std::sync::atomic::AtomicU64;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;

pub use decode::Format as Kind;
use device::Clock;
use engine::{Engine, Limits};

/// Device rates the engine is tried at (48000 plays a 48 kHz file without resampling).
const DEVICE_RATES: [u32; 4] = [48000, 44100, 22050, 96000];
/// Device frames rendered per run, at most.
const RENDER_BUDGET: usize = 120_000;

fn slow() -> Duration {
    static SLOW: OnceLock<Duration> = OnceLock::new();
    *SLOW.get_or_init(|| {
        let ms = std::env::var("GA_FUZZ_SLOW_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(2000);
        Duration::from_millis(ms)
    })
}

/// splitmix64, seeded from the input's FNV-1a hash.
struct Rng(u64);

impl Rng {
    fn from(data: &[u8]) -> Rng {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for &b in data {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        Rng(h)
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        if n == 0 {
            0
        } else {
            self.next() % n
        }
    }
}

/// Runs one engine call; one that takes too long is a crash.
fn timed<T>(what: &str, f: impl FnOnce() -> T) -> T {
    let t = Instant::now();
    let r = f();
    let took = t.elapsed();
    if took > slow() {
        panic!("game_audio fuzz: {what} took {took:?} (the line is {:?})", slow());
    }
    r
}

fn engine(rate: u32, memory: bool) -> Engine {
    let mut e = Engine::detached_at(rate, Clock::Manual(Arc::new(AtomicU64::new(0))));
    let memory_seconds = if memory { engine::MEMORY_SECONDS } else { 0.0 };
    e.set_limits(Limits { memory_seconds, ..Limits::default() });
    e
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or_else(|| panic!("game_audio fuzz: no string {k:?} in {v}"))
}

fn number(v: &Value, k: &str) -> f64 {
    let x: f64 = s(v, k).parse().unwrap_or_else(|_| panic!("game_audio fuzz: {k:?} is not a number in {v}"));
    assert!(x.is_finite() && x >= 0.0, "game_audio fuzz: {k:?} out of range in {v}");
    x
}

fn ok(v: &Value) -> bool {
    match &v["ok"] {
        Value::Bool(b) => *b,
        _ => panic!("game_audio fuzz: a reply without ok: {v}"),
    }
}

/// A part's size in bytes: tiny, small, large or as large as a part may be.
fn part_size(r: &mut Rng, left: usize) -> usize {
    let max = left.min(196_608);
    let n = match r.below(4) {
        0 => 1 + r.below(8),
        1 => 1 + r.below(4096),
        2 => 1 + r.below(65_536),
        _ => max as u64,
    };
    (n as usize).clamp(1, max)
}

/// Uploads `data` to `id` in parts; Err when a part is refused (a limit).
fn send_parts(e: &mut Engine, r: &mut Rng, id: &str, data: &[u8]) -> Result<(), Value> {
    let mut at = 0;
    while at < data.len() {
        if r.below(16) == 0 {
            // a part that is not base64: refused, and changes nothing
            let junk = ["=", "A", "AA=A", "!!!!", "QUJD\n", "Zm9v===="][r.below(6) as usize];
            assert!(!ok(&e.append(id, junk)), "game_audio fuzz: junk part {junk:?} taken");
        }
        let n = part_size(r, data.len() - at);
        let part = b64::encode(&data[at..at + n]);
        let reply = timed("append", || e.append(id, &part));
        if !ok(&reply) {
            return Err(reply);
        }
        at += n;
    }
    Ok(())
}

/// The mix of `frames` device frames, in 1 or 2 output channels: finite and within -1..1.
fn render(e: &Engine, r: &mut Rng, frames: usize) {
    let ch = 1 + r.below(2) as usize;
    let mut out = vec![0.0f32; frames * ch];
    timed("render", || e.render(&mut out, ch));
    if let Some(bad) = out.iter().find(|x| !x.is_finite() || x.abs() > 1.0) {
        panic!("game_audio fuzz: the mix has {bad}");
    }
}

/// A seek target: 0, a place inside, the end, just past it, or absurd.
fn seek_target(r: &mut Rng, seconds: f64) -> String {
    match r.below(8) {
        0 => "0".into(),
        1 | 2 | 3 => format!("{:.3}", seconds * r.below(1001) as f64 / 1000.0),
        4 => format!("{seconds:.3}"),
        5 => format!("{:.6}", seconds + 0.000_5),
        6 => ["1e300", "99999999999", "18446744073709551615", "0.0000001"][r.below(4) as usize].into(),
        _ => format!("{:.3}", r.below(600_000) as f64 / 1000.0),
    }
}

fn position(e: &mut Engine, client: &str) {
    let p = e.position(client);
    if ok(&p) {
        number(&p, "seconds");
        number(&p, "duration");
        assert!(matches!(s(&p, "playing"), "0" | "1"), "game_audio fuzz: {p}");
    }
}

/// Plays an ended sound `id` (lasting `seconds`) every way and moves it around.
fn play_around(e: &mut Engine, r: &mut Rng, id: &str, seconds: f64, in_memory: bool) {
    let client = id.split(':').next().unwrap();
    if in_memory {
        assert!(ok(&timed("play", || e.play(id, "0.8"))), "game_audio fuzz: play refused");
    }
    let looping = if r.below(2) == 0 { "1" } else { "0" };
    if r.below(4) == 0 {
        timed("song", || e.song(id, looping));
    } else {
        timed("track", || e.track(id, looping));
    }
    let mut budget = RENDER_BUDGET;
    for _ in 0..4 + r.below(12) {
        match r.below(12) {
            0..=4 => {
                let n = (1 + r.below(4096) as usize).min(budget);
                if n > 0 {
                    render(e, r, n);
                    budget -= n;
                }
            }
            5 | 6 => {
                let to = seek_target(r, seconds);
                let reply = timed("seek", || e.seek(client, &to));
                if ok(&reply) {
                    number(&reply, "seconds");
                }
            }
            7 => {
                timed("pause", || e.pause(client));
            }
            8 => {
                timed("resume", || e.resume(client));
            }
            9 => position(e, client),
            10 => {
                let looping = if r.below(2) == 0 { "1" } else { "0" };
                match r.below(3) {
                    0 => timed("track again", || e.track(id, looping)),
                    1 => timed("song again", || e.song(id, looping)),
                    _ => timed("alive", || e.alive(client)),
                };
            }
            _ => {
                match r.below(4) {
                    0 => e.stop_track(client),
                    1 => e.stop_song(client),
                    2 => e.stop_all(client),
                    _ => e.volume(client, "0.5"),
                };
            }
        }
    }
    render(e, r, 512);
    position(e, client);
}

/// After unload, nothing of the client may be counted any more.
fn unload(e: &mut Engine, client: &str) {
    assert!(ok(&timed("unload", || e.unload(client))));
    let st = e.status();
    assert_eq!((s(&st, "loadedSamples"), s(&st, "loadedBytes")), ("0", "0"), "game_audio fuzz: {st}");
}

/// One sound file of the given kind (other inputs are skipped, so each target stays on its decoder).
pub fn file(data: &[u8], kind: Kind) {
    if decode::sniff(data) != Ok(kind) {
        return;
    }
    let mut r = Rng::from(data);
    for memory in [true, false] {
        let mut e = engine(DEVICE_RATES[r.below(4) as usize], memory);
        let id = "fz:f";
        assert!(ok(&e.begin_file(id)));
        if send_parts(&mut e, &mut r, id, data).is_err() {
            panic!("game_audio fuzz: a part of a small file refused");
        }
        let info = timed("end", || e.end(id));
        if ok(&info) {
            assert_eq!(s(&info, "format"), kind.name(), "game_audio fuzz: {info}");
            let rate = number(&info, "rate");
            assert!((8000.0..=192_000.0).contains(&rate), "game_audio fuzz: {info}");
            assert!(matches!(s(&info, "channels"), "1" | "2"), "game_audio fuzz: {info}");
            let seconds = number(&info, "seconds");
            let in_memory = match s(&info, "stream") {
                "0" => true,
                "1" => false,
                _ => panic!("game_audio fuzz: {info}"),
            };
            assert!(!in_memory || memory, "game_audio fuzz: decoded into memory in stream mode: {info}");
            assert_eq!(e.end(id), info, "game_audio fuzz: end() again answers differently");
            play_around(&mut e, &mut r, id, seconds, in_memory);
        } else {
            s(&info, "why");
        }
        unload(&mut e, "fz");
    }
}

const RATES: [&str; 16] = [
    "48000", "44100", "22050", "8000", "192000", "96000", "11025", "7999", "192001", "0", "-48000", "48000.5",
    "4.8e4", " 48000", "", "18446744073709551616",
];
const CHANNELS: [&str; 5] = ["1", "2", "0", "3", "01"];
const FORMATS: [&str; 6] = ["s16", "s24", "f32", "S16", "s8", ""];

/// One PCM upload: the first 4 bytes choose the rate, channels, format and device rate; the rest
/// is the samples.
pub fn pcm(data: &[u8]) {
    if data.len() < 4 {
        return;
    }
    let (head, body) = data.split_at(4);
    let rate = RATES[head[0] as usize % RATES.len()];
    let channels = CHANNELS[head[1] as usize % CHANNELS.len()];
    let format = FORMATS[head[2] as usize % FORMATS.len()];
    let mut r = Rng::from(data);
    let mut e = engine(DEVICE_RATES[(head[3] & 3) as usize], true);
    let id = "fz:p";
    let begun = e.begin2(id, rate, channels, format);
    if !ok(&begun) {
        s(&begun, "why");
        return;
    }
    let sent = send_parts(&mut e, &mut r, id, body);
    let end = timed("end", || e.end(id));
    let bps = match format {
        "s16" => 2,
        "s24" => 3,
        _ => 4,
    };
    let ch: usize = channels.parse().unwrap();
    if sent.is_ok() {
        let whole = body.len() % bps == 0 && (body.len() / bps) % ch == 0;
        assert_eq!(ok(&end), whole, "game_audio fuzz: end() of {} bytes ({format}, {ch} ch): {end}", body.len());
    }
    if ok(&end) {
        let samples = number(&end, "samples");
        if sent.is_ok() {
            assert_eq!(samples as usize, body.len() / bps, "game_audio fuzz: {end}");
        }
        let rate: f64 = rate.trim().parse().unwrap();
        play_around(&mut e, &mut r, id, samples / ch as f64 / rate, true);
    }
    unload(&mut e, "fz");
}
